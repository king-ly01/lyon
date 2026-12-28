use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("lyon_acp_p1_{tag}_{}_{}", std::process::id(), ts));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn validate_wire_frame(frame: &Value) {
    if frame.get("id").is_some() {
        lyon_contracts::validate("acp_jsonrpc", "Response", frame)
            .unwrap_or_else(|e| panic!("invalid Response frame {frame}: {e}"));
    } else {
        lyon_contracts::validate("acp_jsonrpc", "Notification", frame)
            .unwrap_or_else(|e| panic!("invalid Notification frame {frame}: {e}"));
        let ev = &frame["params"];
        lyon_contracts::validate("acp_jsonrpc", "StreamEvent", ev)
            .unwrap_or_else(|e| panic!("invalid StreamEvent {ev}: {e}"));
    }
}

#[test]
fn lyon_acp_stdio_mode_serves_valid_jsonrpc_and_tool_router() {
    let dir = unique_temp_dir("store");
    let db = dir.join("acp.db");
    let mut child = Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
        .arg("--acp")
        .arg("--db")
        .arg(&db)
        .env("XDG_CONFIG_HOME", dir.join("xdg_cfg"))
        .env("XDG_DATA_HOME", dir.join("xdg_data"))
        .env("XDG_CACHE_HOME", dir.join("xdg_cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lyon-rust --acp");

    {
        let mut stdin = child.stdin.take().unwrap();
        let reqs = [
            json!({"jsonrpc": "2.0", "id": "1", "method": "initialize"}),
            json!({
                "jsonrpc": "2.0",
                "id": "2",
                "method": "tools/route",
                "params": {
                    "turn_id": "turn_cli_1",
                    "intent": "search code and edit files",
                    "candidate_tools": [
                        "read_file", "edit_file", "write_file", "grep_search",
                        "find_files", "list_dir", "shell", "update_tasks",
                        "desktop_observe", "desktop_act", "browser", "web_search"
                    ],
                    "active_tools_cap": 10
                }
            }),
            json!({"jsonrpc": "2.0", "id": "3", "method": "plugins/list"}),
        ];
        for r in reqs {
            writeln!(stdin, "{r}").unwrap();
        }
        stdin.flush().unwrap();
    }

    let stdout = child.stdout.take().unwrap();
    let frames: Vec<Value> = BufReader::new(stdout)
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    let status = child.wait().unwrap();
    assert!(status.success(), "lyon --acp exited with {status}");

    let mut responses = Vec::new();
    let mut seqs = Vec::new();
    for frame in &frames {
        validate_wire_frame(frame);
        if frame.get("id").is_some() {
            assert!(frame.get("error").is_none(), "unexpected error: {frame}");
            responses.push(frame);
        } else {
            seqs.push(frame["params"]["seq"].as_u64().unwrap());
        }
    }
    assert_eq!(responses.len(), 3, "expected 3 JSON-RPC responses: {frames:?}");
    assert_eq!(seqs, vec![1, 2, 3], "expected monotonic stream event seqs");

    let routed = &responses[1]["result"];
    lyon_contracts::validate("tool_router", "ToolRouteResponse", routed)
        .expect("live --acp tools/route result must satisfy lyon-contracts");
    let active = routed["active_tools"].as_array().unwrap();
    assert!((8..=10).contains(&active.len()), "expected 8..=10 active tools, got {}", active.len());
    let _ = std::fs::remove_dir_all(&dir);
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut content_len: Option<usize> = None;
    let mut header_end: Option<usize> = None;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    let want = end + content_len.unwrap_or(0);
                    if buf.len() >= want {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn write_sse_response(stream: &mut std::net::TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn sse_text(text: &str) -> String {
    format!(
        "data: {}\r\n\r\ndata: {}\r\n\r\ndata: [DONE]\r\n\r\n",
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}})
    )
}

fn sse_tool_call(call_id: &str, name: &str, args_json: &str) -> String {
    format!(
        "data: {}\r\n\r\ndata: {}\r\n\r\ndata: [DONE]\r\n\r\n",
        json!({
            "choices":[{
                "index":0,
                "delta":{
                    "tool_calls":[{
                        "index":0,
                        "id":call_id,
                        "type":"function",
                        "function":{"name":name,"arguments":args_json}
                    }]
                },
                "finish_reason":null
            }]
        }),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":4,"total_tokens":9}})
    )
}

/// Spawns a real local OpenAI-compatible mock LLM HTTP server scripted by request body content.
fn start_mock_llm() -> (String, Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock llm");
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let rec_bg = Arc::clone(&recorded);
    let hits_bg = Arc::clone(&hits);

    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else { break };
            let rec_c = Arc::clone(&rec_bg);
            let hits_c = Arc::clone(&hits_bg);
            thread::spawn(move || {
                let raw = read_http_request(&mut stream);
                let body = raw.split_once("\r\n\r\n").map(|(_, b)| b.to_owned()).unwrap_or_default();
                let seq = hits_c.fetch_add(1, Ordering::SeqCst);
                rec_c.lock().unwrap().push(body.clone());

                // Route scripted scenarios based on prompt/history content:
                if body.contains("CANCEL_ME_SLOW") {
                    // Hold stream open so `session/cancel` cancels an actively running turn.
                    thread::sleep(Duration::from_secs(5));
                    write_sse_response(&mut stream, &sse_text("too late"));
                } else if body.contains("RUN_APPROVAL_SHELL") {
                    if body.contains("\"role\":\"tool\"") {
                        write_sse_response(&mut stream, &sse_text("approved shell finished"));
                    } else {
                        write_sse_response(
                            &mut stream,
                            &sse_tool_call("call_sh_1", "shell", r#"{"command":"echo acp_approved_ok"}"#),
                        );
                    }
                } else if body.contains("STEER_TARGET_TURN") {
                    if body.contains("STEER_NEW_COURSE") {
                        write_sse_response(&mut stream, &sse_text("steered reply ok"));
                    } else {
                        // Emit thinking chunk and pause briefly so client can send mid-turn `session/steer`
                        // before visible body output commits (CP1 soft-cancel).
                        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(hdr.as_bytes());
                        let chunk1 = format!(
                            "data: {}\r\n\r\n",
                            json!({"choices":[{"index":0,"delta":{"reasoning_content":"thinking..."},"finish_reason":null}]})
                        );
                        let _ = write!(stream, "{:x}\r\n{}\r\n", chunk1.len(), chunk1);
                        let _ = stream.flush();
                        thread::sleep(Duration::from_millis(600));
                        let chunk2 = sse_text(&format!("unsteered_{seq}"));
                        let _ = write!(stream, "{:x}\r\n{}\r\n0\r\n\r\n", chunk2.len(), chunk2);
                        let _ = stream.flush();
                    }
                } else {
                    write_sse_response(&mut stream, &sse_text("default ok"));
                }
            });
        }
    });

    (format!("http://{addr}/v1"), recorded, hits)
}

#[test]
fn lyon_acp_e2e_engine_steer_approve_cancel_rewind_and_errors() {
    let dir = unique_temp_dir("e2e");
    let db = dir.join("e2e.db");
    let (base_url, recorded_reqs, _hits) = start_mock_llm();

    let mut child = Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
        .arg("--acp")
        .arg("--base-url")
        .arg(&base_url)
        .arg("--model")
        .arg("test-model")
        .arg("--db")
        .arg(&db)
        .env("XDG_CONFIG_HOME", dir.join("xdg_cfg"))
        .env("XDG_DATA_HOME", dir.join("xdg_data"))
        .env("XDG_CACHE_HOME", dir.join("xdg_cache"))
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lyon-rust --acp engine mode");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (frame_tx, frame_rx) = std::sync::mpsc::channel::<Value>();
    let reader_thread = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("invalid JSON on stdout: {e}: {line}"));
            validate_wire_frame(&val);
            let _ = frame_tx.send(val);
        }
    });

    let mut all_frames = Vec::<Value>::new();
    let mut last_seq = 0u64;

    let mut recv_until = |timeout: Duration, mut pred: Box<dyn FnMut(&Value) -> bool>| -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for expected ACP frame; seen={all_frames:?}");
            let frame = frame_rx
                .recv_timeout(rem)
                .unwrap_or_else(|e| panic!("channel timeout ({e}); seen={all_frames:?}"));
            if frame.get("id").is_none() {
                let seq = frame["params"]["seq"].as_u64().unwrap();
                assert!(seq > last_seq, "StreamEvent seq must be strictly monotonic: {seq} <= {last_seq}");
                last_seq = seq;
            }
            let matched = pred(&frame);
            all_frames.push(frame.clone());
            if matched {
                return frame;
            }
        }
    };

    let mut send = |val: &Value| {
        writeln!(stdin, "{val}").unwrap();
        stdin.flush().unwrap();
    };

    // 1. initialize (engine mode)
    send(&json!({"jsonrpc": "2.0", "id": "init_1", "method": "initialize"}));
    let init_resp = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "init_1"));
    assert_eq!(init_resp["result"]["mode"], "engine");
    assert_eq!(init_resp["result"]["capabilities"]["steer"], true);
    assert_eq!(init_resp["result"]["capabilities"]["approve"], true);
    assert_eq!(init_resp["result"]["capabilities"]["rewind"], true);

    // 2. Turn 1: prompt -> mid-turn wrong turn_id steer rejected -> valid turn_id steer applied -> steered turn completes
    send(&json!({
        "jsonrpc": "2.0",
        "id": "p_1",
        "method": "session/prompt",
        "params": {
            "session_id": "sess_e2e",
            "prompt": "STEER_TARGET_TURN initial prompt",
            "cwd": dir.to_string_lossy()
        }
    }));
    let p1_resp = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "p_1"));
    assert!(p1_resp.get("error").is_none(), "prompt failed: {p1_resp}");
    let turn1_id = p1_resp["result"]["turn_id"].as_str().unwrap().to_owned();
    let cp1_id = p1_resp["result"]["checkpoint_id"].as_str().unwrap().to_owned();

    // Give the turn ~60ms to enter model wait, then test wrong turn_id rejection + real steer
    thread::sleep(Duration::from_millis(60));
    send(&json!({
        "jsonrpc": "2.0",
        "id": "steer_bad",
        "method": "session/steer",
        "params": {
            "session_id": "sess_e2e",
            "turn_id": "turn_wrong_999",
            "text": "should fail"
        }
    }));
    let bad_steer = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "steer_bad"));
    assert_eq!(bad_steer["error"]["code"], -32602);

    send(&json!({
        "jsonrpc": "2.0",
        "id": "steer_ok",
        "method": "session/steer",
        "params": {
            "session_id": "sess_e2e",
            "turn_id": turn1_id,
            "text": "STEER_NEW_COURSE switch immediately"
        }
    }));
    let ok_steer = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "steer_ok"));
    assert_eq!(ok_steer["result"]["applied"], true);

    // Queue a followup while turn 1 is still finishing
    send(&json!({
        "jsonrpc": "2.0",
        "id": "fu_1",
        "method": "session/followup",
        "params": {"session_id": "sess_e2e", "text": "next step after steer"}
    }));
    let fu_resp = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "fu_1"));
    assert_eq!(fu_resp["result"]["queued"], true);
    assert_eq!(fu_resp["result"]["queue_depth"], 1);

    let t1_done = recv_until(
        Duration::from_secs(8),
        Box::new(|f| f["params"]["event"] == "turn_completed" && f["params"]["data"]["turn_id"] == turn1_id),
    );
    assert!(
        t1_done["params"]["data"]["reply"]
            .as_str()
            .unwrap_or_default()
            .contains("steered reply ok"),
        "expected steered reply, got {t1_done}"
    );
    assert!(
        recorded_reqs
            .lock()
            .unwrap()
            .iter()
            .any(|b| b.contains("STEER_NEW_COURSE")),
        "mock LLM should have received the steered instruction"
    );

    // 3. Turn 2: real Engine shell tool -> approval_requested -> invalid/unknown approve rejected -> real approve unblocks tool!
    send(&json!({
        "jsonrpc": "2.0",
        "id": "p_2",
        "method": "session/prompt",
        "params": {
            "session_id": "sess_e2e",
            "prompt": "RUN_APPROVAL_SHELL please run echo",
            "cwd": dir.to_string_lossy()
        }
    }));
    let p2_resp = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "p_2"));
    let turn2_id = p2_resp["result"]["turn_id"].as_str().unwrap().to_owned();

    let appr_ev = recv_until(
        Duration::from_secs(8),
        Box::new(|f| f["params"]["event"] == "approval_requested"),
    );
    let apr_req_id = appr_ev["params"]["data"]["request_id"].as_str().unwrap().to_owned();

    // Unknown request_id must fail closed
    send(&json!({
        "jsonrpc": "2.0",
        "id": "apr_unknown",
        "method": "session/approve",
        "params": {"session_id": "sess_e2e", "request_id": "apr_nope", "decision": "allow"}
    }));
    let apr_unk = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "apr_unknown"));
    assert_eq!(apr_unk["error"]["code"], -32602);

    // Invalid decision must fail closed
    send(&json!({
        "jsonrpc": "2.0",
        "id": "apr_bad_dec",
        "method": "session/approve",
        "params": {"session_id": "sess_e2e", "request_id": apr_req_id, "decision": "maybe"}
    }));
    let apr_bad = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "apr_bad_dec"));
    assert_eq!(apr_bad["error"]["code"], -32602);

    // Real approval unblocks Engine shell execution!
    send(&json!({
        "jsonrpc": "2.0",
        "id": "apr_ok",
        "method": "session/approve",
        "params": {"session_id": "sess_e2e", "request_id": apr_req_id, "decision": "allow"}
    }));
    let apr_ok = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "apr_ok"));
    assert_eq!(apr_ok["result"]["resolved"], true);

    let t2_done = recv_until(
        Duration::from_secs(8),
        Box::new(|f| f["params"]["event"] == "turn_completed" && f["params"]["data"]["turn_id"] == turn2_id),
    );
    assert!(
        t2_done["params"]["data"]["reply"]
            .as_str()
            .unwrap_or_default()
            .contains("approved shell finished"),
        "expected approved shell turn completion, got {t2_done}"
    );

    // 4. session/answer fail-closed validation (empty answers & unknown request_id)
    send(&json!({
        "jsonrpc": "2.0",
        "id": "ans_empty",
        "method": "session/answer",
        "params": {"session_id": "sess_e2e", "request_id": "qst_1", "answers": []}
    }));
    let ans_empty = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "ans_empty"));
    assert_eq!(ans_empty["error"]["code"], -32602);

    send(&json!({
        "jsonrpc": "2.0",
        "id": "ans_unk",
        "method": "session/answer",
        "params": {"session_id": "sess_e2e", "request_id": "qst_unknown", "answers": ["yes"]}
    }));
    let ans_unk = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "ans_unk"));
    assert_eq!(ans_unk["error"]["code"], -32602);

    // 5. Turn 3: slow prompt -> real in-flight session/cancel
    send(&json!({
        "jsonrpc": "2.0",
        "id": "p_3",
        "method": "session/prompt",
        "params": {
            "session_id": "sess_e2e",
            "prompt": "CANCEL_ME_SLOW",
            "cwd": dir.to_string_lossy()
        }
    }));
    let p3_resp = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "p_3"));
    let turn3_id = p3_resp["result"]["turn_id"].as_str().unwrap().to_owned();
    thread::sleep(Duration::from_millis(80));
    send(&json!({
        "jsonrpc": "2.0",
        "id": "cancel_3",
        "method": "session/cancel",
        "params": {"session_id": "sess_e2e", "turn_id": turn3_id}
    }));
    let cancel_resp = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "cancel_3"));
    assert_eq!(cancel_resp["result"]["cancelled"], true);
    let _ = recv_until(
        Duration::from_secs(5),
        Box::new(|f| {
            matches!(
                f["params"]["event"].as_str(),
                Some("turn_cancelled" | "turn_failed")
            ) && f["params"]["data"]["turn_id"] == turn3_id
        }),
    );

    // 6. session/rewind: unknown checkpoint rejected; real cp1_id truncates SQLite session back to 0 messages
    send(&json!({
        "jsonrpc": "2.0",
        "id": "rw_bad",
        "method": "session/rewind",
        "params": {"session_id": "sess_e2e", "node_id": "cp_unknown"}
    }));
    let rw_bad = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "rw_bad"));
    assert_eq!(rw_bad["error"]["code"], -32602);

    send(&json!({
        "jsonrpc": "2.0",
        "id": "rw_ok",
        "method": "session/rewind",
        "params": {"session_id": "sess_e2e", "node_id": cp1_id, "restore_files": false}
    }));
    let rw_ok = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "rw_ok"));
    assert_eq!(rw_ok["result"]["rewound"], true);
    assert_eq!(rw_ok["result"]["restored_messages"], 0);

    // 7. Malformed NDJSON frame must produce a JSON-RPC -32700 parse error response
    writeln!(stdin, "{{not valid json").unwrap();
    stdin.flush().unwrap();
    let parse_err = recv_until(Duration::from_secs(5), Box::new(|f| f["error"]["code"] == -32700));
    assert_eq!(parse_err["error"]["code"], -32700);

    drop(stdin);
    let status = child.wait().unwrap();
    let _ = reader_thread.join();
    assert!(status.success(), "lyon --acp exited with {status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lyon_acp_binary_replays_all_acp_and_tool_router_golden_fixtures_end_to_end() {
    use lyon_contracts::ContractEnvelope;
    use std::path::Path;

    let golden_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../apex-shared/lyon-contracts/golden");
    assert!(golden_root.is_dir(), "missing golden dir: {}", golden_root.display());

    let dir = unique_temp_dir("golden_e2e");
    let db = dir.join("golden_e2e.db");
    let (base_url, recorded_reqs, _hits) = start_mock_llm();

    let mut child = Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
        .arg("--acp")
        .arg("--base-url")
        .arg(&base_url)
        .arg("--model")
        .arg("test-model")
        .arg("--db")
        .arg(&db)
        .env("XDG_CONFIG_HOME", dir.join("xdg_cfg"))
        .env("XDG_DATA_HOME", dir.join("xdg_data"))
        .env("XDG_CACHE_HOME", dir.join("xdg_cache"))
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lyon-rust --acp for golden replay");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (frame_tx, frame_rx) = std::sync::mpsc::channel::<Value>();
    let reader_thread = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("invalid JSON on stdout: {e}: {line}"));
            validate_wire_frame(&val);
            let _ = frame_tx.send(val);
        }
    });

    let mut last_seq = 0u64;
    let mut recv_until = |timeout: Duration, mut pred: Box<dyn FnMut(&Value) -> bool>| -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for production ACP binary response");
            let frame = frame_rx.recv_timeout(rem).expect("recv_timeout");
            if frame.get("id").is_none() {
                let seq = frame["params"]["seq"].as_u64().unwrap();
                assert!(seq > last_seq, "non-monotonic seq {seq} <= {last_seq}");
                last_seq = seq;
            }
            if pred(&frame) {
                return frame;
            }
        }
    };

    let mut send = |val: &Value| {
        writeln!(stdin, "{val}").unwrap();
        stdin.flush().unwrap();
    };

    let load_fixture = |bucket: &str, file: &str| -> ContractEnvelope {
        let raw = std::fs::read_to_string(golden_root.join(bucket).join(file))
            .unwrap_or_else(|e| panic!("read {bucket}/{file}: {e}"));
        serde_json::from_str(&raw).unwrap()
    };

    // --- 1. Valid Request golden fixture (`session/submit`) through production binary ---
    let req_submit = load_fixture("valid", "acp_jsonrpc_Request_submit.json");
    let mut req_submit_val = req_submit.payload.clone();
    if let Some(params) = req_submit_val.get_mut("params").and_then(Value::as_object_mut) {
        params.insert("cwd".into(), json!(dir.to_string_lossy()));
    }
    let submit_req_id = req_submit_val["id"].as_str().unwrap().to_owned();
    send(&req_submit_val);
    let r = recv_until(Duration::from_secs(5), Box::new(move |f| f["id"] == submit_req_id));
    assert!(r.get("error").is_none(), "valid Request_submit failed: {r}");
    let submit_turn_id = r["result"]["turn_id"].as_str().unwrap().to_owned();
    let submit_cp = r["result"]["checkpoint_id"].as_str().unwrap().to_owned();
    let _ = recv_until(
        Duration::from_secs(8),
        Box::new(move |f| f["params"]["event"] == "turn_completed" && f["params"]["data"]["turn_id"] == submit_turn_id),
    );

    // --- 2. Valid SubmitCommand golden fixture ---
    let sub_cmd = load_fixture("valid", "acp_jsonrpc_SubmitCommand_cwd.json");
    let mut sub_params = sub_cmd.payload.clone();
    sub_params["cwd"] = json!(dir.to_string_lossy());
    let sub_sid = sub_params["session_id"].as_str().unwrap().to_owned();
    send(&json!({"jsonrpc":"2.0","id":"g_submit_cmd","method":"session/prompt","params":sub_params}));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_submit_cmd"));
    assert!(r.get("error").is_none(), "valid SubmitCommand failed: {r}");
    let sub_tid = r["result"]["turn_id"].as_str().unwrap().to_owned();
    let sub_cp = r["result"]["checkpoint_id"].as_str().unwrap().to_owned();
    let sub_store_id = r["result"]["store_session_id"].as_str().unwrap().to_owned();
    let _ = recv_until(
        Duration::from_secs(8),
        Box::new(move |f| f["params"]["event"] == "turn_completed" && f["params"]["data"]["turn_id"] == sub_tid),
    );

    // --- 3. Valid FollowUpCommand golden fixture ---
    let fu_cmd = load_fixture("valid", "acp_jsonrpc_FollowUpCommand_next.json");
    send(&json!({"jsonrpc":"2.0","id":"g_fu","method":"session/followup","params":fu_cmd.payload}));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_fu"));
    assert_eq!(r["result"]["queued"], true);

    // --- 4. Valid SteerCommand golden fixture against a LIVE in-flight Engine turn ---
    let mut steer_params = load_fixture("valid", "acp_jsonrpc_SteerCommand_midturn.json").payload;
    let steer_sid = steer_params["session_id"].as_str().unwrap().to_owned();
    send(&json!({
        "jsonrpc":"2.0","id":"g_steer_turn","method":"session/prompt",
        "params":{"session_id":steer_sid,"prompt":"STEER_TARGET_TURN golden","cwd":dir.to_string_lossy()}
    }));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_steer_turn"));
    let live_steer_tid = r["result"]["turn_id"].as_str().unwrap().to_owned();
    thread::sleep(Duration::from_millis(60));
    steer_params["turn_id"] = json!(live_steer_tid);
    let orig_text = steer_params["text"].as_str().unwrap().to_owned();
    steer_params["text"] = json!(format!("STEER_NEW_COURSE {orig_text}"));
    send(&json!({"jsonrpc":"2.0","id":"g_steer","method":"session/steer","params":steer_params}));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_steer"));
    assert_eq!(r["result"]["applied"], true);
    let _ = recv_until(
        Duration::from_secs(8),
        Box::new(move |f| f["params"]["event"] == "turn_completed" && f["params"]["data"]["turn_id"] == live_steer_tid),
    );
    assert!(recorded_reqs.lock().unwrap().iter().any(|b| b.contains(&orig_text)));

    // --- 5. Valid ApproveCommand golden fixture unblocking a REAL shell tool approval ---
    let mut appr_params = load_fixture("valid", "acp_jsonrpc_ApproveCommand_always.json").payload;
    let appr_sid = appr_params["session_id"].as_str().unwrap().to_owned();
    send(&json!({
        "jsonrpc":"2.0","id":"g_appr_turn","method":"session/prompt",
        "params":{"session_id":appr_sid,"prompt":"RUN_APPROVAL_SHELL golden","cwd":dir.to_string_lossy()}
    }));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_appr_turn"));
    let live_appr_tid = r["result"]["turn_id"].as_str().unwrap().to_owned();
    let appr_ev = recv_until(Duration::from_secs(8), Box::new(|f| f["params"]["event"] == "approval_requested"));
    appr_params["request_id"] = appr_ev["params"]["data"]["request_id"].clone();
    send(&json!({"jsonrpc":"2.0","id":"g_appr","method":"session/approve","params":appr_params}));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_appr"));
    assert_eq!(r["result"]["resolved"], true);
    let _ = recv_until(
        Duration::from_secs(8),
        Box::new(move |f| f["params"]["event"] == "turn_completed" && f["params"]["data"]["turn_id"] == live_appr_tid),
    );

    // --- 6. Valid AnswerCommand golden fixture (fails closed cleanly when no question is pending) ---
    let ans_cmd = load_fixture("valid", "acp_jsonrpc_AnswerCommand_two.json");
    send(&json!({"jsonrpc":"2.0","id":"g_ans","method":"session/answer","params":ans_cmd.payload}));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_ans"));
    assert_eq!(r["error"]["code"], -32602);

    // --- 7. Valid CancelCommand golden fixture cancelling a LIVE slow Engine turn ---
    let mut can_params = load_fixture("valid", "acp_jsonrpc_CancelCommand_turn.json").payload;
    let can_sid = can_params["session_id"].as_str().unwrap().to_owned();
    send(&json!({
        "jsonrpc":"2.0","id":"g_can_turn","method":"session/prompt",
        "params":{"session_id":can_sid,"prompt":"CANCEL_ME_SLOW golden","cwd":dir.to_string_lossy()}
    }));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_can_turn"));
    let live_can_tid = r["result"]["turn_id"].as_str().unwrap().to_owned();
    thread::sleep(Duration::from_millis(60));
    can_params["turn_id"] = json!(live_can_tid);
    send(&json!({"jsonrpc":"2.0","id":"g_can","method":"session/cancel","params":can_params}));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_can"));
    assert_eq!(r["result"]["cancelled"], true);
    let _ = recv_until(
        Duration::from_secs(5),
        Box::new(move |f| matches!(f["params"]["event"].as_str(), Some("turn_cancelled" | "turn_failed")) && f["params"]["data"]["turn_id"] == live_can_tid),
    );

    // --- 8. Valid RewindCommand golden fixture rewinding REAL persisted SQLite history ---
    // First rewind to Turn 2's checkpoint (sub_cp), then rewind all the way to Turn 1's checkpoint (submit_cp -> 0).
    let mut rw_params = load_fixture("valid", "acp_jsonrpc_RewindCommand_files.json").payload;
    rw_params["session_id"] = json!(sub_sid);
    rw_params["node_id"] = json!(sub_cp);
    send(&json!({"jsonrpc":"2.0","id":"g_rw_mid","method":"session/rewind","params":rw_params}));
    let r_mid = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_rw_mid"));
    assert_eq!(r_mid["result"]["rewound"], true);
    let mid_count = r_mid["result"]["restored_messages"].as_u64().unwrap();
    assert!(mid_count <= 2, "expected <=2 messages at Turn 2 checkpoint, got {mid_count}");

    let mut rw_zero = load_fixture("valid", "acp_jsonrpc_RewindCommand_files.json").payload;
    rw_zero["session_id"] = json!(sub_sid);
    rw_zero["node_id"] = json!(submit_cp);
    send(&json!({"jsonrpc":"2.0","id":"g_rw","method":"session/rewind","params":rw_zero}));
    let r = recv_until(Duration::from_secs(5), Box::new(|f| f["id"] == "g_rw"));
    assert_eq!(r["result"]["rewound"], true);
    assert_eq!(r["result"]["restored_messages"], 0);

    // --- 9. Replay ALL invalid acp_jsonrpc_* & tool_router_* command/request fixtures through production binary ---
    let mut invalid_checked = 0usize;
    for entry in std::fs::read_dir(golden_root.join("invalid")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let Ok(env) = serde_json::from_str::<ContractEnvelope>(&raw) else {
            continue;
        };
        let req_id = format!("ginv_{invalid_checked}");
        let req = match (env.contract.as_str(), env.type_name.as_str()) {
            ("acp_jsonrpc", "Request") => Some(env.payload.clone()),
            ("acp_jsonrpc", "SubmitCommand") => Some(json!({"jsonrpc":"2.0","id":req_id,"method":"session/prompt","params":env.payload})),
            ("acp_jsonrpc", "SteerCommand") => Some(json!({"jsonrpc":"2.0","id":req_id,"method":"session/steer","params":env.payload})),
            ("acp_jsonrpc", "FollowUpCommand") => Some(json!({"jsonrpc":"2.0","id":req_id,"method":"session/followup","params":env.payload})),
            ("acp_jsonrpc", "ApproveCommand") => Some(json!({"jsonrpc":"2.0","id":req_id,"method":"session/approve","params":env.payload})),
            ("acp_jsonrpc", "AnswerCommand") => Some(json!({"jsonrpc":"2.0","id":req_id,"method":"session/answer","params":env.payload})),
            ("acp_jsonrpc", "CancelCommand") => Some(json!({"jsonrpc":"2.0","id":req_id,"method":"session/cancel","params":env.payload})),
            ("acp_jsonrpc", "RewindCommand") => Some(json!({"jsonrpc":"2.0","id":req_id,"method":"session/rewind","params":env.payload})),
            ("tool_router", "ToolRouteRequest") => Some(json!({"jsonrpc":"2.0","id":req_id,"method":"tools/route","params":env.payload})),
            _ => None,
        };
        if let Some(frame) = req {
            send(&frame);
            let resp = recv_until(Duration::from_secs(5), Box::new(|f| f.get("id").is_some()));
            assert!(
                resp.get("error").is_some(),
                "invalid golden fixture {name} unexpectedly succeeded in production binary: {resp}"
            );
            invalid_checked += 1;
        }
    }
    assert_eq!(invalid_checked, 4, "expected all 4 inbound invalid ACP/ToolRouter golden fixtures rejected by production binary");

    drop(stdin);
    let status = child.wait().unwrap();
    let _ = reader_thread.join();
    assert!(status.success(), "lyon --acp exited with {status}");

    // Verify real SQLite DB persisted the rewind (sub_store_id has 0 messages after rewind!)
    let conn = rusqlite::Connection::open(&db).expect("open sqlite db after rewind");
    let count: i64 = conn
        .query_row("SELECT count(*) FROM messages WHERE session_id = ?1", [&sub_store_id], |r| r.get(0))
        .expect("query rewound session messages");
    assert_eq!(count, 0, "expected SQLite messages truncated to 0 by golden RewindCommand, got {count}");

    let _ = std::fs::remove_dir_all(&dir);
}
