//! The eight wire protocols `lyon-ai` speaks. Each protocol knows its transport, default base
//! URL, authentication headers, request body shape, response text/usage and — most importantly
//! for failover — which HTTP status / error body means "quota exhausted, try another provider".
use crate::failover::FailoverReason;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolKind {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
    Gemini,
    Ollama,
    QwenOmniRealtime,
    OpenAiRealtime,
    GeminiLive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Http,
    WebSocket,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

/// Protocol-neutral chat request every protocol adapter renders into its own body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub stream: bool,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>) -> Self {
        Self { model: model.into(), system: None, messages: Vec::new(), max_tokens: None, temperature: None, stream: false }
    }

    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn user(mut self, content: impl Into<String>) -> Self {
        self.messages.push(Message { role: "user".into(), content: content.into() });
        self
    }

    pub fn max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// The raw response document for callers that need protocol-specific fields.
    pub raw: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Protocol {
    pub kind: ProtocolKind,
}

pub const ALL: [Protocol; 8] = [
    Protocol::new(ProtocolKind::OpenAiChat),
    Protocol::new(ProtocolKind::OpenAiResponses),
    Protocol::new(ProtocolKind::AnthropicMessages),
    Protocol::new(ProtocolKind::Gemini),
    Protocol::new(ProtocolKind::Ollama),
    Protocol::new(ProtocolKind::QwenOmniRealtime),
    Protocol::new(ProtocolKind::OpenAiRealtime),
    Protocol::new(ProtocolKind::GeminiLive),
];

impl Protocol {
    pub const fn new(kind: ProtocolKind) -> Self {
        Self { kind }
    }

    pub fn by_id(id: &str) -> Option<Self> {
        ALL.iter().copied().find(|p| p.id() == id)
    }

    pub const fn id(self) -> &'static str {
        match self.kind {
            ProtocolKind::OpenAiChat => "openai_chat",
            ProtocolKind::OpenAiResponses => "openai_responses",
            ProtocolKind::AnthropicMessages => "anthropic_messages",
            ProtocolKind::Gemini => "gemini",
            ProtocolKind::Ollama => "ollama",
            ProtocolKind::QwenOmniRealtime => "qwen_omni_realtime",
            ProtocolKind::OpenAiRealtime => "openai_realtime",
            ProtocolKind::GeminiLive => "gemini_live",
        }
    }

    pub const fn transport(self) -> Transport {
        match self.kind {
            ProtocolKind::OpenAiChat | ProtocolKind::OpenAiResponses | ProtocolKind::AnthropicMessages | ProtocolKind::Gemini | ProtocolKind::Ollama => Transport::Http,
            ProtocolKind::QwenOmniRealtime | ProtocolKind::OpenAiRealtime | ProtocolKind::GeminiLive => Transport::WebSocket,
        }
    }

    pub const fn default_base(self) -> &'static str {
        match self.kind {
            ProtocolKind::OpenAiChat | ProtocolKind::OpenAiResponses => "https://api.openai.com/v1",
            ProtocolKind::AnthropicMessages => "https://api.anthropic.com/v1",
            ProtocolKind::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            ProtocolKind::Ollama => "http://127.0.0.1:11434",
            ProtocolKind::QwenOmniRealtime => "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
            ProtocolKind::OpenAiRealtime => "wss://api.openai.com/v1/realtime",
            ProtocolKind::GeminiLive => "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
        }
    }

    /// The full URL for `model` under `base` (base defaults to [`Self::default_base`] when empty).
    pub fn endpoint(self, base: &str, model: &str) -> String {
        let base = base.trim().trim_end_matches('/');
        let base = if base.is_empty() { self.default_base() } else { base };
        match self.kind {
            ProtocolKind::OpenAiChat => format!("{base}/chat/completions"),
            ProtocolKind::OpenAiResponses => format!("{base}/responses"),
            ProtocolKind::AnthropicMessages => format!("{base}/messages"),
            ProtocolKind::Gemini => format!("{base}/models/{model}:generateContent"),
            ProtocolKind::Ollama => format!("{base}/api/chat"),
            ProtocolKind::QwenOmniRealtime => format!("{base}?model={model}"),
            ProtocolKind::OpenAiRealtime => format!("{base}?model={model}"),
            ProtocolKind::GeminiLive => base.to_owned(),
        }
    }

    pub fn headers(self, api_key: Option<&str>) -> Vec<(&'static str, String)> {
        let mut headers: Vec<(&'static str, String)> = vec![("content-type", "application/json".into())];
        let key = api_key.map(str::to_owned);
        match self.kind {
            ProtocolKind::OpenAiChat | ProtocolKind::OpenAiResponses | ProtocolKind::OpenAiRealtime | ProtocolKind::QwenOmniRealtime => {
                if let Some(key) = key {
                    headers.push(("authorization", format!("Bearer {key}")));
                }
                if matches!(self.kind, ProtocolKind::OpenAiRealtime) {
                    headers.push(("openai-beta", "realtime=v1".into()));
                }
            }
            ProtocolKind::AnthropicMessages => {
                if let Some(key) = key {
                    headers.push(("x-api-key", key));
                }
                headers.push(("anthropic-version", "2023-06-01".into()));
            }
            ProtocolKind::Gemini | ProtocolKind::GeminiLive => {
                if let Some(key) = key {
                    headers.push(("x-goog-api-key", key));
                }
            }
            ProtocolKind::Ollama => {}
        }
        headers
    }

    /// The request body (HTTP) or the ordered event frames (WebSocket) for `request`.
    pub fn build_request(self, request: &ChatRequest) -> Value {
        match self.kind {
            ProtocolKind::OpenAiChat => {
                let mut messages = Vec::new();
                if let Some(system) = &request.system {
                    messages.push(json!({"role": "system", "content": system}));
                }
                messages.extend(request.messages.iter().map(|m| json!({"role": m.role, "content": m.content})));
                let mut body = json!({"model": request.model, "messages": messages, "stream": request.stream});
                if let Some(max) = request.max_tokens {
                    body["max_tokens"] = json!(max);
                }
                if let Some(t) = request.temperature {
                    body["temperature"] = json!(t);
                }
                body
            }
            ProtocolKind::OpenAiResponses => {
                let mut body = json!({"model": request.model, "input": request.messages.iter().map(|m| json!({"role": m.role, "content": m.content})).collect::<Vec<_>>(), "stream": request.stream});
                if let Some(system) = &request.system {
                    body["instructions"] = json!(system);
                }
                if let Some(max) = request.max_tokens {
                    body["max_output_tokens"] = json!(max);
                }
                if let Some(t) = request.temperature {
                    body["temperature"] = json!(t);
                }
                body
            }
            ProtocolKind::AnthropicMessages => {
                let mut body = json!({"model": request.model, "messages": request.messages, "max_tokens": request.max_tokens.unwrap_or(1024), "stream": request.stream});
                if let Some(system) = &request.system {
                    body["system"] = json!(system);
                }
                if let Some(t) = request.temperature {
                    body["temperature"] = json!(t);
                }
                body
            }
            ProtocolKind::Gemini => {
                let contents: Vec<Value> = request.messages.iter().map(|m| json!({"role": if m.role == "assistant" { "model" } else { "user" }, "parts": [{"text": m.content}]})).collect();
                let mut body = json!({"contents": contents});
                if let Some(system) = &request.system {
                    body["systemInstruction"] = json!({"parts": [{"text": system}]});
                }
                let mut config = serde_json::Map::new();
                if let Some(max) = request.max_tokens {
                    config.insert("maxOutputTokens".into(), json!(max));
                }
                if let Some(t) = request.temperature {
                    config.insert("temperature".into(), json!(t));
                }
                if !config.is_empty() {
                    body["generationConfig"] = Value::Object(config);
                }
                body
            }
            ProtocolKind::Ollama => {
                let mut body = json!({"model": request.model, "messages": request.messages, "stream": request.stream});
                if let Some(t) = request.temperature {
                    body["options"] = json!({"temperature": t});
                }
                if let Some(max) = request.max_tokens {
                    body["options"]["num_predict"] = json!(max);
                }
                if let Some(system) = &request.system {
                    for message in body["messages"].as_array_mut().unwrap().iter_mut().skip(1) {
                        message["role"] = json!("user");
                    }
                    body["messages"].as_array_mut().unwrap().insert(0, json!({"role": "system", "content": system}));
                }
                body
            }
            ProtocolKind::QwenOmniRealtime => json!([
                {"header": {"action": "task-start", "streaming": "duplex"}, "payload": {"task_group": "audio", "task": "asr", "function": "recognition", "model": request.model, "parameters": {"format": "mp3"}, "input": {}}},
                {"header": {"action": "continue-task"}, "payload": {"input": {"text": request.messages.last().map(|m| m.content.clone()).unwrap_or_default()}}}
            ]),
            ProtocolKind::OpenAiRealtime => {
                let mut events = vec![json!({"type": "session.update", "session": {"instructions": request.system.clone().unwrap_or_default(), "input_audio_format": "pcm16", "output_audio_format": "pcm16"}})];
                events.extend(request.messages.iter().map(|m| json!({"type": "conversation.item.create", "item": {"type": "message", "role": m.role, "content": [{"type": "input_text", "text": m.content}]}})));
                events.push(json!({"type": "response.create"}));
                Value::Array(events)
            }
            ProtocolKind::GeminiLive => {
                let mut events = vec![json!({"setup": {"model": format!("models/{}", request.model)}})];
                events.push(json!({"clientContent": {"turns": request.messages.iter().map(|m| json!({"role": if m.role == "assistant" { "model" } else { "user" }, "parts": [{"text": m.content}]})).collect::<Vec<_>>(), "turnComplete": true}}));
                Value::Array(events)
            }
        }
    }

    /// Text, usage and raw document from a non-streaming HTTP response body.
    pub fn parse_response(self, body: &Value) -> Result<Reply, String> {
        let (text, usage) = match self.kind {
            ProtocolKind::OpenAiChat => (
                body["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_owned(),
                body["usage"]["prompt_tokens"].as_u64().zip(body["usage"]["completion_tokens"].as_u64()),
            ),
            ProtocolKind::OpenAiResponses => {
                let text = body["output"].as_array().map(|items| {
                    items.iter().filter_map(|item| item["content"].as_array()).flatten().filter(|c| c["type"] == "output_text").filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("")
                }).unwrap_or_default();
                (text, body["usage"]["input_tokens"].as_u64().zip(body["usage"]["output_tokens"].as_u64()))
            }
            ProtocolKind::AnthropicMessages => (
                body["content"].as_array().map(|parts| parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("")).unwrap_or_default(),
                body["usage"]["input_tokens"].as_u64().zip(body["usage"]["output_tokens"].as_u64()),
            ),
            ProtocolKind::Gemini => (
                body["candidates"][0]["content"]["parts"].as_array().map(|parts| parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("")).unwrap_or_default(),
                body["usageMetadata"]["promptTokenCount"].as_u64().zip(body["usageMetadata"]["candidatesTokenCount"].as_u64()),
            ),
            ProtocolKind::Ollama => (
                body["message"]["content"].as_str().unwrap_or_default().to_owned(),
                body["prompt_eval_count"].as_u64().zip(body["eval_count"].as_u64()),
            ),
            ProtocolKind::QwenOmniRealtime | ProtocolKind::OpenAiRealtime | ProtocolKind::GeminiLive => {
                return Err(format!("{} is a WebSocket protocol: parse events with parse_event", self.id()));
            }
        };
        let text = text.trim().to_owned();
        if text.is_empty() {
            return Err(format!("{}: empty completion in {:?}", self.id(), body));
        }
        Ok(Reply { text, usage: usage.map(|(input, output)| Usage { input, output }), raw: body.clone() })
    }

    /// Text carried by one WebSocket event (realtime protocols), `None` for events without text.
    pub fn parse_event(self, event: &Value) -> Option<String> {
        let text = match self.kind {
            ProtocolKind::OpenAiRealtime => {
                if event["type"] != "response.done" {
                    return None;
                }
                event["response"]["output"].as_array()?.iter().filter_map(|item| item["content"].as_array()).flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("")
            }
            ProtocolKind::GeminiLive => event["serverContent"]["modelTurn"]["parts"].as_array()?.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""),
            ProtocolKind::QwenOmniRealtime => event["payload"]["output"]["sentence"]["text"].as_str()?.to_owned(),
            _ => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    /// Maps a non-2xx HTTP answer to the failover reason every provider documents for it.
    pub fn quota_failure(self, status: u16, body: &Value) -> Option<FailoverReason> {
        let code = error_code(body);
        match self.kind {
            ProtocolKind::OpenAiChat | ProtocolKind::OpenAiResponses | ProtocolKind::OpenAiRealtime => match status {
                429 => Some(if code.as_deref().is_some_and(|c| c.contains("insufficient_quota")) { FailoverReason::QuotaExhausted } else { FailoverReason::RateLimited }),
                500 | 502..=504 => Some(FailoverReason::ServiceUnavailable),
                _ => None,
            },
            ProtocolKind::AnthropicMessages => match status {
                429 => Some(FailoverReason::RateLimited),
                529 => Some(FailoverReason::Overloaded),
                402 => Some(FailoverReason::QuotaExhausted),
                500 | 502..=504 => Some(FailoverReason::ServiceUnavailable),
                _ => None,
            },
            ProtocolKind::Gemini => match status {
                429 => Some(if code.as_deref().is_some_and(|c| c.contains("RESOURCE_EXHAUSTED")) { FailoverReason::QuotaExhausted } else { FailoverReason::RateLimited }),
                500 | 502..=504 => Some(FailoverReason::ServiceUnavailable),
                _ => None,
            },
            ProtocolKind::Ollama => match status {
                502..=504 => Some(FailoverReason::ServiceUnavailable),
                429 => Some(FailoverReason::RateLimited),
                _ => None,
            },
            ProtocolKind::QwenOmniRealtime => match status {
                429 => Some(if code.as_deref().is_some_and(|c| c.contains("RateQuota")) { FailoverReason::QuotaExhausted } else { FailoverReason::RateLimited }),
                500 | 502..=504 => Some(FailoverReason::ServiceUnavailable),
                _ => None,
            },
            ProtocolKind::GeminiLive => match status {
                429 => Some(FailoverReason::RateLimited),
                500 | 502..=504 => Some(FailoverReason::ServiceUnavailable),
                _ => None,
            },
        }
    }

    /// WebSocket close codes that mean quota/availability rather than a protocol mistake.
    pub fn ws_close_failure(self, code: u16) -> Option<FailoverReason> {
        match (self.kind, code) {
            (_, 4429) | (_, 4428) => Some(FailoverReason::RateLimited),
            (ProtocolKind::QwenOmniRealtime, 4410) => Some(FailoverReason::QuotaExhausted),
            (ProtocolKind::OpenAiRealtime | ProtocolKind::QwenOmniRealtime, 4411 | 4412) => Some(FailoverReason::QuotaExhausted),
            (_, 1013) => Some(FailoverReason::ServiceUnavailable),
            _ => None,
        }
    }
}

fn error_code(body: &Value) -> Option<String> {
    [&body["error"]["code"], &body["error"]["type"], &body["error"]["status"], &body["code"], &body["header"]["error_code"], &body["header"]["error_message"]]
        .into_iter()
        .find_map(Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ChatRequest {
        ChatRequest::new("gpt-x").system("be brief").user("hi").max_tokens(64)
    }

    #[test]
    fn all_eight_protocols_are_distinct_and_consistently_described() {
        assert_eq!(ALL.len(), 8);
        let ids: Vec<&str> = ALL.iter().map(|p| p.id()).collect();
        let unique: std::collections::BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 8, "{ids:?}");
        assert_eq!(ALL.iter().filter(|p| p.transport() == Transport::Http).count(), 5);
        assert_eq!(ALL.iter().filter(|p| p.transport() == Transport::WebSocket).count(), 3);
        for p in ALL {
            assert_eq!(Protocol::by_id(p.id()), Some(p));
            let url = p.endpoint("", "m");
            assert!(url.starts_with(p.default_base()), "{url}");
            // The model is addressed either in the body (chat protocols) or in the URL (Gemini).
            let body = p.build_request(&request()).to_string();
            assert!(body.contains("gpt-x") || p.endpoint("", "gpt-x").contains("gpt-x"), "{}: {body}", p.id());
            let headers = p.headers(Some("k"));
            assert!(headers.iter().any(|(k, _)| *k == "content-type"));
        }
        assert!(Protocol::by_id("nope").is_none());
    }

    #[test]
    fn http_endpoints_headers_and_bodies_follow_each_vendor_contract() {
        let r = request();
        assert_eq!(Protocol::new(ProtocolKind::OpenAiChat).endpoint("https://x/v1/", "m"), "https://x/v1/chat/completions");
        let openai = Protocol::new(ProtocolKind::OpenAiChat);
        assert!(openai.headers(Some("k")).contains(&("authorization", "Bearer k".into())));
        assert_eq!(openai.build_request(&r)["messages"][0]["role"], "system");
        assert_eq!(openai.build_request(&r)["max_tokens"], 64);
        let responses = Protocol::new(ProtocolKind::OpenAiResponses);
        assert!(responses.endpoint("", "m").ends_with("/responses"));
        assert_eq!(responses.build_request(&r)["instructions"], "be brief");
        assert_eq!(responses.build_request(&r)["max_output_tokens"], 64);
        let anthropic = Protocol::new(ProtocolKind::AnthropicMessages);
        assert!(anthropic.endpoint("", "m").ends_with("/v1/messages"));
        assert!(anthropic.headers(Some("k")).contains(&("x-api-key", "k".into())));
        assert_eq!(anthropic.build_request(&r)["max_tokens"], 64);
        assert_eq!(Protocol::new(ProtocolKind::AnthropicMessages).build_request(&ChatRequest::new("m"))["max_tokens"], 1024);
        let gemini = Protocol::new(ProtocolKind::Gemini);
        assert!(gemini.endpoint("", "gem").ends_with("/models/gem:generateContent"));
        assert!(gemini.headers(Some("k")).contains(&("x-goog-api-key", "k".into())));
        assert_eq!(gemini.build_request(&r)["contents"][0]["parts"][0]["text"], "hi");
        assert_eq!(gemini.build_request(&r)["systemInstruction"]["parts"][0]["text"], "be brief");
        let ollama = Protocol::new(ProtocolKind::Ollama);
        assert!(ollama.endpoint("", "m").starts_with("http://127.0.0.1:11434/api/chat"));
        assert!(ollama.headers(None).len() == 1);
        let body = ollama.build_request(&r);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["options"]["num_predict"], 64);
    }

    #[test]
    fn realtime_protocols_emit_ordered_event_frames() {
        let r = request();
        let openai = Protocol::new(ProtocolKind::OpenAiRealtime).build_request(&r);
        assert_eq!(openai[0]["type"], "session.update");
        assert_eq!(openai[1]["item"]["content"][0]["text"], "hi");
        assert_eq!(openai[2]["type"], "response.create");
        assert!(Protocol::new(ProtocolKind::OpenAiRealtime).endpoint("", "rt").contains("?model=rt"));
        let live = Protocol::new(ProtocolKind::GeminiLive).build_request(&r);
        assert_eq!(live[0]["setup"]["model"], "models/gpt-x");
        assert_eq!(live[1]["clientContent"]["turnComplete"], true);
        let qwen = Protocol::new(ProtocolKind::QwenOmniRealtime).build_request(&r);
        assert_eq!(qwen[0]["header"]["action"], "task-start");
        assert_eq!(qwen[0]["payload"]["model"], "gpt-x");
        assert_eq!(qwen[1]["payload"]["input"]["text"], "hi");
        let p = Protocol::new(ProtocolKind::OpenAiRealtime);
        assert_eq!(p.parse_event(&json!({"type": "response.output_text.delta", "delta": "x"})), None);
        assert_eq!(p.parse_event(&json!({"type": "response.done", "response": {"output": [{"content": [{"type": "output_text", "text": "hel"}, {"type": "output_text", "text": "lo"}]}]}})), Some("hello".into()));
        assert_eq!(Protocol::new(ProtocolKind::GeminiLive).parse_event(&json!({"serverContent": {"modelTurn": {"parts": [{"text": "hey"}]}}})), Some("hey".into()));
        assert_eq!(Protocol::new(ProtocolKind::QwenOmniRealtime).parse_event(&json!({"payload": {"output": {"sentence": {"text": "ni"}}}})), Some("ni".into()));
        assert!(Protocol::new(ProtocolKind::OpenAiRealtime).parse_response(&json!({})).is_err());
    }

    #[test]
    fn responses_parse_text_and_usage_per_protocol() {
        let openai = Protocol::new(ProtocolKind::OpenAiChat).parse_response(&json!({"choices": [{"message": {"content": " hi "}}], "usage": {"prompt_tokens": 3, "completion_tokens": 1}})).unwrap();
        assert_eq!((openai.text.as_str(), openai.usage), ("hi", Some(Usage { input: 3, output: 1 })));
        let responses = Protocol::new(ProtocolKind::OpenAiResponses).parse_response(&json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "a"}, {"type": "refusal", "text": "b"}]}], "usage": {"input_tokens": 5, "output_tokens": 2}})).unwrap();
        assert_eq!(responses.text, "a");
        let anthropic = Protocol::new(ProtocolKind::AnthropicMessages).parse_response(&json!({"content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 1, "output_tokens": 1}})).unwrap();
        assert_eq!(anthropic.text, "ok");
        let gemini = Protocol::new(ProtocolKind::Gemini).parse_response(&json!({"candidates": [{"content": {"parts": [{"text": "g"}]}}], "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 1}})).unwrap();
        assert_eq!(gemini.usage, Some(Usage { input: 2, output: 1 }));
        let ollama = Protocol::new(ProtocolKind::Ollama).parse_response(&json!({"message": {"content": " o "}, "prompt_eval_count": 4, "eval_count": 2})).unwrap();
        assert_eq!(ollama.text, "o");
        assert!(Protocol::new(ProtocolKind::Ollama).parse_response(&json!({"message": {"content": ""}})).is_err(), "empty completion is an error");
    }

    #[test]
    fn quota_signatures_map_to_failover_reasons_per_protocol() {
        let openai = Protocol::new(ProtocolKind::OpenAiChat);
        assert_eq!(openai.quota_failure(429, &json!({"error": {"code": "insufficient_quota"}})), Some(FailoverReason::QuotaExhausted));
        assert_eq!(openai.quota_failure(429, &json!({"error": {"code": "rate_limit_exceeded"}})), Some(FailoverReason::RateLimited));
        assert_eq!(openai.quota_failure(503, &json!({})), Some(FailoverReason::ServiceUnavailable));
        assert_eq!(openai.quota_failure(400, &json!({})), None);
        assert_eq!(Protocol::new(ProtocolKind::OpenAiResponses).quota_failure(429, &json!({"error": {"code": "insufficient_quota"}})), Some(FailoverReason::QuotaExhausted));
        let anthropic = Protocol::new(ProtocolKind::AnthropicMessages);
        assert_eq!(anthropic.quota_failure(529, &json!({"error": {"type": "overloaded_error"}})), Some(FailoverReason::Overloaded));
        assert_eq!(anthropic.quota_failure(429, &json!({"error": {"type": "rate_limit_error"}})), Some(FailoverReason::RateLimited));
        assert_eq!(anthropic.quota_failure(402, &json!({})), Some(FailoverReason::QuotaExhausted));
        let gemini = Protocol::new(ProtocolKind::Gemini);
        assert_eq!(gemini.quota_failure(429, &json!({"error": {"status": "RESOURCE_EXHAUSTED"}})), Some(FailoverReason::QuotaExhausted));
        assert_eq!(gemini.quota_failure(503, &json!({"error": {"status": "UNAVAILABLE"}})), Some(FailoverReason::ServiceUnavailable));
        let ollama = Protocol::new(ProtocolKind::Ollama);
        assert_eq!(ollama.quota_failure(503, &json!({"error": "model is loading"})), Some(FailoverReason::ServiceUnavailable));
        assert_eq!(ollama.quota_failure(404, &json!({"error": "model not found"})), None);
        let qwen = Protocol::new(ProtocolKind::QwenOmniRealtime);
        assert_eq!(qwen.quota_failure(429, &json!({"header": {"error_code": "Throttling.RateQuota"}})), Some(FailoverReason::QuotaExhausted));
        assert_eq!(qwen.quota_failure(429, &json!({"header": {"error_code": "Throttling"}})), Some(FailoverReason::RateLimited));
        assert_eq!(qwen.ws_close_failure(4429), Some(FailoverReason::RateLimited));
        assert_eq!(Protocol::new(ProtocolKind::OpenAiRealtime).ws_close_failure(4411), Some(FailoverReason::QuotaExhausted));
        assert_eq!(Protocol::new(ProtocolKind::GeminiLive).ws_close_failure(1013), Some(FailoverReason::ServiceUnavailable));
        assert_eq!(Protocol::new(ProtocolKind::GeminiLive).ws_close_failure(1000), None);
    }
}
