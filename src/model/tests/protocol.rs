//! Offline mock-server tests of the native protocols over the real transport (plan
//! §9): every selector sends its own request shape to a loopback server, decodes a
//! reply written one byte at a time, and fails closed on truncation, reflection and
//! cancellation. The adapters' modules test their codecs; this is the wire matrix.

use super::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

/// One captured request: the request line, the headers by lowercased name, the body.
struct Captured {
    line: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Whether the text appears anywhere in the request: line, headers or body.
    fn mentions(&self, text: &str) -> bool {
        self.line.contains(text) || self.body.to_string().contains(text)
    }
}

enum Reply {
    /// A complete answer, written one byte at a time when `fragment` is set.
    Body {
        status: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
        fragment: bool,
    },
    /// Headers promise more body than arrives.
    Cut {
        content_type: &'static str,
        body: Vec<u8>,
    },
    /// The connection is held without a byte of a response until the client closes.
    Stall,
    /// Headers and `body` arrive, then the connection is held until the client closes.
    Hold {
        content_type: &'static str,
        body: Vec<u8>,
    },
}

impl Reply {
    fn sse(body: String) -> Self {
        Self::Body {
            status: "200 OK",
            content_type: "text/event-stream",
            body: body.into_bytes(),
            fragment: true,
        }
    }

    fn ndjson(body: String) -> Self {
        Self::Body {
            status: "200 OK",
            content_type: "application/x-ndjson",
            body: body.into_bytes(),
            fragment: true,
        }
    }

    fn json(status: &'static str, body: Value) -> Self {
        Self::Body {
            status,
            content_type: "application/json",
            body: body.to_string().into_bytes(),
            fragment: false,
        }
    }
}

struct Mock {
    base: String,
    requests: mpsc::Receiver<Captured>,
    hits: Arc<AtomicUsize>,
    /// How many held connections the client closed.
    closed: Arc<AtomicUsize>,
}

/// Serves one reply per connection on a loopback port, capturing every request.
fn serve(replies: Vec<Reply>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let closed = Arc::new(AtomicUsize::new(0));
    let shut = closed.clone();
    std::thread::spawn(move || {
        for reply in replies {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    return;
                }
                request.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&request).into_owned();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            let mut data = vec![0; length];
            if socket.read_exact(&mut data).is_err() {
                return;
            }
            let body = serde_json::from_slice(&data).unwrap_or(Value::Null);
            let mut lines = head.lines();
            let line = lines.next().unwrap_or_default().to_owned();
            let headers = lines
                .filter_map(|text| text.split_once(':'))
                .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_owned()))
                .collect();
            seen.fetch_add(1, Ordering::SeqCst);
            if tx
                .send(Captured {
                    line,
                    headers,
                    body,
                })
                .is_err()
            {
                return;
            }
            let respond = |socket: &mut std::net::TcpStream, text: String| -> bool {
                socket.write_all(text.as_bytes()).is_ok()
            };
            match reply {
                Reply::Body {
                    status,
                    content_type,
                    body,
                    fragment,
                } => {
                    if !respond(
                        &mut socket,
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        ),
                    ) {
                        continue;
                    }
                    if fragment {
                        for byte in body {
                            if socket.write_all(&[byte]).is_err() {
                                break;
                            }
                            std::thread::sleep(Duration::from_micros(40));
                        }
                    } else {
                        let _ = socket.write_all(&body);
                    }
                }
                Reply::Cut { content_type, body } => {
                    respond(
                        &mut socket,
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len() + 64
                        ),
                    );
                    let _ = socket.write_all(&body);
                }
                Reply::Stall => {
                    if matches!(socket.read(&mut byte), Ok(0)) {
                        shut.fetch_add(1, Ordering::SeqCst);
                    }
                }
                Reply::Hold { content_type, body } => {
                    respond(
                        &mut socket,
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len() + 64
                        ),
                    );
                    let _ = socket.write_all(&body);
                    if matches!(socket.read(&mut byte), Ok(0)) {
                        shut.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
    });
    Mock {
        base,
        requests: rx,
        hits,
        closed,
    }
}

/// A loopback port nothing listens on: a connection must be refused.
fn closed_port() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

/// The Anthropic Messages stream of plan §4: signed thinking, text in two deltas,
/// a terminal `message_stop`; `stop` adds or omits the terminal event.
fn anthropic_stream(pieces: &[&str], stop: bool) -> String {
    let mut out = Vec::new();
    let mut event =
        |name: &str, value: Value| out.push(format!("event: {name}\ndata: {value}\n\n"));
    event(
        "message_start",
        json!({"type": "message_start", "message": {"role": "assistant", "usage": {"input_tokens": 10, "output_tokens": 1}}}),
    );
    event(
        "content_block_start",
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
    );
    event(
        "content_block_delta",
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "let me "}}),
    );
    event(
        "content_block_delta",
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig-fixture"}}),
    );
    event(
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 0}),
    );
    event(
        "content_block_start",
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
    );
    for piece in pieces {
        event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": piece}}),
        );
    }
    event(
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 1}),
    );
    if stop {
        event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        );
        event("message_stop", json!({"type": "message_stop"}));
    }
    out.concat()
}

/// The Gemini `generateContent` stream: a thought, text, `STOP`, then metadata.
fn gemini_stream() -> String {
    [
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "thinking", "thought": true}]}, "index": 0}], "usageMetadata": {"promptTokenCount": 10, "totalTokenCount": 10}}),
        json!({"candidates": [{"content": {"parts": [{"text": "Hello"}]}, "index": 0}]}),
        json!({"candidates": [{"content": {"parts": []}, "finishReason": "STOP", "index": 0}]}),
        json!({"usageMetadata": {"candidatesTokenCount": 2, "thoughtsTokenCount": 3, "cachedContentTokenCount": 4, "totalTokenCount": 19}}),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .collect()
}

/// The Ollama `/api/chat` NDJSON stream: thinking, text, two calls, one `done`.
fn ollama_stream() -> String {
    [
        json!({"message": {"role": "assistant", "thinking": "hmm"}, "done": false}),
        json!({"message": {"role": "assistant", "content": "Hel"}, "done": false}),
        json!({"message": {"role": "assistant", "content": "lo", "tool_calls": [{"function": {"name": "read", "arguments": {"path": "x"}, "index": 0}, "id": "real1"}]}, "done": false}),
        json!({"message": {"role": "assistant", "tool_calls": [{"function": {"name": "read", "arguments": {"path": "x"}, "index": 0}, "id": "real1"}, {"function": {"name": "ls", "arguments": "{}", "index": 1}}]}, "done": false}),
        json!({"done": true, "done_reason": "tool_calls", "prompt_eval_count": 12, "eval_count": 3}),
    ]
    .iter()
    .map(|record| format!("{record}\r\n"))
    .collect()
}

/// A Chat Completions stream in the legacy shape.
fn chat_stream(text: &str) -> String {
    let mut out = String::new();
    for (delta, finish) in [
        (json!({"role": "assistant", "content": text}), Value::Null),
        (json!({}), json!("stop")),
    ] {
        out.push_str(&format!(
            "data: {}\n\n",
            json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}], "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}})
        ));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

/// A Responses stream with one text item and a completed snapshot.
fn responses_stream(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({"type": "response.completed", "response": {"status": "completed", "error": null, "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}, "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}]}})
    )
}

#[tokio::test]
async fn responses_reject_whitespace_only_without_replay_but_preserve_answers_and_calls() {
    let blank = " \t\n";
    for (text, with_call) in [(blank, false), ("ok", false), (" \t\na b\n ", false), (blank, true)] {
        let mut output = vec![json!({"type":"message","content":[{"type":"output_text","text":text}]})];
        if with_call {
            output.push(json!({"type":"function_call","name":"lookup","arguments":"{}","call_id":"c"}));
        }
        let response = json!({"status":"completed","output":output});
        let stream = format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"type":"response.output_text.delta","delta":text}),
            json!({"type":"response.completed","response":response}),
        );
        for reply in [Reply::sse(stream), Reply::json("200 OK", response)] {
            let mock = serve(vec![reply]);
            let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
            let (result, shown, _, retries) = turn(&model, &system_and_user()).await;
            if text == blank && !with_call {
                assert!(result.is_err());
            } else {
                let (message, _) = result.unwrap();
                assert_eq!(message["content"], text);
                if with_call {
                    assert_eq!(message["tool_calls"][0]["id"], "c");
                }
            }
            assert_eq!(shown, text);
            assert!(retries.is_empty());
            assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn responses_require_final_confirmation_of_streamed_text_without_replay() {
    let message = |text: &str| json!({"type":"message","content":[{"type":"output_text","text":text}]});
    for (response, expected) in [
        (json!({}), None),
        (json!({"output":[]}), None),
        (json!({"output":[{"type":"message","content":[]}]}), None),
        (json!({"output":[{"type":"reasoning"},message("Hi")]}), None),
        (json!({"output":[message("No")]}), None),
        (json!({"output":[message("H")]}), None),
        (json!({"output":[message("Hi!")]}), Some("Hi!")),
    ] {
        let stream = [
            json!({"type":"response.output_text.delta","delta":"Hi"}),
            json!({"type":"response.output_text.done","text":"Hi"}),
            json!({"type":"response.output_item.done","item":message("Hi")}),
            json!({"type":"response.completed","response":response}),
        ]
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
        let mock = serve(vec![Reply::sse(stream)]);
        let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
        let (result, text, _, retries) = turn(&model, &system_and_user()).await;
        match expected {
            Some(full) => assert_eq!(result.unwrap().0["content"], full),
            None => assert!(result.is_err(), "{response}"),
        }
        assert_eq!(text, expected.unwrap_or("Hi"));
        assert!(retries.is_empty());
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
    }
}

fn system_and_user() -> Vec<Value> {
    vec![json!({"role": "system", "content": "S1"}), user("hi")]
}

/// Runs one turn and drains the progress channel into the outcome, the shown text,
/// the shown thought and every retry notice (attempt, reason).
async fn turn(
    model: &Model,
    history: &[Value],
) -> (Result<(Value, Usage)>, String, String, Vec<(usize, String)>) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let result = model.complete_with_usage(history, &[], &tx).await;
    let (mut text, mut thought) = (String::new(), String::new());
    let mut retries = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::Delta(part) => text.push_str(&part),
            Event::Thinking(part) => thought.push_str(&part),
            Event::Retry {
                attempt, reason, ..
            } => retries.push((attempt, reason)),
            Event::Thought(_) | Event::Usage { .. } => (),
            other => panic!("unexpected progress event {other:?}"),
        }
    }
    (result, text, thought, retries)
}

#[tokio::test]
async fn anthropic_sends_messages_with_its_own_headers_and_decodes_a_fragmented_stream() {
    let mock = serve(vec![Reply::sse(anthropic_stream(&["Hi the", "re!"], true))]);
    let mut model = Model::configure_with(
        &format!("{}/v1", mock.base),
        Some("sk-ant-fixture".into()),
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    // The engine's "show thinking" switch; the request itself is unchanged by it.
    model.progress = Some(true);
    let (result, text, thought, _) = turn(&model, &system_and_user()).await;
    let (message, usage) = result.unwrap();
    let request = mock.requests.recv().unwrap();
    assert!(
        request.line.starts_with("POST /v1/messages HTTP/1.1"),
        "{}",
        request.line
    );
    assert_eq!(request.header("x-api-key"), Some("sk-ant-fixture"));
    assert_eq!(
        request.header("anthropic-version"),
        Some(anthropic::VERSION)
    );
    assert_eq!(request.header("accept"), Some(wire::SSE));
    assert_eq!(
        request.header("authorization"),
        None,
        "never both credentials"
    );
    assert_eq!(request.body["model"], "claude-sonnet-4-5");
    assert_eq!(request.body["stream"], true);
    assert_eq!(
        request.body["max_tokens"], 8192,
        "the policy without thinking"
    );
    assert_eq!(
        request.body["system"],
        json!([{"type": "text", "text": "S1"}])
    );
    assert_eq!(
        request.body["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "hi"}]}])
    );
    for foreign in ["tools", "temperature", "thinking", "input", "contents"] {
        assert!(request.body.get(foreign).is_none(), "{foreign}");
    }
    assert_eq!(message["content"], "Hi there!");
    assert_eq!(
        usage,
        Usage {
            prompt: 10,
            completion: 5,
            total: 0,
            cached: 0,
            reasoning: 0
        }
    );
    assert_eq!(message["lyon_native"]["v"], 1);
    assert_eq!(message["lyon_native"]["api"], "anthropic");
    assert_eq!(
        message["lyon_native"]["parts"][0]["signature"],
        "sig-fixture"
    );
    assert_eq!(
        (text, thought),
        ("Hi there!".to_owned(), "let me ".to_owned())
    );
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gemini_sends_its_key_header_never_a_query_and_decodes_a_fragmented_stream() {
    let mock = serve(vec![Reply::sse(gemini_stream())]);
    let mut model = Model::configure_with(
        &format!("{}/v1beta", mock.base),
        Some("AIza-fixture-0123456789".into()),
        "gemini-2.5-pro",
        true,
        Api::Gemini,
        Options::default(),
    )
    .unwrap();
    model.progress = Some(true);
    let (result, text, thought, _) = turn(&model, &system_and_user()).await;
    let (message, usage) = result.unwrap();
    // The engine's canonical assistant turn, under the role every codec shares.
    assert_eq!(message["role"], "assistant", "{message}");
    let request = mock.requests.recv().unwrap();
    assert!(
        request.line.starts_with(
            "POST /v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse HTTP/1.1"
        ),
        "{}",
        request.line
    );
    assert!(!request.mentions("AIza-fixture"), "no key in any URL");
    assert_eq!(
        request.header("x-goog-api-key"),
        Some("AIza-fixture-0123456789")
    );
    assert_eq!(request.header("authorization"), None);
    assert_eq!(request.header("accept"), Some(wire::SSE));
    assert_eq!(request.body["systemInstruction"]["parts"][0]["text"], "S1");
    assert_eq!(request.body["contents"][0]["role"], "user");
    assert_eq!(request.body["contents"][0]["parts"][0]["text"], "hi");
    for foreign in ["model", "messages", "system", "stream", "tools"] {
        assert!(request.body.get(foreign).is_none(), "{foreign}");
    }
    assert_eq!(
        request.body["generationConfig"],
        json!({"candidateCount": 1}),
        "no thinkingConfig or maxOutputTokens unless asked"
    );
    assert_eq!(message["content"], "Hello");
    assert_eq!(
        usage,
        Usage {
            prompt: 10,
            completion: 5,
            total: 19,
            cached: 4,
            reasoning: 3
        }
    );
    assert_eq!(message["lyon_native"]["api"], "gemini");
    assert_eq!((text, thought), ("Hello".to_owned(), "thinking".to_owned()));
}

#[tokio::test]
async fn azure_routes_by_deployment_with_one_version_and_exactly_one_auth_header() {
    let mock = serve(vec![
        Reply::sse(chat_stream("ok")),
        Reply::sse(responses_stream("fine")),
    ]);
    // Chat: the deployment in the path, the version once, `api-key` alone.
    let options = Options {
        api_version: Some("2024-10-21".into()),
        auth: Some(wire::AuthMode::ApiKey),
        ..Default::default()
    };
    let chat = Model::configure_with(
        &mock.base,
        Some("azure-fixture".into()),
        "gpt-4o",
        true,
        Api::Azure,
        options,
    )
    .unwrap();
    let (result, text, _, _) = turn(&chat, &[user("hi")]).await;
    let (message, _) = result.unwrap();
    let request = mock.requests.recv().unwrap();
    assert!(
        request.line.starts_with(
            "POST /openai/deployments/gpt-4o/chat/completions?api-version=2024-10-21 HTTP/1.1"
        ),
        "{}",
        request.line
    );
    assert_eq!(request.line.matches("api-version").count(), 1);
    assert_eq!(request.header("api-key"), Some("azure-fixture"));
    assert_eq!(
        request.header("authorization"),
        None,
        "exactly one credential"
    );
    assert!(
        request.body.get("model").is_none(),
        "no model on the deployment route"
    );
    assert_eq!(request.body["messages"][0]["content"], "hi");
    assert_eq!(
        (message["content"].as_str(), text.as_str()),
        (Some("ok"), "ok")
    );
    // Responses: an unversioned root, the default preview version, Bearer alone, the
    // deployment named as `model`.
    let options = Options {
        auth: Some(wire::AuthMode::Bearer),
        ..Default::default()
    };
    let responses = Model::configure_with(
        &mock.base,
        Some("bearer-fixture".into()),
        "gpt-5",
        true,
        Api::AzureResponses,
        options,
    )
    .unwrap();
    let (result, text, _, _) = turn(&responses, &[user("hi")]).await;
    let (message, usage) = result.unwrap();
    let request = mock.requests.recv().unwrap();
    assert!(
        request
            .line
            .starts_with("POST /openai/responses?api-version=2025-03-01-preview HTTP/1.1"),
        "{}",
        request.line
    );
    assert_eq!(
        request.header("authorization"),
        Some("Bearer bearer-fixture")
    );
    assert_eq!(request.header("api-key"), None, "exactly one credential");
    assert_eq!(request.body["model"], "gpt-5");
    assert_eq!(request.body["input"][0]["content"], "hi");
    assert_eq!(message["content"], "fine");
    assert_eq!(text, "fine");
    assert_eq!(usage.prompt, 3);
    assert_eq!(mock.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn ollama_streams_ndjson_keyless_and_sends_tuning_only_when_asked() {
    let mock = serve(vec![
        Reply::ndjson(ollama_stream()),
        Reply::ndjson(ollama_stream()),
    ]);
    let options = Options {
        num_ctx: Some(8192),
        keep_alive: Some("10m".into()),
        ..Default::default()
    };
    let mut tuned =
        Model::configure_with(&mock.base, None, "llama3", true, Api::Ollama, options).unwrap();
    tuned.progress = Some(true);
    let (result, text, thought, _) = turn(&tuned, &system_and_user()).await;
    let (message, usage) = result.unwrap();
    let request = mock.requests.recv().unwrap();
    assert!(
        request.line.starts_with("POST /api/chat HTTP/1.1"),
        "{}",
        request.line
    );
    for name in ["authorization", "x-api-key", "api-key", "x-goog-api-key"] {
        assert_eq!(
            request.header(name),
            None,
            "a local endpoint needs no credential"
        );
    }
    assert_eq!(request.header("accept"), Some(wire::NDJSON));
    assert_eq!(request.body["model"], "llama3");
    assert_eq!(request.body["stream"], true);
    assert_eq!(request.body["messages"][0]["role"], "system");
    assert_eq!(request.body["options"]["num_ctx"], 8192);
    assert_eq!(request.body["keep_alive"], "10m");
    assert_eq!(message["content"], "Hello");
    let calls = message["tool_calls"].as_array().unwrap();
    assert_eq!(
        (
            calls[0]["id"].as_str(),
            calls[1]["id"].as_str(),
            calls[1]["function"]["name"].as_str()
        ),
        (Some("real1"), Some("call_ollama_0_1"), Some("ls"))
    );
    assert_eq!(
        usage,
        Usage {
            prompt: 12,
            completion: 3,
            total: 15,
            cached: 0,
            reasoning: 0
        }
    );
    assert_eq!((text, thought), ("Hello".to_owned(), "hmm".to_owned()));
    // Default tuning sends neither field.
    let plain = Model::configure_with(
        &mock.base,
        None,
        "llama3",
        true,
        Api::Ollama,
        Options::default(),
    )
    .unwrap();
    turn(&plain, &[user("hi")]).await.0.unwrap();
    let request = mock.requests.recv().unwrap();
    for foreign in ["options", "keep_alive", "max_tokens"] {
        assert!(request.body.get(foreign).is_none(), "{foreign}");
    }
}

#[tokio::test]
async fn responses_falls_back_to_chat_on_404_but_never_azure_and_never_on_auth_errors() {
    let mock = serve(vec![
        Reply::json(
            "404 Not Found",
            json!({"error": {"message": "no responses here"}}),
        ),
        Reply::sse(chat_stream("ok")),
    ]);
    let model = Model::configure_with(
        &format!("{}/v1", mock.base),
        Some("k-fixture".into()),
        "gpt-5",
        true,
        Api::Responses,
        Options::default(),
    )
    .unwrap();
    let (result, text, _, _) = turn(&model, &[user("hi")]).await;
    assert_eq!(result.unwrap().0["content"], "ok");
    assert_eq!(text, "ok", "one output, not two");
    let first = mock.requests.recv().unwrap();
    let second = mock.requests.recv().unwrap();
    assert!(first.line.starts_with("POST /v1/responses"));
    assert!(second.line.starts_with("POST /v1/chat/completions"));
    assert!(second.body.get("input").is_none(), "the Chat body shape");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 2);

    // 401 is final: never a reason to change codec.
    let mock = serve(vec![Reply::json(
        "401 Unauthorized",
        json!({"error": {"message": "bad key"}}),
    )]);
    let model = Model::configure_with(
        &format!("{}/v1", mock.base),
        Some("k-fixture".into()),
        "gpt-5",
        true,
        Api::Responses,
        Options::default(),
    )
    .unwrap();
    let error = turn(&model, &[user("hi")]).await.0.unwrap_err().to_string();
    assert_eq!(error, "model HTTP 401: bad key");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);

    // Azure answers 404 for a missing deployment: final, no Chat attempt.
    let mock = serve(vec![Reply::json(
        "404 Not Found",
        json!({"error": {"code": "404", "message": "DeploymentNotFound"}}),
    )]);
    let model = Model::configure_with(
        &mock.base,
        Some("k-fixture".into()),
        "gpt-5",
        true,
        Api::AzureResponses,
        Options::default(),
    )
    .unwrap();
    let error = turn(&model, &[user("hi")]).await.0.unwrap_err().to_string();
    assert!(error.starts_with("model HTTP 404"), "{error}");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn chat_keeps_its_request_snapshot_and_the_bare_host_v1_adoption() {
    let mock = serve(vec![
        Reply::sse(chat_stream("ok")),
        // Discovery at a bare host: `/models` is missing, `/v1/models` answers.
        Reply::json(
            "404 Not Found",
            json!({"error": {"message": "no models here"}}),
        ),
        Reply::json(
            "200 OK",
            json!({"object": "list", "data": [{"id": "gpt-4o", "object": "model"}]}),
        ),
    ]);
    let model = Model::configure_with(
        &mock.base,
        Some("k-fixture".into()),
        "gpt-4o",
        true,
        Api::Chat,
        Options::default(),
    )
    .unwrap();
    let (result, _, _, _) = turn(&model, &[user("hi")]).await;
    assert_eq!(result.unwrap().0["content"], "ok");
    let request = mock.requests.recv().unwrap();
    assert!(
        request.line.starts_with("POST /chat/completions HTTP/1.1"),
        "no /v1 invented: {}",
        request.line
    );
    assert_eq!(request.header("authorization"), Some("Bearer k-fixture"));
    assert_ne!(
        request.header("accept"),
        Some(wire::SSE),
        "no Accept is pinned"
    );
    assert_eq!(request.body["model"], "gpt-4o");
    assert_eq!(request.body["stream"], true);
    for foreign in ["input", "contents", "max_tokens", "system"] {
        assert!(request.body.get(foreign).is_none(), "{foreign}");
    }
    let listed = Model::discover_with(
        Api::Chat,
        &mock.base,
        Some("k-fixture"),
        true,
        &Options::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        listed,
        (vec!["gpt-4o".to_owned()], format!("{}/v1", mock.base)),
        "the bare host adopts /v1"
    );
    let probe = mock.requests.recv().unwrap();
    let adopt = mock.requests.recv().unwrap();
    assert!(
        probe.line.starts_with("GET /models HTTP/1.1"),
        "{}",
        probe.line
    );
    assert!(
        adopt.line.starts_with("GET /v1/models HTTP/1.1"),
        "{}",
        adopt.line
    );
    assert_eq!(adopt.header("authorization"), Some("Bearer k-fixture"));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_529_is_retried_on_the_same_route_and_then_succeeds() {
    let mock = serve(vec![
        Reply::json(
            "529 Overloaded",
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        ),
        Reply::sse(anthropic_stream(&["Hi"], true)),
    ]);
    let model = Model::configure_with(
        &format!("{}/v1", mock.base),
        Some("sk-ant-fixture".into()),
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    let (result, text, _, retries) = turn(&model, &system_and_user()).await;
    assert_eq!(result.unwrap().0["content"], "Hi");
    assert_eq!(text, "Hi", "the retry's output, shown once");
    assert_eq!(retries.len(), 1, "{retries:?}");
    assert_eq!(retries[0].0, 1);
    assert!(
        retries[0].1.starts_with("model HTTP 529"),
        "{}",
        retries[0].1
    );
    assert_eq!(
        mock.hits.load(Ordering::SeqCst),
        2,
        "one retry, no codec switch"
    );
    for _ in 0..2 {
        let request = mock.requests.recv().unwrap();
        assert!(
            request.line.starts_with("POST /v1/messages HTTP/1.1"),
            "{}",
            request.line
        );
    }
}

#[tokio::test]
async fn a_stream_that_ends_early_fails_closed_without_a_retry() {
    let key = Some("sk-ant-fixture".to_owned());
    let anthropic = |base: &str| {
        Model::configure_with(
            base,
            key.clone(),
            "claude-sonnet-4-5",
            true,
            Api::Anthropic,
            Options::default(),
        )
        .unwrap()
    };
    // The terminal record completes the reply: bytes promised after it do not matter.
    let mock = serve(vec![Reply::Cut {
        content_type: "text/event-stream",
        body: anthropic_stream(&["Hi"], true).into_bytes(),
    }]);
    let model = anthropic(&format!("{}/v1", mock.base));
    let (result, text, _, retries) = turn(&model, &system_and_user()).await;
    assert_eq!(result.unwrap().0["content"], "Hi");
    assert_eq!(text, "Hi");
    assert!(retries.is_empty(), "{retries:?}");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);

    // The connection dies before the terminal record after text was shown.
    let mock = serve(vec![Reply::Cut {
        content_type: "text/event-stream",
        body: anthropic_stream(&["Hi"], false).into_bytes(),
    }]);
    let model = anthropic(&format!("{}/v1", mock.base));
    let (result, text, _, retries) = turn(&model, &system_and_user()).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "model response interrupted"
    );
    assert_eq!(text, "Hi");
    assert!(retries.is_empty(), "{retries:?}");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);

    // A clean EOF before the terminal record, on each native protocol.
    let cases = [
        (
            Api::Anthropic,
            Reply::sse(anthropic_stream(&["Hi"], false)),
            "/v1/messages",
            key.clone(),
        ),
        (
            Api::Gemini,
            Reply::sse(gemini_stream().replace("\"finishReason\":\"STOP\",", "")),
            "/v1beta",
            Some("AIza-fixture-0123456789".to_owned()),
        ),
        (
            Api::Ollama,
            Reply::ndjson(
                ollama_stream()
                    .lines()
                    .filter(|line| !line.contains("\"done\":true"))
                    .map(|line| format!("{line}\n"))
                    .collect::<String>(),
            ),
            "",
            None,
        ),
    ];
    for (api, reply, prefix, key) in cases {
        let mock = serve(vec![reply]);
        let model = Model::configure_with(
            &format!("{}{}", mock.base, prefix),
            key,
            match api {
                Api::Anthropic => "claude-sonnet-4-5",
                Api::Gemini => "gemini-2.5-pro",
                _ => "llama3",
            },
            true,
            api,
            Options::default(),
        )
        .unwrap();
        let (result, text, _, retries) = turn(&model, &system_and_user()).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "truncated model stream", "{api:?}: {error}");
        assert!(!text.is_empty(), "{api:?}: nothing was shown");
        assert!(retries.is_empty(), "{api:?}: {retries:?}");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1, "{api:?}");
    }
}

#[tokio::test]
async fn a_dropped_turn_closes_the_connection() {
    // Mid-stream, after text was shown; and before a byte of a response arrived.
    let replies = [
        Reply::Hold {
            content_type: "text/event-stream",
            body: anthropic_stream(&["Hi"], false).into_bytes(),
        },
        Reply::Stall,
    ];
    for reply in replies {
        let mock = serve(vec![reply]);
        let model = Model::configure_with(
            &format!("{}/v1", mock.base),
            Some("sk-ant-fixture".into()),
            "claude-sonnet-4-5",
            true,
            Api::Anthropic,
            Options::default(),
        )
        .unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let history = system_and_user();
        let held = model.complete_with_usage(&history, &[], &tx);
        // The engine cancels by dropping the turn's future.
        assert!(
            tokio::time::timeout(Duration::from_millis(400), held)
                .await
                .is_err(),
            "the held stream never finishes"
        );
        drop(rx);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mock.closed.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            mock.closed.load(Ordering::SeqCst),
            1,
            "the server saw the client close"
        );
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1, "no retry after a drop");
    }
}

#[tokio::test]
async fn a_refused_connection_is_unavailable_on_a_native_protocol() {
    let model = Model::configure_with(
        &closed_port(),
        Some("sk-ant-fixture".into()),
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    let (result, _, _, retries) = turn(&model, &[user("hi")]).await;
    let error = result.unwrap_err().to_string();
    assert!(
        error == CONNECT_FAILED || error == REQUEST_FAILED,
        "{error}"
    );
    assert_eq!(switchable(&error), Some(Switch::Unavailable), "{error}");
    assert!(retries.len() <= RETRY_LIMIT, "{retries:?}");
}

#[tokio::test]
async fn lyon_native_replays_signed_parts_only_for_the_same_source() {
    let mock = serve(vec![
        Reply::sse(anthropic_stream(&["Hi"], true)),
        Reply::sse(anthropic_stream(&["ok"], true)),
        Reply::sse(anthropic_stream(&["ok"], true)),
    ]);
    let base = format!("{}/v1", mock.base);
    let key = Some("sk-ant-fixture".to_owned());
    let same = Model::configure_with(
        &base,
        key.clone(),
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    let (first, _) = turn(&same, &system_and_user()).await.0.unwrap();
    mock.requests.recv().unwrap();
    assert_eq!(first["lyon_native"]["api"], "anthropic");
    assert_eq!(first["lyon_native"]["parts"][0]["kind"], "thinking");
    assert_eq!(first["lyon_native"]["parts"][1]["kind"], "text");
    let mut history = system_and_user();
    history.push(first);
    history.push(user("again"));
    let signed = json!({"type": "thinking", "thinking": "let me ", "signature": "sig-fixture"});
    let plain = json!([{"type": "text", "text": "Hi"}]);

    // Same source: the signed thinking block replays ahead of the text.
    turn(&same, &history).await.0.unwrap();
    let replay = mock.requests.recv().unwrap();
    assert_eq!(replay.body["messages"][1]["content"][0], signed);
    assert_eq!(replay.body["messages"][1]["content"][1], plain[0]);

    // Another model: stripped to public text.
    let other = Model::configure_with(
        &base,
        key.clone(),
        "claude-opus-4-1",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    turn(&other, &history).await.0.unwrap();
    let replay = mock.requests.recv().unwrap();
    assert_eq!(replay.body["messages"][1]["content"], plain);
    assert!(!replay.body.to_string().contains("sig-fixture"));

    // Another protocol: no thought signature and no thought part reaches Gemini.
    let google = serve(vec![Reply::sse(gemini_stream())]);
    let gemini = Model::configure_with(
        &format!("{}/v1beta", google.base),
        Some("AIza-fixture-0123456789".into()),
        "gemini-2.5-pro",
        true,
        Api::Gemini,
        Options::default(),
    )
    .unwrap();
    turn(&gemini, &history).await.0.unwrap();
    let replay = google.requests.recv().unwrap();
    assert_eq!(replay.body["contents"][1]["role"], "model");
    assert_eq!(replay.body["contents"][1]["parts"], json!([{"text": "Hi"}]));
    assert!(!replay.body.to_string().contains("sig-fixture"));

    // Another endpoint with the same model and key: a different source.
    let elsewhere = serve(vec![Reply::sse(anthropic_stream(&["ok"], true))]);
    let moved = Model::configure_with(
        &format!("{}/v1", elsewhere.base),
        key,
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    turn(&moved, &history).await.0.unwrap();
    let replay = elsewhere.requests.recv().unwrap();
    assert_eq!(replay.body["messages"][1]["content"], plain);
    assert!(!replay.body.to_string().contains("sig-fixture"));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 3);
    assert_eq!(google.hits.load(Ordering::SeqCst), 1);
    assert_eq!(elsewhere.hits.load(Ordering::SeqCst), 1);
}

/// The Gemini stream with a signed thought, a text and the STOP record.
fn gemini_signed_stream() -> String {
    [
        json!({"candidates": [{"content": {"parts": [{"text": "let me ", "thought": true, "thoughtSignature": "gsig-fixture"}]}, "index": 0}]}),
        json!({"candidates": [{"content": {"parts": [{"text": "Hello"}]}, "index": 0}]}),
        json!({"candidates": [{"content": {"parts": []}, "finishReason": "STOP", "index": 0}]}),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .collect()
}

#[tokio::test]
async fn gemini_replays_thought_signatures_only_for_the_same_source() {
    let mock = serve(vec![
        Reply::sse(gemini_signed_stream()),
        Reply::sse(gemini_signed_stream()),
        Reply::sse(gemini_signed_stream()),
    ]);
    let base = format!("{}/v1beta", mock.base);
    let key = Some("AIza-fixture-0123456789".to_owned());
    let same = Model::configure_with(
        &base,
        key.clone(),
        "gemini-2.5-pro",
        true,
        Api::Gemini,
        Options::default(),
    )
    .unwrap();
    let (first, _) = turn(&same, &system_and_user()).await.0.unwrap();
    mock.requests.recv().unwrap();
    assert_eq!(first["role"], "assistant");
    assert_eq!(first["lyon_native"]["api"], "gemini");
    assert_eq!(first["lyon_native"]["parts"][0]["kind"], "thought");
    assert_eq!(
        first["lyon_native"]["parts"][0]["thoughtSignature"],
        "gsig-fixture"
    );
    let mut history = system_and_user();
    history.push(first);
    history.push(user("again"));
    let signed = json!([
        {"text": "let me ", "thoughtSignature": "gsig-fixture"},
        {"text": "Hello"}
    ]);
    let plain = json!([{"text": "Hello"}]);

    // Same source: the signed thought and the text replay as one model turn.
    turn(&same, &history).await.0.unwrap();
    let replay = mock.requests.recv().unwrap();
    assert_eq!(replay.body["contents"][1]["role"], "model");
    assert_eq!(replay.body["contents"][1]["parts"], signed);

    // Another model under the same key: only the public text.
    let other = Model::configure_with(
        &base,
        key,
        "gemini-2.5-flash",
        true,
        Api::Gemini,
        Options::default(),
    )
    .unwrap();
    turn(&other, &history).await.0.unwrap();
    let replay = mock.requests.recv().unwrap();
    assert_eq!(replay.body["contents"][1]["parts"], plain);
    assert!(!replay.body.to_string().contains("gsig-fixture"));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_key_split_across_deltas_or_echoed_by_the_provider_never_leaves_the_model_layer() {
    let base_stream = anthropic_stream(&["sk-ant-", "fixture"], true);
    let mock = serve(vec![Reply::sse(base_stream)]);
    let model = Model::configure_with(
        &format!("{}/v1", mock.base),
        Some("sk-ant-fixture".into()),
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    let (result, text, thought, retries) = turn(&model, &system_and_user()).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "model returned a credential"
    );
    assert!(
        text.is_empty() && !thought.contains("fixture"),
        "{text} {thought}"
    );
    assert!(retries.is_empty(), "{retries:?}");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);

    // The key inside an HTTP error body: dropped from the message we keep.
    let mock = serve(vec![Reply::json(
        "401 Unauthorized",
        json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key sk-ant-fixture"}}),
    )]);
    let model = Model::configure_with(
        &format!("{}/v1", mock.base),
        Some("sk-ant-fixture".into()),
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    let (result, _, _, retries) = turn(&model, &[user("hi")]).await;
    let error = result.unwrap_err().to_string();
    assert!(error.starts_with("model HTTP 401"), "{error}");
    assert!(
        !error.contains("sk-ant-fixture") && !error.contains("sk-ant-"),
        "{error}"
    );
    assert!(retries.is_empty(), "{retries:?}");

    // Gemini: the key travels only as a header, never as a query, on errors too.
    let mock = serve(vec![Reply::json(
        "400 Bad Request",
        json!({"error": {"code": 400, "message": "API key not valid. AIza-fixture-0123456789", "status": "INVALID_ARGUMENT"}}),
    )]);
    let model = Model::configure_with(
        &format!("{}/v1beta", mock.base),
        Some("AIza-fixture-0123456789".into()),
        "gemini-2.5-pro",
        true,
        Api::Gemini,
        Options::default(),
    )
    .unwrap();
    let (result, _, _, _) = turn(&model, &[user("hi")]).await;
    let error = result.unwrap_err().to_string();
    assert!(error.starts_with("model HTTP 400"), "{error}");
    assert!(!error.contains("AIza-fixture"), "{error}");
    let request = mock.requests.recv().unwrap();
    assert_eq!(
        request.header("x-goog-api-key"),
        Some("AIza-fixture-0123456789")
    );
    assert!(
        !request.line.contains("key=") && !request.line.contains("AIza"),
        "{}",
        request.line
    );
}

#[tokio::test]
async fn native_listings_page_with_their_own_headers_and_filter_a_reflected_key() {
    // Anthropic: pages by `after_id`, the key as `x-api-key`, an echoed key filtered.
    let mock = serve(vec![
        Reply::json(
            "200 OK",
            json!({"data": [{"id": "claude-sonnet-4-5"}, {"id": "claude-3-5-haiku"}], "has_more": true, "last_id": "claude-3-5-haiku"}),
        ),
        Reply::json(
            "200 OK",
            json!({"data": [{"id": "claude-opus-4-1"}, {"id": "sk-ant-fixture-model"}], "has_more": false}),
        ),
    ]);
    let options = Options::default();
    let (ids, scope) = Model::discover_with(
        Api::Anthropic,
        &format!("{}/v1", mock.base),
        Some("sk-ant-fixture"),
        true,
        &options,
    )
    .await
    .unwrap();
    assert_eq!(
        ids,
        ["claude-3-5-haiku", "claude-opus-4-1", "claude-sonnet-4-5"]
    );
    assert_eq!(scope, format!("{}/v1", mock.base));
    let page = mock.requests.recv().unwrap();
    let next = mock.requests.recv().unwrap();
    assert!(
        page.line.starts_with("GET /v1/models HTTP/1.1"),
        "{}",
        page.line
    );
    assert!(
        next.line
            .starts_with("GET /v1/models?after_id=claude-3-5-haiku HTTP/1.1"),
        "{}",
        next.line
    );
    assert_eq!(page.header("x-api-key"), Some("sk-ant-fixture"));
    assert_eq!(page.header("anthropic-version"), Some(anthropic::VERSION));
    assert_eq!(page.header("accept"), Some("application/json"));
    assert_eq!(page.header("authorization"), None);
    assert_eq!(mock.hits.load(Ordering::SeqCst), 2);

    // Gemini: pages by `pageToken`, the key as `x-goog-api-key` only.
    let mock = serve(vec![
        Reply::json(
            "200 OK",
            json!({"models": [{"name": "models/gemini-2.5-pro"}, {"name": "models/gemini-2.5-flash"}], "nextPageToken": "t2"}),
        ),
        Reply::json(
            "200 OK",
            json!({"models": [{"name": "models/gemini-3-pro"}]}),
        ),
    ]);
    let (ids, scope) = Model::discover_with(
        Api::Gemini,
        &format!("{}/v1beta", mock.base),
        Some("AIza-fixture-0123456789"),
        true,
        &options,
    )
    .await
    .unwrap();
    assert_eq!(ids, ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-3-pro"]);
    assert_eq!(scope, format!("{}/v1beta", mock.base));
    let page = mock.requests.recv().unwrap();
    let next = mock.requests.recv().unwrap();
    assert!(
        page.line.starts_with("GET /v1beta/models HTTP/1.1"),
        "{}",
        page.line
    );
    assert!(
        next.line
            .starts_with("GET /v1beta/models?pageToken=t2 HTTP/1.1"),
        "{}",
        next.line
    );
    assert_eq!(
        page.header("x-goog-api-key"),
        Some("AIza-fixture-0123456789")
    );
    assert_eq!(page.header("accept"), Some("application/json"));
    assert!(!page.mentions("AIza"), "no key in any URL or body");

    // Ollama: one page, no credential at all.
    let mock = serve(vec![Reply::json(
        "200 OK",
        json!({"models": [{"name": "llama3:8b"}, {"name": "qwen3:latest"}]}),
    )]);
    let (ids, scope) = Model::discover_with(Api::Ollama, &mock.base, None, true, &options)
        .await
        .unwrap();
    assert_eq!(ids, ["llama3:8b", "qwen3:latest"]);
    assert_eq!(scope, mock.base);
    let page = mock.requests.recv().unwrap();
    assert!(
        page.line.starts_with("GET /api/tags HTTP/1.1"),
        "{}",
        page.line
    );
    for name in ["authorization", "x-api-key", "api-key", "x-goog-api-key"] {
        assert_eq!(page.header(name), None, "{name}");
    }
    assert_eq!(page.header("accept"), Some("application/json"));

    // Azure and Bedrock are manual-only: no request leaves.
    for api in [Api::Azure, Api::AzureResponses, Api::Bedrock] {
        let mock = serve(vec![]);
        let options = Options {
            region: Some("us-east-1".into()),
            ..Default::default()
        };
        let error = Model::discover_with(api, &mock.base, Some("k-fixture"), true, &options)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, wire::UNSUPPORTED_LIST, "{api:?}");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0, "{api:?}");
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

fn aws_header(name: &str, value: &str) -> Vec<u8> {
    let mut out = vec![name.len() as u8];
    out.extend_from_slice(name.as_bytes());
    out.push(7);
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    out
}

/// One `application/vnd.amazon.eventstream` frame: the prelude with its CRC,
/// the typed headers, the JSON payload and the message CRC.
fn aws_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let headers = headers.iter().flat_map(|(name, value)| aws_header(name, value)).collect::<Vec<_>>();
    let mut out = Vec::with_capacity(16 + headers.len() + payload.len());
    out.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    out.extend_from_slice(&crc32(&out).to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(payload);
    out.extend_from_slice(&crc32(&out).to_be_bytes());
    out
}

fn aws_event(event: &str, payload: &Value) -> Vec<u8> {
    let headers = vec![
        (":message-type", "event"),
        (":event-type", event),
        (":content-type", "application/json"),
    ];
    aws_frame(&headers, payload.to_string().as_bytes())
}

/// The Converse Stream of plan §9: text in deltas, then the trailing metadata
/// with the usage of a cache write.
fn converse_stream(pieces: &[&str]) -> Vec<u8> {
    let mut out = aws_event("messageStart", &json!({"message": {"role": "assistant"}}));
    out.extend(aws_event("contentBlockStart", &json!({"contentBlockIndex": 0, "start": {"type": "text", "text": ""}})));
    for piece in pieces {
        out.extend(aws_event("contentBlockDelta", &json!({"contentBlockIndex": 0, "delta": {"text": piece}})));
    }
    out.extend(aws_event("contentBlockStop", &json!({"contentBlockIndex": 0})));
    out.extend(aws_event("messageStop", &json!({"stopReason": "end_turn"})));
    out.extend(aws_event(
        "metadata",
        &json!({"usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15, "cacheReadInputTokens": 3}}),
    ));
    out
}

/// An exception frame: the routing header carries the type, the payload the message.
fn aws_exception(kind: &str, message: &str) -> Vec<u8> {
    let headers = vec![
        (":message-type", "exception"),
        (":exception-type", kind),
        (":content-type", "application/json"),
    ];
    aws_frame(&headers, json!({"message": message}).to_string().as_bytes())
}

#[tokio::test]
async fn bedrock_converse_stream_signs_with_sigv4_and_decodes_the_stream() {
    let mock = serve(vec![Reply::Body {
        status: "200 OK",
        content_type: wire::EVENT_STREAM,
        body: converse_stream(&["Hi ", "there!"]),
        fragment: true,
    }]);
    let _ambient = super::sigv4::set_ambient(|name| match name {
        "AWS_ACCESS_KEY_ID" => Some("AKIAFIXTURE".to_owned()),
        "AWS_SECRET_ACCESS_KEY" => Some("fixture-secret/never-shown".to_owned()),
        "AWS_SESSION_TOKEN" => Some("fixture-session/never-shown".to_owned()),
        "AWS_REGION" => Some("us-west-2".to_owned()),
        _ => None,
    });
    let model = Model::configure_with(
        &mock.base,
        None,
        "anthropic.claude-3-5-sonnet-20240620-v1:0",
        true,
        Api::Bedrock,
        Options {
            region: Some("us-east-1".into()),
            auth: Some(wire::AuthMode::Sigv4),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(model.api, Api::Bedrock);
    assert_eq!(model.region().as_deref(), Some("us-east-1"));
    assert_eq!(model.auth_mode(), "sigv4");
    let (result, text, _, retries) = turn(&model, &[user("hi")]).await;
    let (message, usage) = result.unwrap();
    assert!(retries.is_empty(), "a clean stream never retries");
    assert_eq!(text, "Hi there!");
    assert_eq!(message["content"], "Hi there!");
    assert_eq!(usage.prompt, 10);
    assert_eq!(usage.completion, 5);
    assert_eq!(usage.cached, 3);
    let request = mock.requests.try_recv().expect("one request");
    assert!(
        request.line.starts_with("POST /model/anthropic.claude-3-5-sonnet-20240620-v1%3A0/converse-stream HTTP/1.1"),
        "{}",
        request.line
    );
    assert_eq!(request.header("accept"), Some(wire::EVENT_STREAM));
    assert_eq!(request.header("x-api-key"), None, "no key on sigv4");
    let authorization = request.header("authorization").expect("signed");
    assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIAFIXTURE/"), "{authorization}");
    assert!(authorization.contains("/us-east-1/bedrock/aws4_request"), "{authorization}");
    assert!(authorization.contains("Signature="), "{authorization}");
    assert!(request.header("x-amz-security-token").is_some(), "the session token travels");
    assert!(request.header("x-amz-date").is_some());
}

#[tokio::test]
async fn bedrock_throttling_retries_and_validation_fails_fast() {
    // Throttling before any output: retried, then the second attempt streams.
    let throttled = [
        aws_exception("throttlingException", "slow down"),
        aws_event("messageStart", &json!({"message": {"role": "assistant"}})),
        aws_event("contentBlockStart", &json!({"contentBlockIndex": 0, "start": {"type": "text", "text": ""}})),
        aws_event("contentBlockDelta", &json!({"contentBlockIndex": 0, "delta": {"text": "ok"}})),
        aws_event("contentBlockStop", &json!({"contentBlockIndex": 0})),
        aws_event("messageStop", &json!({"stopReason": "end_turn"})),
        aws_event("metadata", &json!({"usage": {"inputTokens": 1, "outputTokens": 1, "totalTokens": 2}})),
    ]
    .concat();
    let mock = serve(vec![
        Reply::Body {
            status: "200 OK",
            content_type: wire::EVENT_STREAM,
            body: aws_exception("throttlingException", "slow down"),
            fragment: true,
        },
        Reply::Body {
            status: "200 OK",
            content_type: wire::EVENT_STREAM,
            body: throttled[aws_exception("throttlingException", "slow down").len()..].to_vec(),
            fragment: true,
        },
    ]);
    let _ambient = super::sigv4::set_ambient(|name| match name {
        "AWS_ACCESS_KEY_ID" => Some("AKIAFIXTURE".to_owned()),
        "AWS_SECRET_ACCESS_KEY" => Some("fixture-secret/never-shown".to_owned()),
        _ => None,
    });
    let model = Model::configure_with(
        &mock.base,
        None,
        "anthropic.claude-3-5-sonnet-20240620-v1:0",
        true,
        Api::Bedrock,
        Options {
            region: Some("us-east-1".into()),
            auth: Some(wire::AuthMode::Sigv4),
            ..Default::default()
        },
    )
    .unwrap();
    let (result, text, _, retries) = turn(&model, &[user("hi")]).await;
    assert!(result.is_ok(), "{}", result.unwrap_err());
    assert_eq!(text, "ok");
    assert_eq!(retries.len(), 1, "one retry after throttling");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 2);

    // Validation before any output: refused on the first attempt, no retry.
    let mock = serve(vec![Reply::Body {
        status: "200 OK",
        content_type: wire::EVENT_STREAM,
        body: aws_exception("validationException", "bad request"),
        fragment: true,
    }]);
    let model = Model::configure_with(&mock.base, None, "anthropic.claude-3-5-sonnet-20240620-v1:0", true, Api::Bedrock, Options {
        region: Some("us-east-1".into()),
        auth: Some(wire::AuthMode::Sigv4),
        ..Default::default()
    })
    .unwrap();
    let (result, _, _, retries) = turn(&model, &[user("hi")]).await;
    let error = result.unwrap_err().to_string();
    assert!(error.contains("validationException"), "{error}");
    assert!(retries.is_empty(), "validation never retries");
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
}

#[test]
fn api_detect_follows_the_precedence_of_plan_section_2() {
    let url = |text: &str| Url::parse(text).unwrap();
    // Explicit OpenAI-compatibility paths come first, even on native hosts.
    assert_eq!(
        Api::detect(
            &url("https://generativelanguage.googleapis.com/v1beta/openai"),
            "gpt-5"
        ),
        Api::Responses
    );
    assert_eq!(
        Api::detect(
            &url("https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"),
            "claude"
        ),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("http://localhost:11434/v1"), "gpt-5"),
        Api::Responses
    );
    assert_eq!(
        Api::detect(&url("http://127.0.0.1:11434/v1"), "llama3"),
        Api::Chat
    );
    // Well-known hosts by their parsed DNS labels.
    assert_eq!(
        Api::detect(&url("https://api.anthropic.com"), "gpt-5"),
        Api::Anthropic
    );
    assert_eq!(
        Api::detect(&url("https://api.anthropic.com/v1/messages"), "gpt-5"),
        Api::Anthropic
    );
    assert_eq!(
        Api::detect(
            &url("https://generativelanguage.googleapis.com/v1beta"),
            "gpt-5"
        ),
        Api::Gemini
    );
    assert_eq!(
        Api::detect(&url("https://res.openai.azure.com"), "gpt-4o"),
        Api::Azure
    );
    assert_eq!(
        Api::detect(&url("https://res.services.ai.azure.com"), "gpt-4o"),
        Api::Azure
    );
    assert_eq!(
        Api::detect(&url("https://res.cognitiveservices.azure.com"), "gpt-4o"),
        Api::Azure
    );
    assert_eq!(
        Api::detect(
            &url(
                "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-10-21"
            ),
            "gpt-4o"
        ),
        Api::Azure
    );
    assert_eq!(
        Api::detect(
            &url("https://res.openai.azure.com/openai/responses"),
            "gpt-4o"
        ),
        Api::AzureResponses
    );
    assert_eq!(
        Api::detect(&url("https://res.openai.azure.com"), "gpt-5"),
        Api::AzureResponses
    );
    assert_eq!(
        Api::detect(&url("https://res.openai.azure.com/openai/v1"), "gpt-4o"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("https://res.openai.azure.com/openai/v1"), "gpt-5"),
        Api::Responses
    );
    assert_eq!(
        Api::detect(
            &url("https://bedrock-runtime.us-east-1.amazonaws.com"),
            "gpt-5"
        ),
        Api::Bedrock
    );
    assert_eq!(
        Api::detect(
            &url("https://bedrock-runtime.cn-north-1.amazonaws.com.cn"),
            "gpt-5"
        ),
        Api::Bedrock
    );
    // Look-alike hosts and suffixes are not those hosts.
    assert_eq!(
        Api::detect(&url("https://api.anthropic.com.evil.example/v1"), "gpt-4o"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("https://notapi.anthropic.com/v1"), "gpt-4o"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("https://myai.azure.com"), "gpt-4o"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("https://res.ai.azure.com"), "gpt-4o"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("https://res.openai.azure.com.evil.example"), "gpt-4o"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("https://bedrock-runtime.amazonaws.com"), "gpt-4o"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(
            &url("https://bedrock-runtime.us-east-1.amazonaws.com.evil.example"),
            "gpt-4o"
        ),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("https://amazonaws.com"), "gpt-4o"),
        Api::Chat
    );
    // A loopback Ollama: the port and the native paths, not `/v1` or anything else.
    for path in ["", "/", "/api", "/api/chat", "/api/tags"] {
        assert_eq!(
            Api::detect(&url(&format!("http://127.0.0.1:11434{path}")), "gpt-5"),
            Api::Ollama,
            "{path}"
        );
    }
    assert_eq!(
        Api::detect(&url("http://127.0.0.1:11434/other"), "llama3"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("http://127.0.0.1:11435"), "llama3"),
        Api::Chat
    );
    assert_eq!(
        Api::detect(&url("http://example.com:11434"), "llama3"),
        Api::Chat
    );
    // Then the OpenAI Responses families, else Chat; a model never selects a native protocol.
    assert_eq!(
        Api::detect(&url("https://api.openai.com/v1"), "gpt-5-mini"),
        Api::Responses
    );
    assert_eq!(
        Api::detect(&url("https://api.openai.com/v1"), "o3"),
        Api::Responses
    );
    assert_eq!(
        Api::detect(&url("https://api.openai.com/v1"), "o4-mini"),
        Api::Responses
    );
    assert_eq!(
        Api::detect(&url("https://api.openai.com/v1"), "codex-mini-latest"),
        Api::Responses
    );
    assert_eq!(
        Api::detect(&url("https://api.openai.com/v1"), "GPT-6"),
        Api::Responses
    );
    for name in [
        "claude-sonnet-4-5",
        "gemini-2.5-pro",
        "bedrock-claude",
        "llama3",
        "gpt-4o",
        "o1-preview",
    ] {
        assert_eq!(
            Api::detect(&url("https://example.com/v1"), name),
            Api::Chat,
            "{name}"
        );
    }
    assert_eq!(Api::detect(&url("https://example.com"), ""), Api::Chat);
}

#[tokio::test]
async fn responses_replay_only_identical_numbered_deltas() {
    let item = json!({"type":"function_call","name":"read_file","call_id":"c1","arguments":""});
    let mut completed = item.clone();
    completed["arguments"] = json!(r#"{"path":"中文"}"#);
    for (seq, part, expected) in [(2,"中",true),(2,"文",false),(1,"中",false)] {
        let stream: String = [
            json!({"type":"response.output_item.added","sequence_number":0,"item":item}),
            json!({"type":"response.function_call_arguments.delta","delta":"{\"path\":\""}),
            json!({"type":"response.function_call_arguments.delta","sequence_number":2,"delta":"中"}),
            json!({"type":"response.function_call_arguments.delta","sequence_number":seq,"delta":part}),
            json!({"type":"response.function_call_arguments.delta","sequence_number":3,"delta":"文\"}"}),
            json!({"type":"response.completed","sequence_number":4,"response":{"status":"completed","output":[completed]}}),
        ].into_iter().map(|v| format!("data: {v}\n\n")).collect();
        let mock = serve(vec![Reply::sse(stream)]);
        let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
        let (result, _, _, retries) = turn(&model, &system_and_user()).await;
        if expected {
            let (message, _) = result.unwrap();
            let calls = message["tool_calls"].as_array().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["id"], "c1");
            assert_eq!(calls[0]["function"]["arguments"], completed["arguments"]);
        } else {
            assert!(result.unwrap_err().to_string().contains("sequence"));
        }
        assert!(retries.is_empty());
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn parallel_model_requests_use_provider_start_pace() {
    let mock = serve((0..3).map(|_| Reply::sse(chat_stream("ok"))).collect());
    let mut model = Model::configure(&mock.base, None, "test", true, Api::Chat).unwrap();
    model.provider = Some(crate::scheduler::Gate::new(crate::scheduler::Policy::default()));
    let messages = system_and_user();
    let started = std::time::Instant::now();
    let (a,b,c) = tokio::join!(turn(&model,&messages),turn(&model,&messages),turn(&model,&messages));
    for result in [a,b,c] { assert_eq!(result.0.unwrap().0["content"], "ok"); }
    assert!(started.elapsed() >= Duration::from_millis(190));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn responses_tool_item_identity_cannot_change_between_snapshots() {
    for changed in [None, Some(1), Some(2), Some(3)] {
        let id = |stage| if changed == Some(stage) { "other" } else { "item" };
        let call = |stage, args: &str| json!({"type":"function_call", "id":id(stage),
            "call_id":"call", "name":"read_file", "arguments":args});
        let args = r#"{"path":"中文"}"#;
        let stream: String = [
            json!({"type":"response.output_item.added","output_index":0,"item":call(0, "")}),
            json!({"type":"response.function_call_arguments.delta","item_id":id(1),"output_index":0,"delta":args}),
            json!({"type":"response.output_item.done","output_index":0,"item":call(2, args)}),
            json!({"type":"response.completed","response":{"status":"completed","output":[call(3, args)]}}),
        ].into_iter().map(|v| format!("data: {v}\n\n")).collect();
        let mock = serve(vec![Reply::sse(stream)]);
        let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
        let (result, _, _, retries) = turn(&model, &system_and_user()).await;
        if changed.is_some() {
            assert!(result.unwrap_err().to_string().contains("conflicting response tool item id"));
        } else {
            let message = result.unwrap().0;
            assert_eq!(message["tool_calls"][0]["id"], "call");
            assert_eq!(message["tool_calls"][0]["function"]["arguments"], args);
        }
        assert!(retries.is_empty());
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn chat_retry_boundary_distinguishes_argument_fragments_from_complete_calls() {
    for (tail, retry) in [("", true), ("}", false)] {
        let stream: String = [
            json!({"role":"assistant","content":""}),
            json!({"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"read_tasks","arguments":"{"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"arguments":tail}}]}),
        ].into_iter().map(|delta| {
            let event = json!({"choices":[{"index":0,"delta":delta}]});
            format!("data: {event}\n\n")
        }).collect();
        let mut replies = vec![Reply::sse(stream)];
        if retry { replies.push(Reply::sse(chat_stream("recovered"))); }
        let mock = serve(replies);
        let model = Model::configure(&mock.base, None, "test", true, Api::Chat).unwrap();
        let (result, text, _, retries) = turn(&model, &system_and_user()).await;
        if retry {
            assert_eq!(result.unwrap().0["content"], "recovered");
            assert_eq!(text, "recovered");
        } else {
            assert!(result.is_err());
            assert!(text.is_empty());
        }
        assert_eq!(retries.len(), usize::from(retry));
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1 + usize::from(retry));
    }
}

/// FS-P2-G3-C01: the final snapshot is read by `output_index`, not by array position.
/// A snapshot that omits the reasoning item (or lists items out of order) must still
/// confirm the streamed text and bind the streamed call to the same slot: no panic,
/// no mis-indexed "unconfirmed" rejection, no duplicated tool call.
#[tokio::test]
async fn fs_p2_g3_c01_completed_indexes_by_output_index() {
    fn at(output_index: u64, mut item: Value) -> Value {
        item["output_index"] = json!(output_index);
        item
    }
    let message = |text: &str| json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]});
    let call = |args: &str| json!({"type":"function_call","name":"read","arguments":args,"call_id":"c1","id":"fc_1"});
    let args = "{\"path\":\"x\"}";
    // Sparse: the reasoning item (output_index 0) is absent, so text sits at index 1
    // and the call at 2 while their array positions are 0 and 1.
    let sparse = json!({"status":"completed","output":[at(1, message("Hi")), at(2, call(args))]});
    // Reordered: the call is listed before the text it followed on the wire.
    let reordered = json!({"status":"completed","output":[at(2, call(args)), at(1, message("Hi"))]});
    for response in [sparse, reordered] {
        let stream: String = [
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message","role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"Hi"}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","name":"read","call_id":"c1","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"path\":\"x\"}"}),
            json!({"type":"response.completed","response":response}),
        ].into_iter().map(|event| format!("data: {event}\n\n")).collect();
        for reply in [Reply::sse(stream.clone()), Reply::json("200 OK", response.clone())] {
            let mock = serve(vec![reply]);
            let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
            let (result, shown, _, retries) = turn(&model, &system_and_user()).await;
            let (reply, _) = result.unwrap_or_else(|error| panic!("{error}: {response}"));
            assert_eq!(reply["content"], "Hi", "{response}");
            assert_eq!(reply["tool_calls"].as_array().map(Vec::len), Some(1), "{response}");
            assert_eq!(reply["tool_calls"][0]["function"]["arguments"], "{\"path\":\"x\"}", "{response}");
            assert_eq!(shown, "Hi");
            assert!(retries.is_empty());
            assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        }
    }
    // A snapshot whose item at the streamed output_index is not the streamed text
    // is still refused: indexing by output_index must not weaken the confirmation.
    let swapped = json!({"status":"completed","output":[
        at(1, json!({"type":"function_call","name":"read","arguments":"{}","call_id":"c1"})),
        at(2, message("Hi"))
    ]});
    let stream = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"Hi"}),
        json!({"type":"response.completed","response":swapped}),
    );
    let mock = serve(vec![Reply::sse(stream)]);
    let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
    assert!(turn(&model, &system_and_user()).await.0.is_err());
}

/// FS-P2-G3-C03.1: a finish at the output limit (`length`, `max_tokens`, `incomplete`)
/// keeps the text the user already saw and reports the cut on the message instead of
/// failing the turn; a cut with nothing streamed is still an error, and so is any
/// other non-stop finish reason.
#[tokio::test]
async fn fs_p2_g3_c03_1_length_preserves_streamed_text() {
    // OpenAI Chat, streamed and whole-JSON, every alias of the output-limit reason.
    let chunk = |delta: Value, finish: &str| {
        format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]}))
    };
    let usage = json!({"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}});
    for reason in ["length", "max_tokens", "incomplete"] {
        let stream = format!("{}data: {usage}\n\ndata: [DONE]\n\n", chunk(json!({"content":"partial answer"}), reason));
        let whole = json!({"choices":[{"index":0,"message":{"role":"assistant","content":"partial answer"},"finish_reason":reason}], "usage":usage["usage"]});
        for reply in [Reply::sse(stream.clone()), Reply::json("200 OK", whole.clone())] {
            let mock = serve(vec![reply]);
            let model = Model::configure(&mock.base, None, "test", true, Api::Chat).unwrap();
            let (result, shown, _, retries) = turn(&model, &system_and_user()).await;
            let (message, usage) = result.unwrap_or_else(|error| panic!("{error}: {reason}"));
            assert_eq!(message["content"], "partial answer", "{reason}");
            assert_eq!(message["lyon_truncated"], true, "{reason}");
            assert_eq!(shown, "partial answer", "{reason}");
            assert_eq!(usage.completion, 2, "{reason}");
            assert!(retries.is_empty());
            assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        }
    }
    // Anthropic's max_tokens, Gemini's MAX_TOKENS and Ollama's length behave the same.
    let sse = |name: &str, value: Value| format!("event: {name}\ndata: {value}\n\n");
    let anthropic = anthropic_stream(&["partial"], false)
        + &sse("message_delta", json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":5}}))
        + &sse("message_stop", json!({"type":"message_stop"}));
    let gemini: String = [
        json!({"candidates":[{"content":{"parts":[{"text":"partial"}]},"index":0}]}),
        json!({"candidates":[{"content":{"parts":[]},"finishReason":"MAX_TOKENS","index":0}]}),
    ].iter().map(|chunk| format!("data: {chunk}\n\n")).collect();
    let ollama = Reply::ndjson([
        json!({"message":{"role":"assistant","content":"partial"},"done":false}),
        json!({"done":true,"done_reason":"length","prompt_eval_count":1,"eval_count":1}),
    ].iter().map(|line| format!("{line}\n")).collect());
    let key = Some("sk-ant-fixture".to_owned());
    for (api, reply, prefix, key, name) in [
        (Api::Anthropic, Reply::sse(anthropic), "/v1", key, "claude-sonnet-4-5"),
        (Api::Gemini, Reply::sse(gemini), "/v1beta", Some("AIza-fixture-0123456789".to_owned()), "gemini-2.5-pro"),
        (Api::Ollama, ollama, "", None, "llama3"),
    ] {
        let mock = serve(vec![reply]);
        let model = Model::configure_with(&format!("{}{prefix}", mock.base), key, name, true, api, Options::default()).unwrap();
        let (result, shown, _, retries) = turn(&model, &system_and_user()).await;
        let (message, _) = result.unwrap_or_else(|error| panic!("{error}: {api:?}"));
        assert_eq!(message["content"], "partial", "{api:?}");
        assert_eq!(message["lyon_truncated"], true, "{api:?}");
        assert_eq!(shown, "partial", "{api:?}");
        assert!(retries.is_empty());
    }
    // Responses: `response.incomplete` for max_output_tokens keeps the streamed text;
    // a refusal or content filter is still rejected.
    let incomplete = json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
        "output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]}]});
    let stream = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta","delta":"partial"}),
        json!({"type":"response.incomplete","response":incomplete}),
    );
    for reply in [Reply::sse(stream), Reply::json("200 OK", incomplete.clone())] {
        let mock = serve(vec![reply]);
        let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
        let (result, shown, _, retries) = turn(&model, &system_and_user()).await;
        let (message, _) = result.unwrap_or_else(|error| panic!("{error}: {incomplete}"));
        assert_eq!(message["content"], "partial");
        assert_eq!(message["lyon_truncated"], true);
        assert_eq!(shown, "partial");
        assert!(retries.is_empty());
    }
    let refused = json!({"status":"incomplete","incomplete_details":{"reason":"content_filter"},
        "output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]}]});
    let stream = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta","delta":"partial"}),
        json!({"type":"response.incomplete","response":refused}),
    );
    let mock = serve(vec![Reply::sse(stream)]);
    let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
    assert!(turn(&model, &system_and_user()).await.0.is_err());
    // A cut that produced nothing is not an answer.
    let empty = format!("{}data: [DONE]\n\n", chunk(json!({"content":""}), "length"));
    let mock = serve(vec![Reply::sse(empty)]);
    let model = Model::configure(&mock.base, None, "test", true, Api::Chat).unwrap();
    assert!(turn(&model, &system_and_user()).await.0.is_err());
    // Any other finish reason is still refused even with text.
    let other = format!("{}data: [DONE]\n\n", chunk(json!({"content":"partial"}), "content_filter"));
    let mock = serve(vec![Reply::sse(other)]);
    let model = Model::configure(&mock.base, None, "test", true, Api::Chat).unwrap();
    assert!(turn(&model, &system_and_user()).await.0.is_err());
}

/// FS-P2-G3 (responses.rs `completed`): a `max_output_tokens` cut keeps the text
/// the user already saw even when the final snapshot cannot confirm it: the message
/// item is still marked `incomplete`, its part is an unfinished `output_text`, the
/// snapshot text is shorter than what streamed, or the snapshot has no message at all.
#[tokio::test]
async fn fs_p2_g3_cut_responses_keep_streamed_text_without_a_confirming_snapshot() {
    let deltas = "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial answer\"}\n\n";
    let snapshots = [
        // The item is still incomplete and its part never finished.
        json!([{"type":"message","id":"msg_1","status":"incomplete","role":"assistant",
            "content":[{"type":"output_text","text":"partial ans","annotations":[]}]}]),
        // Snapshot text shorter than what streamed.
        json!([{"type":"message","status":"completed","role":"assistant",
            "content":[{"type":"output_text","text":"partial"}]}]),
        // No message item at all, only the call that was being cut.
        json!([{"type":"function_call","status":"incomplete","name":"read","call_id":"c1","arguments":"{\"path\":"}]),
        // Nothing in the output.
        json!([]),
    ];
    for output in snapshots {
        let incomplete = json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
            "error":null,"usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8},"output":output});
        let stream = format!("{deltas}data: {}\n\n", json!({"type":"response.incomplete","response":incomplete}));
        // Streamed: what the user saw is kept whole; a shorter, unfinished or absent
        // snapshot text takes nothing away, and the cut call is dropped.
        let mock = serve(vec![Reply::sse(stream)]);
        let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
        let (result, shown, _, retries) = turn(&model, &system_and_user()).await;
        let (message, usage) = result.unwrap_or_else(|error| panic!("{error}: {incomplete}"));
        assert_eq!(message["content"], "partial answer", "{incomplete}");
        assert_eq!(message["lyon_truncated"], true, "{incomplete}");
        assert!(message.get("tool_calls").is_none(), "a cut call is never kept: {message}");
        assert_eq!(shown, "partial answer");
        assert_eq!(usage.completion, 5);
        assert!(retries.is_empty());

        // Whole-JSON: nothing streamed, so the text is whatever the snapshot holds
        // (an item still `incomplete` counts), and a snapshot with no text is no answer.
        let snapshot_text: String = output
            .as_array().into_iter().flatten()
            .filter_map(|item| item["content"].as_array())
            .flatten().filter_map(|part| part["text"].as_str()).collect();
        let mock = serve(vec![Reply::json("200 OK", incomplete.clone())]);
        let model = Model::configure(&mock.base, None, "test", true, Api::Responses).unwrap();
        let (result, _, _, _) = turn(&model, &system_and_user()).await;
        if snapshot_text.trim().is_empty() {
            assert!(result.is_err(), "a cut with nothing to show: {incomplete}");
            continue;
        }
        let (message, _) = result.unwrap_or_else(|error| panic!("{error}: {incomplete}"));
        assert_eq!(message["content"], snapshot_text, "{incomplete}");
        assert_eq!(message["lyon_truncated"], true, "{incomplete}");
        assert!(message.get("tool_calls").is_none(), "{incomplete}");
    }
}

/// FS-P2-G3 (model.rs): a reply cut by the output limit never carries tool calls.
/// The streamed text is kept, `lyon_truncated` says why, and the engine gets no
/// call to execute whether the cut arguments happen to parse or not.
#[tokio::test]
async fn fs_p2_g3_cut_reply_drops_truncated_tool_calls_and_keeps_text() {
    let call = |arguments: &str| json!({"index":0,"id":"call_1","type":"function",
        "function":{"name":"write_file","arguments":arguments}});
    let streamed = |arguments: &str, reason: &str| {
        format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"I will write "},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[call(arguments)]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]}),
        )
    };
    let whole = |arguments: &str| {
        json!({"choices":[{"index":0,"finish_reason":"length","message":{"role":"assistant",
            "content":"I will write ","tool_calls":[call(arguments)]}}],"usage":{"prompt_tokens":3,"completion_tokens":5,"total_tokens":8}})
    };
    // A call whose arguments were cut mid-string (does not parse) and one that was
    // cut right at a brace boundary (parses, but is still not what the model meant).
    for arguments in [r#"{"path":"notes.md","content":"never finish"#, r#"{"path":"notes.md"}"#] {
        for reason in ["length", "max_tokens", "incomplete"] {
            for reply in [Reply::sse(streamed(arguments, reason)), Reply::json("200 OK", whole(arguments))] {
                let mock = serve(vec![reply]);
                let model = Model::configure(&mock.base, None, "test", true, Api::Chat).unwrap();
                let (result, shown, _, _) = turn(&model, &system_and_user()).await;
                let (message, _) = result.unwrap_or_else(|error| panic!("{error}: {arguments} / {reason}"));
                assert_eq!(message["content"], "I will write ", "{arguments} / {reason}");
                assert!(message.get("tool_calls").is_none_or(|c| c.as_array().is_some_and(Vec::is_empty)),
                    "{arguments} / {reason}: {message}");
                assert_eq!(message["lyon_truncated"], true);
                assert_eq!(shown, "I will write ");
            }
        }
    }
    // Anthropic: `max_tokens` with a `tool_use` block still being streamed.
    let anthropic = format!(
        "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
        json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":3,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"I will "}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"write "}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"write_file","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"not"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}),
    );
    let mock = serve(vec![Reply::sse(anthropic)]);
    let model = Model::configure_with(
        &format!("{}/v1", mock.base),
        Some("sk-ant-fixture".into()),
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    let (result, shown, _, _) = turn(&model, &system_and_user()).await;
    let (message, _) = result.unwrap_or_else(|error| panic!("a max_tokens cut with text is an answer: {error}"));
    assert_eq!(message["content"], "I will write ");
    assert!(message.get("tool_calls").is_none_or(|c| c.as_array().is_some_and(Vec::is_empty)), "{message}");
    assert_eq!(message["lyon_truncated"], true);
    assert_eq!(shown, "I will write ");
}

/// FS-P2-G3-C03.2: every OpenAI-compatible streaming request asks for usage in the
/// final chunk (`stream_options.include_usage`), Azure included, so the token totals
/// of a streamed turn are reported rather than lost; the body stays a valid stream.
#[tokio::test]
async fn fs_p2_g3_c03_2_chat_stream_requests_include_usage() {
    let final_chunk = json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}});
    let stream = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}),
        final_chunk,
    );
    // Azure is key-only; the loopback mock is allowed because it is loopback.
    for (api, key) in [(Api::Chat, None), (Api::Azure, Some("azure-test-key".to_owned()))] {
        let mock = serve(vec![Reply::sse(stream.clone())]);
        let model = Model::configure(&mock.base, key, "test", true, api).unwrap();
        let (result, _, _, _) = turn(&model, &system_and_user()).await;
        let (_, usage) = result.unwrap();
        let request = mock.requests.try_recv().expect("one request");
        assert!(request.line.contains("/chat/completions"), "{api:?}: {}", request.line);
        assert_eq!(request.body["stream"], true, "{api:?}");
        assert_eq!(request.body["stream_options"], json!({"include_usage": true}), "{api:?}");
        assert_eq!((usage.prompt, usage.completion), (7, 3), "{api:?}");
    }
}

#[test]
fn unique_rejected_id_rb5() {
    let example = |id: &str| {
        let mut message = serde_json::json!({"role":"assistant","tool_calls":[
            {"id":id,"type":"function","function":{"name":"shell","arguments":"{broken"}}
        ]});
        crate::model::validate_chat_reply(&mut message, None).unwrap();
        message
    };
    let ids: Vec<String> = (0..3)
        .map(|_| example("")["tool_calls"][0]["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(ids.iter().all(|id| id.starts_with("lyon_rejected_")), "{ids:?}");
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2], "{ids:?}");
    assert_eq!(example("call_provider_1")["tool_calls"][0]["id"], "call_provider_1");
}

#[test]
fn redacted_strict_json_diag() {
    let mut message = serde_json::json!({"role":"assistant","tool_calls":[{
        "id":"c1","type":"function","function":{"name":"shell","arguments":
            "{\"command\": \"curl -H 'Authorization: Bearer sk-live-123456' --password hunter2"}
    }]});
    crate::model::validate_chat_reply(&mut message, None).unwrap();
    let call = &message["tool_calls"][0];
    assert_eq!(call["function"]["name"], "shell");
    let raw = call["function"]["arguments"].as_str().unwrap();
    assert!(!raw.contains("sk-live"), "{raw}");
    assert!(!raw.contains("hunter2"), "{raw}");
    let diag: serde_json::Value = serde_json::from_str(raw).unwrap();
    assert_eq!(diag["lyon_rejected"], "invalid tool arguments");
    assert!(diag["error"].as_str().unwrap().contains("line 1 column"), "{diag}");
    assert!(diag["snippet"].as_str().unwrap().contains("[REDACTED]"), "{diag}");
    let mut empty = serde_json::json!({"role":"assistant","tool_calls":[{
        "id":"c2","type":"function","function":{"name":"shell","arguments":""}
    }]});
    crate::model::validate_chat_reply(&mut empty, None).unwrap();
    let diag: serde_json::Value =
        serde_json::from_str(empty["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(diag["lyon_rejected"], "invalid tool arguments");
}
