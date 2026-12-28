//! Black-box runs of the protocol selectors through the real executable against an
//! offline fixture (plan §9): what each native protocol puts on the wire, the `--api`
//! and `LYON_API` selectors end to end, and the refusals with their fixed texts.

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Output},
    thread,
};

/// One captured request: the path with its query, the headers lowercased, the body.
struct Seen {
    line: String,
    headers: Vec<String>,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        let prefix = format!("{name}: ");
        self.headers
            .iter()
            .find_map(|header| header.strip_prefix(&prefix))
    }
}

type Answer = dyn Fn(&Seen) -> (&'static str, String) + Send;

/// Serves `count` requests, answering each with what `answer` decides for it; every
/// request is captured for the assertions.
fn serve(
    count: usize,
    answer: impl Fn(&Seen) -> (&'static str, String) + Send + 'static,
) -> (String, thread::JoinHandle<Vec<Seen>>) {
    let answer: Box<Answer> = Box::new(answer);
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let mock = thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..count {
            let (mut socket, _) = server.accept().unwrap();
            let mut input = BufReader::new(&socket);
            let mut first = String::new();
            input.read_line(&mut first).unwrap();
            let mut headers = Vec::new();
            let mut length = 0;
            loop {
                let mut text = String::new();
                input.read_line(&mut text).unwrap();
                let text = text.trim_end().to_ascii_lowercase();
                if text.is_empty() {
                    break;
                }
                if let Some(n) = text.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                headers.push(text);
            }
            let mut bytes = vec![0; length];
            input.read_exact(&mut bytes).unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let line = first.split_whitespace().nth(1).unwrap_or("").to_owned();
            seen.push(Seen {
                line,
                headers,
                body,
            });
            let (mime, stream) = answer(seen.last().unwrap());
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nConnection: close\r\n\r\n{stream}"
            )
            .unwrap();
        }
        seen
    });
    (base, mock)
}

/// A complete reply saying "Hi there", in the native stream shape the path implies.
fn reply(line: &str) -> (&'static str, String) {
    let event = |name: &str, data: &str| format!("event: {name}\ndata: {data}\n\n");
    if line.ends_with("/messages") {
        let stream = [
            event("message_start", r#"{"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":1}}}"#),
            event("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
            event("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi there"}}"#),
            event("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            event("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#),
            event("message_stop", r#"{"type":"message_stop"}"#),
        ]
        .concat();
        return ("text/event-stream", stream);
    }
    if line == "/api/chat" {
        let stream = [
            json!({"model": "llama3", "message": {"role": "assistant", "content": "Hi there"}, "done": false}),
            json!({"model": "llama3", "message": {"role": "assistant", "content": ""}, "done": true,
                   "done_reason": "stop", "prompt_eval_count": 1, "eval_count": 2}),
        ]
        .iter()
        .map(|record| format!("{record}\r\n"))
        .collect();
        return ("application/x-ndjson", stream);
    }
    if line.contains(":streamGenerateContent") {
        let stream = [
            r#"{"candidates":[{"content":{"parts":[{"text":"Hi there"}]},"index":0}]}"#,
            r#"{"candidates":[{"content":{"parts":[]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":2,"totalTokenCount":3}}"#,
        ]
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect();
        return ("text/event-stream", stream);
    }
    let stream = [
        json!({"choices":[{"index":0,"delta":{"content":"Hi there"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .chain(["data: [DONE]\n\n".to_owned()])
    .collect();
    ("text/event-stream", stream)
}

/// A native tool exchange's first half: a call to `read_file` for `note`, in the
/// stream shape the path implies, ending the turn the way the protocol says "tool use".
fn tool_call(line: &str) -> (&'static str, String) {
    let event = |name: &str, data: &str| format!("event: {name}\ndata: {data}\n\n");
    if line.ends_with("/messages") {
        let stream = [
            event("message_start", r#"{"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":1}}}"#),
            event("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_fixture","name":"read_file","input":{}}}"#),
            event("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"note\"}"}}"#),
            event("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            event("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#),
            event("message_stop", r#"{"type":"message_stop"}"#),
        ]
        .concat();
        return ("text/event-stream", stream);
    }
    if line.contains(":streamGenerateContent") {
        let stream = [
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read_file","args":{"path":"note"}}}]},"index":0}]}"#,
            r#"{"candidates":[{"content":{"parts":[]},"finishReason":"STOP","index":0}]}"#,
        ]
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect();
        return ("text/event-stream", stream);
    }
    let stream = [
        json!({"model": "llama3", "message": {"role": "assistant", "tool_calls": [{"function": {"name": "read_file", "arguments": {"path": "note"}}}]}, "done": false}),
        json!({"model": "llama3", "done": true, "done_reason": "tool_calls", "prompt_eval_count": 1, "eval_count": 2}),
    ]
    .iter()
    .map(|record| format!("{record}\r\n"))
    .collect();
    ("application/x-ndjson", stream)
}

/// Whether a request already carries the result of the tool exchange, in its own shape.
fn carries_result(request: &Seen) -> bool {
    let text = request.body.to_string();
    match request.line.as_str() {
        l if l.ends_with("/messages") => text.contains("\"tool_result\""),
        l if l.contains(":streamGenerateContent") => text.contains("functionResponse"),
        _ => text.contains("\"role\":\"tool\""),
    }
}

/// One run of the executable in an isolated home with the given extra environment.
fn run(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("LYON_RUST_NO_UPDATE_CHECK", "1")
        .envs(env.iter().copied())
        .args(args)
        .output()
        .unwrap()
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn refused(output: &Output, text: &str) {
    assert!(!output.status.success(), "{}", said(output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(text), "{text:?} not in {stderr:?}");
}

#[test]
fn ollama_effort_flag_and_unset_reach_the_wire_distinctly() {
    let dir = std::env::temp_dir().join(format!("lyon-native-effort-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let (base, mock) = serve(3, |request| reply(&request.line));
    for flag in [None, Some("none"), Some("high")] {
        let mut args = vec!["--api", "ollama", "-p", "hi"];
        if let Some(level) = flag { args.extend(["--effort", level]); }
        let output = run(&dir, &[("LYON_RUST_BASE_URL", &base), ("LYON_RUST_MODEL", "qwen3:8b")], &args);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    for (request, expected) in mock.join().unwrap().iter().zip([None, Some(json!(false)), Some(json!(true))]) {
        assert_eq!(request.line, "/api/chat");
        assert_eq!(request.body.get("think"), expected.as_ref());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn native_selectors_put_each_protocol_on_the_wire() {
    let dir = std::env::temp_dir().join(format!("lyon-native-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let (base, mock) = serve(5, |request| reply(&request.line));
    let (v1, v1beta) = (format!("{base}/v1"), format!("{base}/v1beta"));
    let run_with = |env: &[(&str, &str)], args: &[&str]| run(&dir, env, args);
    let anthropic = |extra: &[(&str, &str)], args: &[&str]| {
        let mut env = vec![
            ("LYON_RUST_BASE_URL", v1.as_str()),
            ("LYON_RUST_MODEL", "claude-sonnet-4-5"),
            ("LYON_RUST_API_KEY", "sk-ant-fake"),
        ];
        env.extend(extra.iter().copied());
        run_with(&env, args)
    };

    // `--api anthropic` and `LYON_API=anthropic` alike: Messages with `x-api-key` only.
    let output = anthropic(&[], &["--api", "anthropic", "-p", "hi"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(said(&output), "Hi there");
    let output = anthropic(&[("LYON_API", "anthropic")], &["-p", "hi"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(said(&output), "Hi there");
    // `--api` over `LYON_API`: Gemini with its own key header.
    let output = run_with(
        &[
            ("LYON_RUST_BASE_URL", v1beta.as_str()),
            ("LYON_RUST_MODEL", "gemini-2.5-pro"),
            ("LYON_RUST_API_KEY", "AIza-fake-0123456789"),
            ("LYON_API", "anthropic"),
        ],
        &["--api", "gemini", "-p", "hi"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(said(&output), "Hi there");
    // `--api auto` on a generic address with a Chat model: Chat Completions.
    let output = run_with(
        &[
            ("LYON_RUST_BASE_URL", v1.as_str()),
            ("LYON_RUST_MODEL", "gpt-4o"),
            ("LYON_RUST_API_KEY", "fake"),
            ("LYON_API", "gemini"),
        ],
        &["--api", "auto", "-p", "hi"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(said(&output), "Hi there");
    // `--api ollama` at a root address, keyless: the native NDJSON chat.
    let output = run_with(
        &[
            ("LYON_RUST_BASE_URL", base.as_str()),
            ("LYON_RUST_MODEL", "llama3"),
            ("LYON_API", "chat"),
        ],
        &["--api", "ollama", "-p", "hi"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(said(&output), "Hi there");

    let seen = mock.join().unwrap();
    for request in &seen[..2] {
        assert_eq!(request.line, "/v1/messages");
        assert_eq!(request.header("x-api-key"), Some("sk-ant-fake"));
        assert_eq!(
            request.header("authorization"),
            None,
            "never both credentials"
        );
        assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(request.body["model"], "claude-sonnet-4-5");
        assert_eq!(request.body["stream"], true);
        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["content"][0]["text"], "hi");
        for foreign in ["input", "contents", "systemInstruction", "generationConfig"] {
            assert!(request.body.get(foreign).is_none(), "{foreign}");
        }
        assert!(
            !request
                .headers
                .iter()
                .any(|h| h.contains("sk-ant-fake") && !h.starts_with("x-api-key:"))
        );
    }
    let gemini = &seen[2];
    assert_eq!(
        gemini.line,
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        gemini.header("x-goog-api-key"),
        Some("aiza-fake-0123456789")
    );
    assert_eq!(gemini.header("authorization"), None);
    assert!(gemini.body.get("model").is_none() && gemini.body.get("stream").is_none());
    let contents = gemini.body["contents"].as_array().unwrap();
    assert_eq!(contents.last().unwrap()["parts"][0]["text"], "hi");
    assert!(!gemini.line.contains("key="), "no key in the URL");
    let chat = &seen[3];
    assert_eq!(chat.line, "/v1/chat/completions");
    assert_eq!(chat.header("authorization"), Some("bearer fake"));
    assert_eq!(chat.header("x-goog-api-key"), None);
    assert_eq!(chat.body["model"], "gpt-4o");
    let ollama = &seen[4];
    assert_eq!(ollama.line, "/api/chat");
    assert_eq!(ollama.header("authorization"), None);
    assert_eq!(ollama.header("x-api-key"), None);
    assert_eq!(ollama.header("content-type"), Some("application/json"));
    assert_eq!(ollama.body["model"], "llama3");
    assert_eq!(ollama.body["stream"], true);
    let messages = ollama.body["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "hi");
    for foreign in ["input", "contents", "max_tokens", "generationConfig"] {
        assert!(ollama.body.get(foreign).is_none(), "{foreign}");
    }
    fs::remove_dir_all(dir).unwrap();
}

/// Each native protocol's tool exchange survives the whole engine: the call is
/// executed, and its result goes back under the id the provider issued.
#[test]
fn native_tool_exchanges_round_trip_through_the_engine() {
    let dir = std::env::temp_dir().join(format!("lyon-native-tools-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("note"), "fixture-data").unwrap();
    let (base, mock) = serve(6, |request| {
        if carries_result(request) {
            reply(&request.line)
        } else {
            tool_call(&request.line)
        }
    });
    let run = |env: &[(&str, &str)], api: &str| {
        let mut env = env.to_vec();
        env.push(("LYON_RUST_MODEL", "m"));
        let output = run(
            &dir,
            &env,
            &["--api", api, "--allow-read", "-p", "read the note"],
        );
        assert!(
            output.status.success(),
            "{api}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(said(&output), "Hi there", "{api}");
    };
    run(
        &[
            ("LYON_RUST_BASE_URL", &format!("{base}/v1")),
            ("LYON_RUST_API_KEY", "sk-ant-fake"),
        ],
        "anthropic",
    );
    run(
        &[
            ("LYON_RUST_BASE_URL", &format!("{base}/v1beta")),
            ("LYON_RUST_API_KEY", "AIza-fake-0123456789"),
        ],
        "gemini",
    );
    run(&[("LYON_RUST_BASE_URL", &base)], "ollama");

    let seen = mock.join().unwrap();
    for pair in seen.chunks(2) {
        let (call, result) = (&pair[0], &pair[1]);
        assert_eq!(call.line, result.line);
        // The call went out with the engine's tool definitions in the protocol's shape.
        let text = call.body.to_string();
        assert!(text.contains("read_file"), "{}", call.line);
        assert!(!carries_result(call), "{}", call.line);
        assert!(carries_result(result), "{}", result.body);
        assert!(
            result.body.to_string().contains("fixture-data"),
            "{}",
            result.body
        );
    }
    let (anthropic, gemini, ollama) = (&seen[1], &seen[3], &seen[5]);
    assert_eq!(anthropic.line, "/v1/messages");
    assert!(
        seen[0].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "read_file" && t.get("input_schema").is_some()),
        "read_file declared in the Messages shape"
    );
    assert!(seen[0].body["system"].is_array() && seen[0].body.get("tool_choice").is_none());
    let results = anthropic.body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_array()
        .unwrap();
    assert_eq!(results[0]["type"], "tool_result");
    assert_eq!(
        results[0]["tool_use_id"], "toolu_fixture",
        "the provider's own id"
    );
    assert!(
        !anthropic.body.to_string().contains("call_anthropic"),
        "the synthetic id stays private"
    );
    assert_eq!(
        gemini.line,
        "/v1beta/models/m:streamGenerateContent?alt=sse"
    );
    assert!(
        seen[2].body["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "read_file"),
        "read_file declared in Gemini functionDeclarations"
    );
    let response = &gemini.body["contents"].as_array().unwrap().last().unwrap()["parts"][0]["functionResponse"];
    assert_eq!(response["name"], "read_file");
    assert_eq!(ollama.line, "/api/chat");
    assert!(
        seen[4].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "read_file"),
        "read_file declared in Ollama tools"
    );
    let tool = ollama.body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(tool["role"], "tool");
    assert_eq!(tool["tool_name"], "read_file");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn native_selectors_refuse_what_they_do_not_take() {
    let dir = std::env::temp_dir().join(format!("lyon-native-refusals-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let generic = [
        ("LYON_RUST_BASE_URL", "https://example.invalid/v1"),
        ("LYON_RUST_MODEL", "gpt-4o"),
        ("LYON_RUST_API_KEY", "fake"),
    ];
    // The ambient AWS credentials never leave the official runtime: a custom endpoint
    // is refused, with or without a region, until a key is bound or the profile opts in.
    let ambient = [
        ("AWS_ACCESS_KEY_ID", "AKIA_FAKE"),
        ("AWS_SECRET_ACCESS_KEY", "secret"),
    ];
    let output = run(
        &dir,
        &[generic[0], generic[1], ambient[0], ambient[1]],
        &["--api", "bedrock", "--aws-region", "us-east-1", "-p", "hi"],
    );
    refused(&output, "ambient AWS credentials go only to the official Bedrock runtime");
    // The official runtime without credentials names the pair SigV4 needs.
    let keyless = [
        (
            "LYON_RUST_BASE_URL",
            "https://bedrock-runtime.us-east-1.amazonaws.com",
        ),
        (
            "LYON_RUST_MODEL",
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
        ),
    ];
    let output = run(&dir, &keyless, &["--api", "bedrock", "-p", "hi"]);
    refused(
        &output,
        "sigv4 needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in the environment",
    );
    // An unknown label on the command line and in the environment.
    let output = run(&dir, &generic, &["--api", "claude", "-p", "hi"]);
    refused(&output, "invalid value 'claude'");
    let output = run(
        &dir,
        &[generic.as_slice(), &[("LYON_API", "claude")]].concat(),
        &["-p", "hi"],
    );
    refused(
        &output,
        "--api and LYON_API must be chat, responses, anthropic, gemini, azure, azure-responses, ollama, bedrock or auto",
    );
    // The Azure version and the AWS region apply to their protocols only.
    let output = run(
        &dir,
        &generic,
        &["--api", "chat", "--api-version", "2024-10-21", "-p", "hi"],
    );
    refused(
        &output,
        "--api-version applies to the azure and azure-responses protocols only",
    );
    let output = run(
        &dir,
        &generic,
        &[
            "--api",
            "anthropic",
            "--aws-region",
            "us-east-1",
            "-p",
            "hi",
        ],
    );
    refused(&output, "--aws-region applies to the bedrock protocol only");
    // Direct selections without an address need what their root is made of.
    let output = run(
        &dir,
        &[("LYON_RUST_MODEL", "gpt-4o"), ("LYON_RUST_API_KEY", "fake")],
        &["--api", "azure", "-p", "hi"],
    );
    refused(
        &output,
        "--base-url is required for the azure and azure-responses protocols",
    );
    let output = run(
        &dir,
        &[(
            "LYON_RUST_MODEL",
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
        )],
        &["--api", "bedrock", "-p", "hi"],
    );
    refused(
        &output,
        "--aws-region (or AWS_REGION) is required for the bedrock protocol without --base-url",
    );
    fs::remove_dir_all(dir).unwrap();
}
