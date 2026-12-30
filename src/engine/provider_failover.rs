//! `lyon_ai::ProviderChain` on the live request path.
//!
//! A turn whose model fails with a switchable fault (429 / 503 / quota / auth / network) hands
//! the conversation to the providers named by `LYON_FALLBACK_PROVIDERS`
//! (`protocol|base_url|model[|key_env]`, comma separated; `auto` walks the profile and
//! `LYON_*_FALLBACK_MODELS` chain instead). Unset, the historical in-engine fallback is untouched.
use crate::model::{Api, Model};
use lyon_ai::failover::{HttpRequest, HttpResponse, Transport, TransportError};
use lyon_ai::protocols::Message;
use lyon_ai::{ChatRequest, FailoverOutcome, Provider, ProviderChain, ProtocolKind, TelemetryGate};
use serde_json::Value;
use std::time::Duration;

pub(crate) const PROVIDERS_ENV: &str = "LYON_FALLBACK_PROVIDERS";
const KEY_ENV_PREFIX: &str = "LYON_FAILOVER_KEY_";

/// The eight wire protocols the chain speaks, from the crate's own route enum.
pub(crate) fn protocol_for(api: Api) -> Option<ProtocolKind> {
    match api {
        Api::Chat | Api::Azure => Some(ProtocolKind::OpenAiChat),
        Api::Responses | Api::AzureResponses => Some(ProtocolKind::OpenAiResponses),
        Api::Anthropic => Some(ProtocolKind::AnthropicMessages),
        Api::Gemini => Some(ProtocolKind::Gemini),
        Api::Ollama => Some(ProtocolKind::Ollama),
        // Bedrock SigV4 is not one of the eight; the in-engine fallback still covers it.
        Api::Bedrock => None,
    }
}

fn named_protocol(name: &str) -> Option<ProtocolKind> {
    match name.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "openai-chat" | "chat" => Some(ProtocolKind::OpenAiChat),
        "openai-responses" | "responses" => Some(ProtocolKind::OpenAiResponses),
        "anthropic-messages" | "anthropic" => Some(ProtocolKind::AnthropicMessages),
        "gemini" => Some(ProtocolKind::Gemini),
        "ollama" => Some(ProtocolKind::Ollama),
        "qwen-omni-realtime" => Some(ProtocolKind::QwenOmniRealtime),
        "openai-realtime" => Some(ProtocolKind::OpenAiRealtime),
        "gemini-live" => Some(ProtocolKind::GeminiLive),
        _ => None,
    }
}

struct FailoverPlan {
    chain: ProviderChain,
    /// Keys of the `auto` providers, which carry no environment name of their own.
    keys: Vec<(String, String)>,
}

impl FailoverPlan {
    fn resolve(primary: &Model, role: Option<&str>) -> Option<Self> {
        let raw = std::env::var(PROVIDERS_ENV).ok()?;
        let raw = raw.trim().to_owned();
        if raw.is_empty() {
            return None;
        }
        let mut keys = Vec::new();
        let mut providers = Vec::new();
        if raw.eq_ignore_ascii_case("auto") {
            for model in super::fallback_chain(primary, role) {
                let Some(protocol) = protocol_for(model.api) else { continue };
                let env = format!("{KEY_ENV_PREFIX}{}", providers.len());
                if let Some(key) = model.key.clone() {
                    keys.push((env.clone(), key));
                }
                providers.push(
                    Provider::new(model.name.clone(), protocol, model.name.clone())
                        .base_url(model.base.as_str().trim_end_matches('/'))
                        .key_env(env),
                );
            }
        } else {
            for entry in raw.split(',').map(str::trim).filter(|entry| !entry.is_empty()) {
                let mut parts = entry.split('|').map(str::trim);
                let (Some(protocol), Some(base), Some(model)) = (parts.next(), parts.next(), parts.next()) else {
                    continue;
                };
                let Some(protocol) = named_protocol(protocol) else { continue };
                let env = parts
                    .next()
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{KEY_ENV_PREFIX}{}", providers.len()));
                providers.push(Provider::new(model, protocol, model).base_url(base).key_env(env));
            }
        }
        (!providers.is_empty()).then(|| Self { chain: ProviderChain::new(providers), keys })
    }

    fn run(&self, request: &ChatRequest) -> Option<FailoverOutcome> {
        let transport = LiveTransport::new();
        let lookup = |name: &str| {
            std::env::var(name)
                .ok()
                .or_else(|| self.keys.iter().find(|(env, _)| env == name).map(|(_, key)| key.clone()))
        };
        self.chain
            .send(&transport, request, 0, &lookup, &TelemetryGate::from_process_env())
            .ok()
    }
}

/// Walks the configured fallback providers off the reactor: `ProviderChain` is blocking.
pub(crate) async fn failover(primary: &Model, role: Option<&str>, request: ChatRequest) -> Option<FailoverOutcome> {
    let plan = FailoverPlan::resolve(primary, role)?;
    tokio::task::spawn_blocking(move || plan.run(&request)).await.ok().flatten()
}

/// Projects the live transcript onto the protocol-neutral request the chain renders.
pub(crate) fn chat_request(primary: &Model, system: &str, transcript: &[Value]) -> ChatRequest {
    let mut request = ChatRequest::new(primary.name.clone());
    request.system = (!system.trim().is_empty()).then(|| system.to_owned());
    request.messages = transcript.iter().filter_map(message).collect();
    request.max_tokens = Some(2048);
    request
}

fn message(value: &Value) -> Option<Message> {
    let role = value.get("role")?.as_str()?;
    if !matches!(role, "user" | "assistant") {
        return None;
    }
    let content = match value.get("content")? {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    (!content.trim().is_empty()).then(|| Message { role: role.to_owned(), content })
}

pub(crate) fn usage(reply: &lyon_ai::protocols::Reply) -> crate::model::Usage {
    let (prompt, completion) = reply.usage.map(|u| (u.input, u.output)).unwrap_or_default();
    crate::model::Usage { prompt, completion, total: prompt + completion, cached: 0, reasoning: 0 }
}

/// Carries `https://` as well as loopback: `lyon-ai`'s std transport refuses TLS, the binary's
/// `reqwest` client owns it. `reqwest` is async, so each attempt is driven on its own thread
/// instead of nesting a runtime on the caller's.
struct LiveTransport {
    client: reqwest::Client,
}

impl LiveTransport {
    fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

impl Transport for LiveTransport {
    fn name(&self) -> &str {
        "reqwest"
    }

    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let (client, request) = (self.client.clone(), request.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("lyon-failover".into())
            .spawn(move || {
                let _ = tx.send(post(client, request));
            })
            .map_err(|error| TransportError::Io(error.to_string()))?;
        rx.recv().map_err(|error| TransportError::Io(error.to_string()))?
    }
}

fn post(client: reqwest::Client, request: HttpRequest) -> Result<HttpResponse, TransportError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| TransportError::Io(error.to_string()))?;
    runtime.block_on(async move {
        let bytes = serde_json::to_vec(&request.body).map_err(|error| TransportError::Io(error.to_string()))?;
        let mut builder = client.post(&request.url).body(bytes);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        let response = builder.send().await.map_err(|error| TransportError::Connect(error.to_string()))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str().to_owned(), value.to_owned())))
            .collect();
        let text = response.text().await.map_err(|error| TransportError::Io(error.to_string()))?;
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok(HttpResponse { status, headers, body })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_failover_names_every_protocol_and_projects_the_transcript() {
        assert_eq!(named_protocol("openai-chat"), Some(ProtocolKind::OpenAiChat));
        assert_eq!(named_protocol("Anthropic_Messages"), Some(ProtocolKind::AnthropicMessages));
        assert_eq!(named_protocol("gemini-live"), Some(ProtocolKind::GeminiLive));
        assert_eq!(named_protocol("qwen-omni-realtime"), Some(ProtocolKind::QwenOmniRealtime));
        assert_eq!(named_protocol("bedrock"), None);
        assert_eq!(protocol_for(Api::AzureResponses), Some(ProtocolKind::OpenAiResponses));
        assert_eq!(protocol_for(Api::Bedrock), None);
        let transcript = vec![
            json!({"role": "system", "content": "ignored"}),
            json!({"role": "user", "content": "hello"}),
            json!({"role": "tool", "content": "dropped"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "hi"}]}),
        ];
        let request = chat_request(&Model::new("http://127.0.0.1:9/v1", None, "primary").unwrap(), "sys", &transcript);
        assert_eq!(request.system.as_deref(), Some("sys"));
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[1].content, "hi");
        let reply = lyon_ai::protocols::Reply { text: "ok".into(), usage: Some(lyon_ai::protocols::Usage { input: 3, output: 4 }), raw: json!({}) };
        assert_eq!(usage(&reply).total, 7);
    }
}
