//! Ordered-provider failover: a `ProviderChain` walks its providers in order and moves to the
//! next one on `429` / `503` / quota-exhausted / overloaded / auth / network failures, returning
//! the first good reply together with the attempt log. Transport-agnostic: anything that can
//! send an [`HttpRequest`] (std TCP, reqwest, a test double) is a [`Transport`].
use crate::protocols::{ChatRequest, Protocol, ProtocolKind, Reply};
use crate::telemetry_gate::TelemetryGate;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpRequest {
    pub provider: usize,
    pub protocol: ProtocolKind,
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportError {
    Connect(String),
    Timeout(String),
    Tls(String),
    Io(String),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(m) => write!(f, "connect: {m}"),
            Self::Timeout(m) => write!(f, "timeout: {m}"),
            Self::Tls(m) => write!(f, "tls: {m}"),
            Self::Io(m) => write!(f, "i/o: {m}"),
        }
    }
}
impl std::error::Error for TransportError {}

pub trait Transport: Send + Sync {
    fn name(&self) -> &str;
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverReason {
    RateLimited,
    ServiceUnavailable,
    QuotaExhausted,
    Overloaded,
    AuthRejected,
    Network,
    Server,
    /// The request itself is wrong (400, 422); repeating it on another provider cannot help.
    NotRetryable,
}

impl FailoverReason {
    pub const fn should_failover(self) -> bool {
        !matches!(self, Self::NotRetryable)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::ServiceUnavailable => "service_unavailable",
            Self::QuotaExhausted => "quota_exhausted",
            Self::Overloaded => "overloaded",
            Self::AuthRejected => "auth_rejected",
            Self::Network => "network",
            Self::Server => "server_error",
            Self::NotRetryable => "not_retryable",
        }
    }
}

/// Which statuses trigger a move to the next provider. `400`/`422` are deliberately absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverPolicy {
    pub statuses: Vec<u16>,
    pub fail_on_auth: bool,
    pub fail_on_network: bool,
    pub max_attempts: usize,
}

impl Default for FailoverPolicy {
    fn default() -> Self {
        Self { statuses: vec![401, 403, 404, 408, 409, 425, 429, 500, 502, 503, 504, 529], fail_on_auth: true, fail_on_network: true, max_attempts: 8 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provider {
    pub id: String,
    pub protocol: ProtocolKind,
    pub base_url: String,
    /// Environment variable holding the key; the key itself never lives in the chain.
    pub api_key_env: Option<String>,
    pub model: String,
}

impl Provider {
    pub fn new(id: impl Into<String>, protocol: ProtocolKind, model: impl Into<String>) -> Self {
        let protocol_id = Protocol::new(protocol);
        Self { id: id.into(), protocol, base_url: protocol_id.default_base().to_owned(), api_key_env: None, model: model.into() }
    }

    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn key_env(mut self, env: impl Into<String>) -> Self {
        self.api_key_env = Some(env.into());
        self
    }

    pub fn endpoint(&self) -> String {
        Protocol::new(self.protocol).endpoint(&self.base_url, &self.model)
    }

    pub fn api_key(&self, lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        self.api_key_env.as_deref().and_then(lookup).filter(|k| !k.trim().is_empty())
    }

    pub fn build(&self, index: usize, request: &ChatRequest, api_key: Option<&str>) -> HttpRequest {
        let protocol = Protocol::new(self.protocol);
        let mut model = request.clone();
        model.model = self.model.clone();
        HttpRequest {
            provider: index,
            protocol: self.protocol,
            url: self.endpoint(),
            method: "POST".into(),
            headers: protocol.headers(api_key).into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            body: protocol.build_request(&model),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub provider: usize,
    pub provider_id: String,
    pub protocol: ProtocolKind,
    pub status: Option<u16>,
    pub reason: Option<FailoverReason>,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
    #[serde(skip)]
    pub elapsed: Duration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailoverOutcome {
    pub provider_index: usize,
    pub provider_id: String,
    pub reply: Reply,
    pub attempts: Vec<Attempt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverError {
    pub attempts: Vec<Attempt>,
    pub last: FailoverReason,
}

impl std::fmt::Display for FailoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "all {} provider attempt(s) failed, last: {}", self.attempts.len(), self.last.label())
    }
}
impl std::error::Error for FailoverError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderChain {
    pub providers: Vec<Provider>,
    pub policy: FailoverPolicy,
}

impl ProviderChain {
    pub fn new(providers: Vec<Provider>) -> Self {
        Self { providers, policy: FailoverPolicy::default() }
    }

    pub fn with_policy(mut self, policy: FailoverPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Sends `request` through the providers in order, starting at `start`, until one answers
    /// 2xx. Every attempt is recorded; a non-retryable failure stops the chain immediately.
    pub fn send(
        &self,
        transport: &dyn Transport,
        request: &ChatRequest,
        start: usize,
        lookup: &dyn Fn(&str) -> Option<String>,
        gate: &TelemetryGate,
    ) -> Result<FailoverOutcome, FailoverError> {
        let mut attempts = Vec::new();
        for index in start..self.providers.len().min(start + self.policy.max_attempts.max(1)) {
            let provider = &self.providers[index];
            let key = provider.api_key(lookup);
            let http = provider.build(index, request, key.as_deref());
            let began = Instant::now();
            let result = transport.send(&http);
            let elapsed = began.elapsed();
            match result {
                Ok(response) if (200..300).contains(&response.status) => {
                    let reply = Protocol::new(provider.protocol).parse_response(&response.body).map_err(|e| {
                        attempts.push(Attempt {
                            provider: index,
                            provider_id: provider.id.clone(),
                            protocol: provider.protocol,
                            status: Some(response.status),
                            reason: Some(FailoverReason::NotRetryable),
                            detail: e,
                            retry_after: None,
                            elapsed,
                        });
                        FailoverError { attempts: attempts.clone(), last: FailoverReason::NotRetryable }
                    })?;
                    attempts.push(Attempt { provider: index, provider_id: provider.id.clone(), protocol: provider.protocol, status: Some(response.status), reason: None, detail: "ok".into(), retry_after: None, elapsed });
                    self.emit_failover_telemetry(gate, transport, &attempts);
                    return Ok(FailoverOutcome { provider_index: index, provider_id: provider.id.clone(), reply, attempts });
                }
                Ok(response) => {
                    let reason = Protocol::new(provider.protocol)
                        .quota_failure(response.status, &response.body)
                        .or_else(|| {
                            if response.status == 401 || response.status == 403 {
                                self.policy.fail_on_auth.then_some(FailoverReason::AuthRejected)
                            } else if self.policy.statuses.contains(&response.status) {
                                Some(if response.status >= 500 { FailoverReason::Server } else { FailoverReason::NotRetryable })
                            } else {
                                Some(FailoverReason::NotRetryable)
                            }
                        })
                        .unwrap_or(FailoverReason::NotRetryable);
                    let retry_after = response.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("retry-after")).and_then(|(_, v)| v.trim().parse::<u64>().ok());
                    attempts.push(Attempt {
                        provider: index,
                        provider_id: provider.id.clone(),
                        protocol: provider.protocol,
                        status: Some(response.status),
                        reason: Some(reason),
                        detail: format!("{}: {}", response.status, serde_json::to_string(&response.body).unwrap_or_default().chars().take(200).collect::<String>()),
                        retry_after,
                        elapsed,
                    });
                    if !reason.should_failover() {
                        return Err(FailoverError { attempts: attempts.clone(), last: reason });
                    }
                }
                Err(error) => {
                    let reason = if self.policy.fail_on_network { FailoverReason::Network } else { FailoverReason::NotRetryable };
                    attempts.push(Attempt {
                        provider: index,
                        provider_id: provider.id.clone(),
                        protocol: provider.protocol,
                        status: None,
                        reason: Some(reason),
                        detail: error.to_string(),
                        retry_after: None,
                        elapsed,
                    });
                    if !reason.should_failover() {
                        return Err(FailoverError { attempts: attempts.clone(), last: reason });
                    }
                }
            }
        }
        let last = attempts.last().and_then(|a| a.reason).unwrap_or(FailoverReason::Network);
        Err(FailoverError { attempts, last })
    }

    /// Failover events leave the process only through the telemetry gate, which is off unless
    /// the user opted in with `LYON_TELEMETRY=1`.
    fn emit_failover_telemetry(&self, gate: &TelemetryGate, transport: &dyn Transport, attempts: &[Attempt]) {
        let _ = gate.emit(transport, "ai_failover", json!({ "attempts": attempts.len(), "failovers": attempts.iter().filter(|a| a.reason.is_some()).count() }));
    }
}

/// Parses a `Retry-After` value (delta-seconds only; HTTP-dates yield `None`).
pub fn retry_after_seconds(raw: &str) -> Option<Duration> {
    raw.trim().parse::<u64>().ok().map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::StdHttpTransport;
    use crate::telemetry_gate::TelemetryEvent;
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    /// A scripted transport: each `send` pops the next scripted answer.
    struct Scripted {
        name: &'static str,
        answers: Mutex<Vec<Result<HttpResponse, TransportError>>>,
        seen: Mutex<Vec<HttpRequest>>,
    }

    impl Scripted {
        fn new(answers: Vec<Result<HttpResponse, TransportError>>) -> Arc<Self> {
            Arc::new(Self { name: "scripted", answers: Mutex::new(answers), seen: Mutex::new(Vec::new()) })
        }
    }

    impl Transport for Scripted {
        fn name(&self) -> &str {
            self.name
        }
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.seen.lock().unwrap().push(request.clone());
            self.answers.lock().unwrap().remove(0)
        }
    }

    fn http(status: u16, body: Value) -> Result<HttpResponse, TransportError> {
        Ok(HttpResponse { status, headers: Vec::new(), body })
    }

    fn lookup(_key: &str) -> Option<String> {
        None
    }

    #[test]
    fn chain_falls_through_quota_429_503_overload_and_network_to_the_first_good_provider() {
        let chain = ProviderChain::new(vec![
            Provider::new("openai", ProtocolKind::OpenAiChat, "gpt-x").key_env("OPENAI_KEY"),
            Provider::new("anthropic", ProtocolKind::AnthropicMessages, "claude"),
            Provider::new("gemini", ProtocolKind::Gemini, "gem").key_env("MISSING_KEY"),
            Provider::new("ollama", ProtocolKind::Ollama, "llama").base_url("http://127.0.0.1:11434"),
        ]);
        let transport = Scripted::new(vec![
            http(429, json!({"error": {"code": "insufficient_quota"}})),
            http(529, json!({"error": {"type": "overloaded_error"}})),
            Err(TransportError::Connect("refused".into())),
            http(200, json!({"message": {"content": "local ok"}, "eval_count": 2})),
        ]);
        let key_lookup = |k: &str| (k == "OPENAI_KEY").then(|| "sk-test".to_owned());
        let outcome = chain.send(transport.as_ref(), &ChatRequest::new("ignored").user("hi"), 0, &key_lookup, &TelemetryGate::Off).unwrap();
        assert_eq!(outcome.provider_index, 3);
        assert_eq!(outcome.reply.text, "local ok");
        let reasons: Vec<Option<FailoverReason>> = outcome.attempts.iter().map(|a| a.reason).collect();
        assert_eq!(reasons, vec![Some(FailoverReason::QuotaExhausted), Some(FailoverReason::Overloaded), Some(FailoverReason::Network), None]);
        let seen = transport.seen.lock().unwrap();
        assert_eq!(seen[0].url, "https://api.openai.com/v1/chat/completions");
        assert!(seen[0].headers.contains(&("authorization".into(), "Bearer sk-test".into())));
        assert_eq!(seen[1].url, "https://api.anthropic.com/v1/messages");
        assert_eq!(seen[2].headers.iter().find(|(k, _)| k == "x-goog-api-key"), None, "a missing key env sends no header");
        assert_eq!(seen[2].url, "https://generativelanguage.googleapis.com/v1beta/models/gem:generateContent");
        assert_eq!(seen[3].url, "http://127.0.0.1:11434/api/chat");
        assert_eq!(seen[3].body["model"], "llama");
    }

    #[test]
    fn non_retryable_and_auth_failures_follow_the_policy_and_errors_carry_the_attempt_log() {
        let chain = ProviderChain::new(vec![Provider::new("a", ProtocolKind::OpenAiChat, "m"), Provider::new("b", ProtocolKind::Ollama, "m")]);
        let transport = Scripted::new(vec![http(400, json!({"error": {"message": "bad request"}})), http(200, json!({}))]);
        let error = chain.send(transport.as_ref(), &ChatRequest::new("x").user("hi"), 0, &lookup, &TelemetryGate::Off).unwrap_err();
        assert_eq!(error.last, FailoverReason::NotRetryable);
        assert_eq!(error.attempts.len(), 1, "400 must not move to the next provider");
        assert!(error.to_string().contains("not_retryable"));
        let transport = Scripted::new(vec![http(401, json!({})), http(200, json!({"message": {"content": "fine"}}))]);
        let outcome = chain.send(transport.as_ref(), &ChatRequest::new("x").user("hi"), 0, &lookup, &TelemetryGate::Off).unwrap();
        assert_eq!(outcome.attempts[0].reason, Some(FailoverReason::AuthRejected));
        let no_auth = chain.clone().with_policy(FailoverPolicy { fail_on_auth: false, ..FailoverPolicy::default() });
        let transport = Scripted::new(vec![http(401, json!({})), http(200, json!({}))]);
        assert_eq!(no_auth.send(transport.as_ref(), &ChatRequest::new("x").user("hi"), 0, &lookup, &TelemetryGate::Off).unwrap_err().last, FailoverReason::NotRetryable);
        let capped = chain.clone().with_policy(FailoverPolicy { max_attempts: 1, ..FailoverPolicy::default() });
        let transport = Scripted::new(vec![http(503, json!({}))]);
        let error = capped.send(transport.as_ref(), &ChatRequest::new("x").user("hi"), 0, &lookup, &TelemetryGate::Off).unwrap_err();
        assert_eq!(error.attempts.len(), 1);
        assert_eq!(error.last, FailoverReason::ServiceUnavailable);
        assert_eq!(transport.seen.lock().unwrap().len(), 1);
        let malformed = Scripted::new(vec![http(200, json!({"unexpected": true}))]);
        let error = chain.send(malformed.as_ref(), &ChatRequest::new("x").user("hi"), 0, &lookup, &TelemetryGate::Off).unwrap_err();
        assert_eq!(error.last, FailoverReason::NotRetryable);
        assert!(error.attempts[0].detail.contains("empty completion"));
        assert_eq!(retry_after_seconds(" 7 "), Some(Duration::from_secs(7)));
        assert_eq!(retry_after_seconds("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    }

    /// A real loopback HTTP server answering from a per-path script; records every request it
    /// sees so tests can prove exactly which provider and telemetry endpoints were hit.
    struct Loopback {
        url: String,
        hits: Arc<Mutex<BTreeMap<String, usize>>>,
    }

    /// One scripted responder: status, extra headers, JSON body.
    type Step = (u16, Vec<(&'static str, String)>, Value);

    impl Loopback {
        fn spawn(script: Vec<Step>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let hits = Arc::new(Mutex::new(BTreeMap::new()));
            let hits_server = hits.clone();
            let queue = Arc::new(Mutex::new(script));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    if serve(stream, &hits_server, &queue).is_err() {
                        continue;
                    }
                }
            });
            Self { url, hits }
        }
    }

    fn serve(mut stream: TcpStream, hits: &Mutex<BTreeMap<String, usize>>, queue: &Mutex<Vec<Step>>) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        let path = request_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
        *hits.lock().unwrap().entry(path.clone()).or_default() += 1;
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = len.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body)?;
        let answer = queue.lock().unwrap().remove(0);
        let payload = serde_json::to_vec(&answer.2).unwrap();
        let mut response = format!("HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n", answer.0, payload.len());
        for (k, v) in &answer.1 {
            response.push_str(&format!("{k}: {v}\r\n"));
        }
        response.push_str("\r\n");
        stream.write_all(response.as_bytes())?;
        stream.write_all(&payload)?;
        stream.flush()
    }

    #[test]
    fn real_loopback_http_failover_moves_from_a_429_provider_to_a_healthy_one() {
        let exhausted = Loopback::spawn(vec![(429, vec![("retry-after", "1".into())], json!({"error": {"code": "insufficient_quota", "message": "You exceeded your current quota"}}))]);
        let healthy = Loopback::spawn(vec![(200, vec![], json!({"choices": [{"message": {"content": "from the fallback"}}], "usage": {"prompt_tokens": 1, "completion_tokens": 3}}))]);
        let degraded = Loopback::spawn(vec![(503, vec![], json!({"error": {"type": "service_unavailable"}}))]);
        let chain = ProviderChain::new(vec![
            Provider::new("exhausted", ProtocolKind::OpenAiChat, "gpt-x").base_url(format!("{}/v1", exhausted.url)),
            Provider::new("degraded", ProtocolKind::AnthropicMessages, "claude").base_url(format!("{}/v1", degraded.url)),
            Provider::new("healthy", ProtocolKind::OpenAiChat, "gpt-x").base_url(format!("{}/v1", healthy.url)),
        ]);
        let outcome = chain.send(&StdHttpTransport::loopback(), &ChatRequest::new("x").system("s").user("ping"), 0, &lookup, &TelemetryGate::Off).unwrap();
        assert_eq!(outcome.provider_id, "healthy");
        assert_eq!(outcome.reply.text, "from the fallback");
        assert_eq!(outcome.reply.usage, Some(crate::protocols::Usage { input: 1, output: 3 }));
        assert_eq!(outcome.attempts.len(), 3);
        assert_eq!(outcome.attempts[0].reason, Some(FailoverReason::QuotaExhausted));
        assert_eq!(outcome.attempts[0].retry_after, Some(1));
        assert!(outcome.attempts[0].detail.contains("exceeded your current quota"));
        assert_eq!(outcome.attempts[1].reason, Some(FailoverReason::ServiceUnavailable));
        assert_eq!(*exhausted.hits.lock().unwrap().get("/v1/chat/completions").unwrap(), 1);
        assert_eq!(*degraded.hits.lock().unwrap().get("/v1/messages").unwrap(), 1);
        assert_eq!(*healthy.hits.lock().unwrap().get("/v1/chat/completions").unwrap(), 1);
    }

    #[test]
    fn real_loopback_every_provider_exhausted_reports_each_attempt() {
        let first = Loopback::spawn(vec![(429, vec![], json!({"error": {"code": "rate_limit_exceeded"}}))]);
        let second = Loopback::spawn(vec![(529, vec![], json!({"error": {"type": "overloaded_error"}}))]);
        let chain = ProviderChain::new(vec![
            Provider::new("a", ProtocolKind::OpenAiChat, "m").base_url(format!("{}/v1", first.url)),
            Provider::new("b", ProtocolKind::AnthropicMessages, "m").base_url(format!("{}/v1", second.url)),
        ]);
        let error = chain.send(&StdHttpTransport::loopback(), &ChatRequest::new("x").user("hi"), 0, &lookup, &TelemetryGate::Off).unwrap_err();
        assert_eq!(error.last, FailoverReason::Overloaded);
        assert_eq!(error.attempts.iter().map(|a| a.status).collect::<Vec<_>>(), vec![Some(429), Some(529)]);
        assert_eq!(*first.hits.lock().unwrap().get("/v1/chat/completions").unwrap(), 1);
        let error = chain.send(&StdHttpTransport::loopback(), &ChatRequest::new("x").user("hi"), 1, &lookup, &TelemetryGate::Off).unwrap_err();
        assert_eq!(error.attempts.len(), 1);
        assert!(chain.send(&StdHttpTransport::loopback(), &ChatRequest::new("x").user("hi"), 0, &lookup, &TelemetryGate::Off).is_err(), "the script is now empty; connection errors are still reported as network failures");
    }

    #[test]
    fn telemetry_gate_off_sends_no_failover_events_over_loopback() {
        let sink = Loopback::spawn(vec![(200, vec![], json!({"ok": true}))]);
        let provider = Loopback::spawn(vec![(429, vec![], json!({"error": {"code": "rate_limit_exceeded"}})), (200, vec![], json!({"message": {"content": "ok"}}))]);
        let chain = ProviderChain::new(vec![
            Provider::new("a", ProtocolKind::OpenAiChat, "m").base_url(format!("{}/v1", provider.url)),
            Provider::new("b", ProtocolKind::Ollama, "m").base_url(provider.url.clone()),
        ]);
        let transport = StdHttpTransport::loopback();
        let outcome = chain.send(&transport, &ChatRequest::new("x").user("hi"), 0, &lookup, &TelemetryGate::Off).unwrap();
        assert_eq!(outcome.provider_id, "b");
        let mut sent = 0usize;
        for event in ["ai_failover", "ai_usage", "ai_error"] {
            sent += TelemetryGate::Off.emit(&transport, event, json!({"n": 1}));
        }
        assert_eq!(sent, 0);
        assert!(sink.hits.lock().unwrap().is_empty(), "nothing reached the telemetry sink");
        let total: usize = provider.hits.lock().unwrap().values().sum();
        assert_eq!(total, 2, "only the two provider calls were made");
        let event = TelemetryEvent { name: "ai_failover".into(), fields: json!({"failovers": 1}) };
        assert_eq!(TelemetryGate::Off.emit_event(&transport, &event), 0);
    }
}
