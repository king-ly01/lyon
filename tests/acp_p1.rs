use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn lyon_acp_stdio_mode_serves_valid_jsonrpc_and_tool_router() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
        .arg("--acp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lyon-rust --acp");

    {
        let mut stdin = child.stdin.take().unwrap();
        let reqs = [
            serde_json::json!({"jsonrpc": "2.0", "id": "1", "method": "initialize"}),
            serde_json::json!({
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
            serde_json::json!({"jsonrpc": "2.0", "id": "3", "method": "plugins/list"}),
        ];
        for r in reqs {
            writeln!(stdin, "{r}").unwrap();
        }
        stdin.flush().unwrap();
    }

    let stdout = child.stdout.take().unwrap();
    let frames: Vec<serde_json::Value> = BufReader::new(stdout)
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    let status = child.wait().unwrap();
    assert!(status.success(), "lyon --acp exited with {status}");

    let mut responses = Vec::new();
    let mut seqs = Vec::new();
    for frame in &frames {
        if frame.get("id").is_some() {
            lyon_contracts::validate("acp_jsonrpc", "Response", frame)
                .expect("every live --acp Response must satisfy lyon-contracts");
            assert!(frame.get("error").is_none(), "unexpected error: {frame}");
            responses.push(frame);
        } else {
            lyon_contracts::validate("acp_jsonrpc", "Notification", frame)
                .expect("every live --acp Notification must satisfy lyon-contracts");
            let ev = &frame["params"];
            lyon_contracts::validate("acp_jsonrpc", "StreamEvent", ev)
                .expect("every live --acp StreamEvent must satisfy lyon-contracts");
            seqs.push(ev["seq"].as_u64().unwrap());
        }
    }
    assert_eq!(responses.len(), 3, "expected 3 JSON-RPC responses: {frames:?}");
    assert_eq!(seqs, vec![1, 2, 3], "expected monotonic stream event seqs");

    let routed = &responses[1]["result"];
    lyon_contracts::validate("tool_router", "ToolRouteResponse", routed)
        .expect("live --acp tools/route result must satisfy lyon-contracts");
    let active = routed["active_tools"].as_array().unwrap();
    assert!((8..=10).contains(&active.len()), "expected 8..=10 active tools, got {}", active.len());
}
