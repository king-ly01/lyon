use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::Command,
    thread,
};

#[test]
fn chat_survives_restart_and_dispatches_only_enabled_tools() {
    let dir = std::env::temp_dir().join(format!("lyon-chat-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("note"), "fixture-data").unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", server.local_addr().unwrap());
    let mock = thread::spawn(move || {
        let mut requests = Vec::new();
        for _ in 0..4 {
            let (mut socket, _) = server.accept().unwrap();
            let mut input = BufReader::new(&socket);
            let mut length = 0;
            let mut auth = false;
            for line in input.by_ref().lines() {
                let line = line.unwrap().to_ascii_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.strip_prefix("content-length: ") {
                    length = n.parse().unwrap();
                }
                if line == "authorization: bearer fake" {
                    auth = true;
                }
            }
            assert!(auth);
            let mut bytes = vec![0; length];
            input.read_exact(&mut bytes).unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let last = body["messages"].as_array().unwrap().last().unwrap();
            let (delta, finish) = if last["content"] == "read" {
                (
                    json!({"tool_calls":[{"index":0,"id":"t1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"note\"}"}}]}),
                    "tool_calls",
                )
            } else {
                (json!({"content":"你好 Rust"}), "stop")
            };
            requests.push(body);
            let response = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {response}\r\n\r\ndata: [DONE]\r\n\r\n").unwrap();
        }
        requests
    });
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
            .current_dir(&dir)
            .env_clear()
            .env("HOME", &dir)
            .env("LYON_RUST_BASE_URL", &base)
            .env("LYON_RUST_MODEL", "test")
            .env("LYON_RUST_API_KEY", "fake")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "你好 Rust"
        );
    };
    run(&["-p", "hello"]);
    run(&["-c", "-p", "again"]);
    run(&["--allow-read", "-p", "read"]);
    let requests = mock.join().unwrap();
    assert!(requests[0]["tools"].as_array().is_none_or(Vec::is_empty));
    let resumed = requests[1]["messages"].as_array().unwrap();
    assert_eq!(resumed[resumed.len() - 3]["content"], "hello");
    assert_eq!(resumed[resumed.len() - 2]["content"], "你好 Rust");
    let tools = requests[2]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["function"]["name"] == "read_file"));
    assert!(
        !tools
            .iter()
            .any(|t| matches!(t["function"]["name"].as_str(), Some("write_file" | "shell")))
    );
    let tool = requests[3]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(tool["tool_call_id"], "t1");
    assert!(tool["content"].as_str().unwrap().contains("fixture-data"));
    fs::remove_dir_all(dir).unwrap();
}
