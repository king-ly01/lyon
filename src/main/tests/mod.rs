use super::*;

#[cfg(target_os = "linux")]
#[test]
fn run_controls_accept_configuration_but_reject_other_actions() {
    for control in ["--list-runs", "--cancel-run=id", "--follow-run=id"] {
        Args::try_parse_from(["lyon", control, "--model=test", "--store=a", "--db=b"]).unwrap();
        for other in ["-ptest", "--detach", "--doctor", "serve", "worker", "--list-runs", "--cancel-run=id", "--follow-run=id"] {
            assert!(Args::try_parse_from(["lyon", control, other]).is_err(), "{control} {other}");
        }
    }
    assert!(Args::try_parse_from(["lyon", "--store=a", "--db=b"]).is_err());
    Args::try_parse_from(["lyon", "-m", "test", "worker"]).unwrap();
}

#[test]
fn detached_finals_propagate_output_and_audit_errors() {
    let task = serde_json::json!({"status":"killed","audit_written":false});
    let mut full = [0u8; 0];
    let error = write_background_finals(&mut full[..], "session", vec![task.clone()]).unwrap_err();
    assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::WriteZero);
    let error = write_background_finals(io::sink(), "session", vec![task]).unwrap_err();
    assert!(error.to_string().contains("审计未写入"));
}

#[test]
fn detached_background_distinguishes_intentional_stop_from_failure() {
    for (status, code, ok) in [
        ("killed", None, true),
        ("exited", Some(0), true),
        ("exited", Some(1), false),
        ("exited", None, false),
        ("failed", None, false),
    ] {
        let task = serde_json::json!({"status":status,"exit_code":code,"audit_written":true});
        let mut out = Vec::new();
        let result = write_background_finals(&mut out, "session", vec![task]);
        assert_eq!(result.is_ok(), ok, "{status} {code:?}: {result:?}");
        let event: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(event["type"], "background_final");
        assert_eq!(event["task"]["status"], status);
    }
}

#[test]
fn tool_counts_accumulate_real_ends_only() {
    use progress::{Event, ToolStatus};
    use serde_json::json;
    let mut counts = ToolCounts::default();
    assert_eq!(counts.to_json(), json!({"succeeded":0,"failed":0,"blocked":0,"unknown":0}));
    let end = |id: Option<&str>, status| Event::ToolEnd {
        call_id: id.map(str::to_owned),
        name: if id.is_some() { "shell" } else { "subagent" }.into(),
        status,
        ok: status == ToolStatus::Succeeded,
        summary: String::new(),
        elapsed: std::time::Duration::ZERO,
        preview: vec![],
    };
    counts.record(&end(None, ToolStatus::Succeeded));
    counts.record(&end(Some("a"), ToolStatus::Failed));
    counts.record(&Event::Retry { attempt: 1, max: 2, reason: "retry".into() });
    counts.record(&end(Some("b"), ToolStatus::Blocked));
    counts.record(&end(Some("c"), ToolStatus::Unknown));
    counts.record(&end(Some("d"), ToolStatus::Succeeded));
    assert_eq!(counts.to_json(), json!({"succeeded":1,"failed":1,"blocked":1,"unknown":1}));
}

fn tri42_end(id: Option<&str>, name: &str, status: progress::ToolStatus) -> progress::Event {
    progress::Event::ToolEnd {
        call_id: id.map(str::to_owned),
        name: name.into(),
        status,
        ok: status == progress::ToolStatus::Succeeded,
        summary: String::new(),
        elapsed: std::time::Duration::ZERO,
        preview: vec![],
    }
}

#[test]
fn tri42_tool_counts_skip_subagent_ends_with_ids() {
    use progress::ToolStatus;
    use serde_json::json;
    let zero = json!({"succeeded":0,"failed":0,"blocked":0,"unknown":0});

    let mut counts = ToolCounts::default();
    let subagent = tri42_end(Some("sub-1"), "subagent", ToolStatus::Succeeded);
    counts.record(&subagent);
    assert_eq!(counts.to_json(), zero);
    assert!(matches!(
        &subagent,
        progress::Event::ToolEnd { call_id: Some(id), .. } if id == "sub-1"
    ));
    counts.record(&tri42_end(Some("call-1"), "delegate", ToolStatus::Succeeded));
    assert_eq!(
        counts.to_json(),
        json!({"succeeded":1,"failed":0,"blocked":0,"unknown":0})
    );

    for status in [
        ToolStatus::Succeeded,
        ToolStatus::Partial,
        ToolStatus::Failed,
        ToolStatus::Blocked,
        ToolStatus::Unknown,
    ] {
        let mut counts = ToolCounts::default();
        counts.record(&tri42_end(Some("sub-2"), "subagent", status));
        assert_eq!(counts.to_json(), zero);
        assert_eq!(counts.partial, 0);
    }

    let mut counts = ToolCounts::default();
    counts.record(&tri42_end(Some("a"), "shell", ToolStatus::Succeeded));
    counts.record(&tri42_end(Some("b"), "shell", ToolStatus::Partial));
    counts.record(&tri42_end(Some("c"), "shell", ToolStatus::Failed));
    counts.record(&tri42_end(Some("d"), "shell", ToolStatus::Blocked));
    counts.record(&tri42_end(Some("e"), "shell", ToolStatus::Unknown));
    counts.record(&tri42_end(None, "shell", ToolStatus::Succeeded));
    counts.record(&tri42_end(None, "subagent", ToolStatus::Succeeded));
    assert_eq!(
        counts.to_json(),
        json!({"succeeded":1,"failed":1,"blocked":1,"unknown":1,"partial":1})
    );
}

#[test]
fn invalid_options_and_cli_credentials_are_rejected() {
    for args in [
        &["--effort", "extreme"][..],
        &["--mode", "unsafe"],
        &["--agents", "2049"],
        &["--output-format", "stream-json"],
        &["--output-format", "xml", "-p", "test"],
        &["--fallback-model", "a,b"],
        &["--fallback-model", "a,b", "--batch", "tasks"],
        &["worker", "--token", "fixture"],
        &["serve", "--users", "{}", "--workers", "{}"],
        &["--file", "a.png", "--batch", "tasks"],
        &["--file", "a.png", "--list"],
        &["--file", "a.png", "--import", "old.db"],
    ] {
        assert!(
            Args::try_parse_from(std::iter::once("Lyon").chain(args.iter().copied())).is_err(),
            "{args:?}"
        );
    }
}

#[test]
fn file_option_parses_repeatedly() {
    let args =
        Args::try_parse_from(["Lyon", "-f", "a.png", "--file", "b.txt", "-p", "hi"]).unwrap();
    assert_eq!(args.file, ["a.png", "b.txt"].map(PathBuf::from));
    assert!(args.prompt.is_some() && args.file.len() == 2);
    let args = Args::try_parse_from(["Lyon", "--allow-web"]).unwrap();
    assert!(args.allow_web && args.file.is_empty());
    let args = Args::try_parse_from(["Lyon", "--dangerously-skip-permissions"]).unwrap();
    assert!(args.dangerously_skip_permissions);
}

#[test]
fn list_models_takes_the_output_format_and_the_fallback_flag_a_prompt() {
    for format in ["json", "stream-json"] {
        let args =
            Args::try_parse_from(["Lyon", "--list-models", "--output-format", format])
                .unwrap();
        assert!(args.output_format != Output::Text, "{format}");
    }
    let args = Args::try_parse_from(["Lyon", "-p", "hi", "--fallback-model", "a, b"]).unwrap();
    assert_eq!(args.fallback_model.as_deref(), Some("a, b"));
    let choices = [
        profiles::ModelChoice { key: "openai/gpt-4o".into(), profile: "openai".into(), model: "gpt-4o".into(), display: "gpt-4o".into(), detail: "api.openai.com".into(), ..Default::default() },
        profiles::ModelChoice { key: "local".into(), profile: "local".into(), model: "vendor/id".into(), display: "local".into(), detail: "Ollama 本地 · [默认]".into(), ..Default::default() },
    ];
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&models_json(&choices, Output::Json))
            .unwrap(),
        serde_json::json!([
            {"api":"chat","current":false,"default":false,"base_url":"","model": "gpt-4o", "display": "gpt-4o", "profile": "openai", "key": "openai/gpt-4o", "detail": "api.openai.com"},
            {"api":"chat","current":false,"default":false,"base_url":"","model": "vendor/id", "display": "local", "profile": "local", "key": "local", "detail": "Ollama 本地 · [默认]"},
        ])
    );
    let lines = models_json(&choices, Output::StreamJson)
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        lines.iter().map(|entry| entry["key"].as_str().unwrap()).collect::<Vec<_>>(),
        ["openai/gpt-4o", "local"]
    );
    assert_eq!(models_json(&choices, Output::Text), "");
}

/// CTR-07: `--list-models --probe --output-format json` with multiple providers is
/// one JSON array, not one object per line; `stream-json` keeps one object per line
/// and the text format keeps its tab-separated lines.
#[test]
fn ctr07_probe_output_is_one_json_array() -> Result<()> {
    let listing = br#"{"data":[{"id":"model-a"},{"id":"model-b"}]}"#.to_vec();
    let (base, requests, handle) =
        serve(vec![("200 OK", listing.clone()), ("200 OK", listing)]);
    let root = std::env::temp_dir().join(format!("lyon-ctr07-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let xdg = root.join("xdg");
    let data = root.join("data");
    let dir = xdg.join("lyon-rust");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(&data)?;
    let config = serde_json::json!({
        "profiles": {
            "alpha": {"base_url": base.clone(), "model": "model-a", "no_proxy": true},
            "beta": {"base_url": base.clone(), "model": "model-b", "no_proxy": true},
        }
    });
    std::fs::write(dir.join("profiles.json"), serde_json::to_vec(&config)?)?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "tests::ctr07_probe_output_child", "--nocapture"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("XDG_DATA_HOME", &data)
        .env("APPDATA", &xdg)
        .env("LOCALAPPDATA", &data)
        .env("LYON_CTR07_PROBE_BASE", &base)
        .env_remove("LYON_API")
        .output()?;
    assert!(
        output.status.success(),
        "child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    handle.join().expect("loopback server thread");
    let mut seen = Vec::new();
    while let Ok(request) = requests.try_recv() {
        seen.push(request);
    }
    assert_eq!(seen.len(), 2, "one model-list request per configured profile");
    assert!(
        seen.iter().all(|request| request.starts_with("GET ") && request.contains("/models")),
        "{seen:?}"
    );
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn ctr07_probe_output_child() {
    if std::env::var_os("LYON_CTR07_PROBE_BASE").is_none() {
        return;
    }
    let results = runtime()
        .expect("runtime")
        .block_on(profiles::probe_profiles())
        .expect("probe profiles");
    let names: Vec<&str> = results.iter().map(|result| result.profile.as_str()).collect();
    assert_eq!(names, ["alpha", "beta"]);
    assert!(
        results.iter().all(|result| result.status == profiles::ProbeStatus::Ok),
        "{:?}",
        results.iter().map(|result| result.line()).collect::<Vec<_>>()
    );

    let json = probe_output(&results, Output::Json);
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap_or_else(|error| {
        panic!(
            "--output-format json must be one valid JSON document with multiple profiles: {error}: {json:?}"
        )
    });
    let rows = parsed.as_array().unwrap_or_else(|| {
        panic!("--output-format json must print one JSON array: {json}")
    });
    assert_eq!(
        rows.iter().map(|row| row["profile"].as_str().unwrap()).collect::<Vec<_>>(),
        ["alpha", "beta"]
    );
    assert!(rows.iter().all(|row| row["status"] == "ok"), "{rows:?}");

    let stream = probe_output(&results, Output::StreamJson);
    let stream_rows: Vec<serde_json::Value> = stream
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON object per stream-json line"))
        .collect();
    assert_eq!(stream_rows.len(), 2);
    assert!(stream_rows.iter().all(serde_json::Value::is_object));

    let text = probe_output(&results, Output::Text);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("alpha\tmodel-a\t"), "{:?}", lines[0]);
    assert!(lines[1].starts_with("beta\tmodel-b\t"), "{:?}", lines[1]);
}

/// Serves one connection per reply, in order, and returns every request it read.
fn serve(
    replies: Vec<(&'static str, Vec<u8>)>,
) -> (
    String,
    std::sync::mpsc::Receiver<String>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        for (status, body) in replies {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8];
            while !request.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    return;
                }
                request.push(byte[0]);
            }
            let length: usize = String::from_utf8_lossy(&request)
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
            request.extend_from_slice(&data);
            let _ = tx.send(String::from_utf8(request).unwrap());
            let _ = write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(&body);
        }
    });
    (base, rx, handle)
}

fn recovered() -> Vec<u8> {
    let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":"recovered"},"finish_reason":"stop"}]});
    format!("data: {delta}\r\n\r\ndata: [DONE]\n\n").into_bytes()
}

fn print_chat(base: &str, tag: &str) -> Result<(tokio::runtime::Runtime, Chat, std::path::PathBuf)> {
    let root = std::env::temp_dir().join(format!("lyon-fallback-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&root)?;
    let (rt, chat) = commands::fixture_chat(&root, &root.join("sessions.db"), base)?;
    let chat = Chat {
        engine: chat.engine.cancellable_job(),
        ..chat
    };
    Ok((rt, chat, root))
}

#[test]
fn print_vision_never_inherits_execution_fallbacks() -> Result<()> {
    use vision::Status;
    let base = "https://example.org/v1";
    let mut primary = model::Model::new(base, None, "main")?;
    primary.profile = Some("local".into());
    let mut backup = primary.clone();
    backup.name = "backup".into();
    let chain = [backup];
    let cached = |_model: &model::Model| Status::Mismatch;
    assert!(fallback_vision(&primary, &chain, None, cached).is_none());
    let options = Verification {
        vision: None,
        review: Some(primary.clone()),
        quality: String::new(),
        verify: String::new(),
    };
    assert!(fallback_vision(&primary, &chain, Some(&options), |_| Status::Verified).is_none());
    let explicit = Verification {
        vision: Some(primary.clone()),
        review: Some(primary.clone()),
        quality: String::new(),
        verify: String::new(),
    };
    assert!(fallback_vision(&primary, &chain, Some(&explicit), |_| Status::Verified).is_none());
    Ok(())
}

/// FS-P2-G3-C05.1: a model switch mid-run keeps the tokens the previous model
/// already spent; the rebuilt engine continues the run's total instead of
/// starting over at zero (which silently dropped the usage of the first model).
#[test]
fn fs_p2_g3_c05_1_fallback_preserves_usage() -> Result<()> {
    let used = |completion: u64| {
        let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":"first part"},"finish_reason":"stop"}]});
        let usage = serde_json::json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":completion,"total_tokens":11 + completion}});
        format!("data: {delta}\r\n\r\ndata: {usage}\r\n\r\ndata: [DONE]\r\n\r\n").into_bytes()
    };
    let (base, requests, handle) = serve(vec![("200 OK", used(4)), ("200 OK", used(6))]);
    let (rt, chat, root) = print_chat(&base, "usage-carry")?;
    let before = rt.block_on(chat.engine.usage());
    assert_eq!(before, model::Usage::default());
    let (_, text) = rt.block_on(ask(&chat, "count tokens".into(), None, false))?;
    assert_eq!(text, "first part");
    let spent = rt.block_on(chat.engine.usage());
    assert_eq!((spent.prompt, spent.completion), (11, 4), "the first model reports its usage");

    // The fallback takes over the session the way `ask_with_fallback` switches it.
    let fallback = model::Model::new(&base, None, "backup")?;
    let switched = rt.block_on(switched(&chat, fallback, None))?;
    assert_eq!(rt.block_on(switched.engine.usage()), spent, "usage must survive the switch");
    assert_eq!(switched.engine.model_name(), "backup");
    // And the next model's spend adds to it rather than replacing it.
    let (_, text) = rt.block_on(ask(&switched, "count more".into(), None, false))?;
    assert_eq!(text, "first part");
    let total = rt.block_on(switched.engine.usage());
    assert_eq!((total.prompt, total.completion), (22, 10), "{total:?}");

    let first = requests.recv().unwrap();
    let second = requests.recv().unwrap();
    assert!(first.contains(r#""model":"fixture""#), "{first}");
    assert!(second.contains(r#""model":"backup""#), "{second}");
    assert!(second.contains(r#""stream_options":{"include_usage":true}"#), "{second}");
    assert!(requests.try_recv().is_err(), "no third request");
    drop((switched, chat, rt));
    std::fs::remove_dir_all(&root)?;
    handle.join().unwrap();
    Ok(())
}

#[test]
fn fs_p2_g3_c05_2_asks_ignores_historical_duplicate() {
    use serde_json::json;
    let user = |content: serde_json::Value| json!({"role":"user", "content":content});
    // An earlier turn asked the same short thing; the active turn is different.
    let history = [
        user(json!("fix")),
        json!({"role":"assistant","content":"done"}),
        user(json!("now refactor the parser")),
    ];
    assert!(!asks(&history, "fix"), "the historical duplicate must not count");
    assert!(asks(&history, "now refactor the parser"), "the latest prompt counts");
    // The same with the latest request stored as content parts, in either order.
    let parts = [
        user(json!([{"type":"text","text":"fix"}])),
        json!({"role":"assistant","content":"done"}),
        user(json!([{"type":"text","text":"now refactor the parser"}])),
    ];
    assert!(!asks(&parts, "fix"));
    assert!(asks(&parts, "now refactor the parser"));
    // Only the last user message is active even when no assistant message follows it.
    assert!(!asks(&[user(json!("a")), user(json!("b"))], "a"));
    assert!(asks(&[user(json!("a")), user(json!("b"))], "b"));
    // A trailing non-user message (a stored notice) does not hide the active prompt.
    assert!(asks(&[user(json!("fix")), json!({"role":"system","content":"note"})], "fix"));
    // No user message at all: nothing is asked.
    assert!(!asks(&[json!({"role":"assistant","content":"fix"})], "fix"));
    // Persisted synthetic user messages (steering/notices) are not genuine requests.
    let synthetic = |content: serde_json::Value| {
        json!({"role":"user", "content":content, "lyon_user_turn":false})
    };
    assert!(!asks(&[synthetic(json!("fix"))], "fix"));
    assert!(!asks(
        &[
            user(json!("fix")),
            json!({"role":"assistant","content":"done"}),
            synthetic(json!("fix")),
        ],
        "fix"
    ));
    assert!(asks(
        &[user(json!("fix")), synthetic(json!("a stored notice"))],
        "fix"
    ));
}

#[test]
fn fallback_matches_only_the_stored_prompt_and_attachment_markers() {
    use serde_json::json;
    let user = |content: serde_json::Value| json!({"role":"user", "content":content});
    for text in ["fix it", "fix\nmore", "fix\n\n[image: x]\nmore", "fix\n\n[other: x]"] {
        assert!(!asks(&[user(json!(text))], "fix"));
    }
    assert!(!asks(&[json!({"role":"assistant","content":"fix"})], "fix"));
    assert!(asks(&[user(json!("fix"))], "fix"));
    let stored = "<lyon-notes>\nold\n</lyon-notes>\n\nfix\n\n[image: x]\n[attached: y]\n";
    assert!(asks(&[user(json!([{"type":"text","text":stored}]))], "fix"));
}

#[test]
fn print_turn_moves_to_the_fallback_model_on_a_quota_error() -> Result<()> {
    let (base, requests, handle) = serve(vec![
        (
            "503 Service Unavailable",
            br#"{"error":{"message":"The quota pool for this model is used up","code":"quota_pool_exhausted"}}"#.to_vec(),
        ),
        ("200 OK", recovered()),
    ]);
    let (rt, chat, root) = print_chat(&base, "quota")?;
    let mut fallback = model::Model::new(&base, None, "backup")?;
    fallback.effort = crate::Effort::High;
    let (id, text) = rt.block_on(ask_with_fallback(
        &chat,
        "summarize the repo".into(),
        None,
        vec![fallback],
        None,
        false,
        false,
    ))?;
    assert_eq!(text, "recovered");
    let first = requests.recv().unwrap();
    let second = requests.recv().unwrap();
    assert!(first.contains(r#""model":"fixture""#), "{first}");
    assert!(
        second.contains(r#""model":"backup""#) && second.contains("继续完成上一条任务"),
        "the fallback is asked to finish the stored request: {second}"
    );
    assert!(second.contains(r#""reasoning_effort":"high""#), "fallback keeps its configured effort: {second}");
    let budget = chat.store.load_turn_budget(&id)?.expect("shared fallback budget");
    assert_eq!((budget.requests, budget.state.as_str()), (2, "settled"), "terminal refund must not reset fallback accounting");
    assert!(requests.try_recv().is_err(), "no third request");
    let messages = rt.block_on(chat.store.load(&id))?;
    assert!(asks(&messages, "summarize the repo"));
    assert!(!asks(&messages, "nothing here"));
    drop((chat, rt));
    std::fs::remove_dir_all(&root)?;
    handle.join().unwrap();
    Ok(())
}

#[test]
fn continued_refuses_uncommitted_tool_calls_and_active_budget() -> Result<()> {
    use serde_json::json;
    let (base, _requests, _handle) = serve(vec![]);
    let (rt, mut chat, root) = print_chat(&base, "continued")?;
    let id = rt.block_on(chat.store.create("continued-check"))?;
    chat.id = Some(id.clone());
    assert_eq!(rt.block_on(continued(&chat, "summarize"))?, "summarize");
    rt.block_on(chat.store.append(&id, 0, &[json!({"role":"user","content":"summarize"})]))?;
    let prompt = rt.block_on(continued(&chat, "summarize"))?;
    assert!(prompt.contains("继续完成上一条任务"), "{prompt}");
    rt.block_on(chat.store.append(&id, 1, &[json!({
        "role":"assistant","content":"","tool_calls":[{"id":"call-1","type":"function","function":{"name":"read_file","arguments":"{}"}}]
    })]))?;
    let error = rt.block_on(continued(&chat, "summarize")).unwrap_err().to_string();
    assert!(error.contains("尚未完成提交"), "{error}");

    let active = rt.block_on(chat.store.create("continued-budget"))?;
    rt.block_on(chat.store.append(&active, 0, &[json!({"role":"user","content":"finish"})]))?;
    chat.store.save_turn_budget(&active, 1, "reserved", 1, 10, 10, 10, 100)?;
    chat.id = Some(active);
    let error = rt.block_on(continued(&chat, "finish")).unwrap_err().to_string();
    assert!(error.contains("尚未完成提交"), "{error}");
    drop((chat, rt));
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

/// A checkpointed tool exchange followed by an interruption left the request open: the
/// intermediate assistant record proposed tools, it did not answer the user, so the
/// fallback must continue the work instead of resubmitting the original prompt.
#[test]
fn continued_continues_after_a_checkpointed_tool_exchange_and_interruption() -> Result<()> {
    use serde_json::json;
    let (base, _requests, _handle) = serve(vec![]);
    let (rt, mut chat, root) = print_chat(&base, "tool-continued")?;
    let id = rt.block_on(chat.store.create("tool-exchange"))?;
    chat.id = Some(id.clone());
    rt.block_on(chat.store.append(&id, 0, &[json!({"role":"user","content":"refactor the parser"})]))?;
    rt.block_on(chat.store.append(&id, 1, &[json!({
        "role":"assistant",
        "content":"",
        "tool_calls":[{"id":"call-1","type":"function","function":{"name":"read_file","arguments":"{}"}}]
    })]))?;
    rt.block_on(chat.store.append(&id, 2, &[json!({"role":"tool","tool_call_id":"call-1","content":"fn main() {}"})]))?;
    rt.block_on(chat.store.append(&id, 3, &[json!({
        "role":"assistant","content":"工具执行后回合中止。","lyon_interruption":"cancelled"
    })]))?;
    let prompt = rt.block_on(continued(&chat, "refactor the parser"))?;
    assert!(prompt.contains("继续完成上一条任务"), "the interrupted tool turn is unfinished: {prompt}");
    rt.block_on(chat.store.append(&id, 4, &[json!({"role":"assistant","content":"done"})]))?;
    assert_eq!(rt.block_on(continued(&chat, "refactor the parser"))?, "refactor the parser");
    drop((chat, rt));
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn print_turn_keeps_a_request_error_for_the_main_model() -> Result<()> {
    let (base, requests, handle) = serve(vec![(
        "400 Bad Request",
        br#"{"error":{"message":"Invalid schema for function 'lookup': insufficient parameters","code":"invalid_request_error"}}"#.to_vec(),
    )]);
    let (rt, chat, root) = print_chat(&base, "schema")?;
    let fallback = model::Model::new(&base, None, "backup")?;
    let error = rt
        .block_on(ask_with_fallback(
            &chat,
            "summarize the repo".into(),
            None,
            vec![fallback],
            None,
            false,
            false,
        ))
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.starts_with("model HTTP 400: Invalid schema for function 'lookup'"),
        "{error}"
    );
    assert!(requests.recv().unwrap().contains(r#""model":"fixture""#));
    assert!(requests.try_recv().is_err(), "no fallback request for a 400");
    drop((chat, rt));
    std::fs::remove_dir_all(&root)?;
    handle.join().unwrap();
    Ok(())
}

/// A piped `-p --output-format text` turn prints the confirmed final answer only:
/// the deltas a terminal would stream are held back, so a response whose completion
/// withdraws the output (deltas, then `response.completed` with `output: []`) leaves
/// the pipe empty instead of leaking the unconfirmed text — the compare-24 candidate
/// leak. Both cases run exactly once, against a real loopback server.
#[cfg(unix)]
#[test]
fn piped_text_prints_the_confirmed_answer_only() -> Result<()> {
    const UNCONFIRMED: &str = "LYON_UNCONFIRMED_DELTA";
    const ANSWER: &str = "LYON_CONFIRMED_FINAL";

    /// The Responses SSE bytes for one text answer: the streamed delta, then a
    /// completion whose output either confirms the message or is empty.
    fn stream(text: &str, confirm: bool) -> Vec<u8> {
        use serde_json::json;
        let part = json!({"type":"output_text","text":text,"annotations":[]});
        let message = json!({"id":"m","type":"message","role":"assistant",
            "status":"completed","content":[part]});
        let output = if confirm { json!([message]) } else { json!([]) };
        let events = [
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"id":"m","type":"message","role":"assistant",
                    "status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,
                "content_index":0,"delta":text}),
            json!({"type":"response.completed","response":
                {"id":"r","status":"completed","output":output}}),
        ];
        events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>().into_bytes()
    }

    /// Runs `f` with the process stdout attached to a fresh pipe, and returns its
    /// result plus the bytes written to that pipe. The suite runs in parallel, so a
    /// line another test writes to raw stdout may land here too; assertions use
    /// unique markers rather than exact bytes.
    fn piped<T>(f: impl FnOnce() -> T) -> (T, Vec<u8>) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
        let saved = unsafe { libc::dup(1) };
        assert!(saved >= 0, "dup: {}", io::Error::last_os_error());
        io::stdout().flush().expect("flush before capture");
        assert_eq!(unsafe { libc::dup2(fds[1], 1) }, 1, "redirect stdout");
        let result = f();
        let _ = io::stdout().flush();
        assert_eq!(unsafe { libc::dup2(saved, 1) }, 1, "restore stdout");
        unsafe { libc::close(saved) };
        unsafe { libc::close(fds[1]) };
        // Every byte this run wrote is already in the buffer; the drain is
        // non-blocking so a process spawned elsewhere during the window, holding
        // the write end, cannot hang the read.
        unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) };
        let mut captured = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut quiet = 0;
        while quiet < 5 {
            let read =
                unsafe { libc::read(fds[0], chunk.as_mut_ptr().cast(), chunk.len()) };
            if read > 0 {
                captured.extend_from_slice(&chunk[..read as usize]);
                quiet = 0;
            } else {
                quiet += 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        unsafe { libc::close(fds[0]) };
        (result, captured)
    }

    /// One piped Text turn per payload: the loopback server, the Responses-API
    /// fixture chat, and the stdout the turn wrote, with exactly one request.
    fn turn(payload: Vec<u8>, tag: &'static str) -> (Result<(String, String)>, Vec<u8>) {
        let (base, requests, handle) = serve(vec![("200 OK", payload)]);
        let (rt, chat, root) = print_chat(&base, tag).expect("fixture chat");
        let mut responses = chat.settings.model.clone();
        responses.set_api(model::Api::Responses).expect("responses api");
        let engine = chat
            .settings
            .engine_for(responses.clone(), &chat.store)
            .expect("responses engine")
            .cancellable_job();
        let mut chat = Chat { engine, ..chat };
        chat.settings.model = responses;
        let (answer, stdout) = piped(|| {
            rt.block_on(ask_turn(
                &chat,
                "reply exactly".into(),
                Some(Output::Text),
                false,
                &mut None,
                &mut ToolCounts::default(),
            ))
        });
        drop((chat, rt));
        handle.join().expect("loopback server thread");
        let request = requests.recv().expect("one request per turn");
        assert!(
            request.starts_with("POST /v1/responses "),
            "the turn did not use the Responses endpoint: {request}"
        );
        assert!(requests.try_recv().is_err(), "exactly one request per turn");
        let _ = std::fs::remove_dir_all(&root);
        (answer, stdout)
    }

    let leaked = |stdout: &[u8], marker: &str| {
        stdout.windows(marker.len()).any(|window| window == marker.as_bytes())
    };

    // Unconfirmed: the delta streams, but the completion carries no output, so
    // the turn fails and the pipe must not carry the delta the model withdrew.
    let (answer, stdout) = turn(stream(UNCONFIRMED, false), "unconfirmed-text");
    let error = answer.expect_err("the unconfirmed turn fails").to_string();
    assert!(error.contains("unconfirmed response text"), "{error}");
    assert!(
        !leaked(&stdout, UNCONFIRMED),
        "the unconfirmed delta leaked to the pipe: {:?}",
        String::from_utf8_lossy(&stdout)
    );

    // Confirmed: the pipe carries the final answer the turn resolved to.
    let (answer, stdout) = turn(stream(ANSWER, true), "confirmed-text");
    let (_, text) = answer.expect("the confirmed turn succeeds");
    assert_eq!(text, ANSWER);
    assert!(
        leaked(&stdout, ANSWER),
        "the confirmed final answer is missing from the pipe: {:?}",
        String::from_utf8_lossy(&stdout)
    );
    Ok(())
}

#[test]
fn yolo_is_visible_and_keeps_plan_read_only() {
    let help = Args::try_parse_from(["Lyon", "--help"]).err().unwrap().to_string();
    assert!(help.contains("--yolo") && help.contains("仅本进程") && help.contains("不关闭沙箱"));
    let parse = |flag| Args::try_parse_from(["Lyon", flag, "--mode", "plan"]).unwrap();
    let overlay = permission_cli(&parse("--yolo"));
    assert_eq!(overlay, permission_cli(&parse("--dangerously-skip-permissions")));
    assert_eq!(overlay.sandbox, None);
    let policy = permissions::Permissions::default().apply(&overlay);
    assert_eq!(policy.mode, permissions::Mode::Plan);
    assert_eq!(policy.effective_sandbox(), sandbox::SandboxPolicy::ReadOnly);
    let opts = Verification::resolve(None, None, "standard".into(), "auto".into(), true).unwrap();
    let info = runtime_json(None, &opts, policy, Execution::Plan, vision::Status::Unknown, Origin::default());
    assert_eq!(info["permissions"]["read"], "allow");
    for tool in ["shell", "write", "web", "mcp"] {
        assert_eq!(info["permissions"][tool], "deny");
    }
}

#[test]
fn runtime_info_reports_configuration_not_secrets_or_assumed_vision() -> Result<()> {
    let args = Args::try_parse_from(["Lyon", "--runtime-info", "--output-format", "json"])?;
    assert!(args.runtime_info && args.output_format == Output::Json);
    assert_eq!((&*args.quality, &*args.verify), ("standard", "auto"));
    let options = Verification::resolve(None, None, args.quality, args.verify, true)?;
    let model = model::Model::without_proxy("https://example.org/private", Some("fixture-value".into()), "vision-pro")?;
    let info = runtime_json(Some(&model), &options, permissions::Permissions::default(), Execution::Auto, vision::Status::Unknown, Origin::default());
    assert_eq!(info["model"], "vision-pro");
    assert_eq!(info["capabilities"]["context_window"], 128_000);
    assert_eq!(info["capabilities"]["supports_vision"], false);
    assert_eq!(info["runtime"], "lyon-rust");
    assert_eq!(info["executor"], env!("CARGO_PKG_NAME"));
    assert_eq!(info["api"], "chat");
    assert_eq!(info["protocol"], info["api"]);
    assert_eq!(info["vision_verified"], false);
    assert_eq!(info["vision_tested"], false);
    assert!(!info.to_string().contains("example.org"));
    assert!(!info.to_string().contains("fixture-value"));
    Ok(())
}

#[test]
fn runtime_info_distinguishes_read_only_shell_from_plan() -> Result<()> {
    let options = Verification::resolve(None, None, "standard".into(), "auto".into(), true)?;
    let policy = permissions::Permissions {
        write: permissions::Level::Allow,
        shell: permissions::Level::Allow,
        ..permissions::Permissions::default()
    };
    let report = |policy, execution| {
        runtime_json(None, &options, policy, execution, vision::Status::Unknown, Origin::default())
    };
    let info = report(policy, Execution::Auto);
    assert_eq!(info.get("protocol"), Some(&serde_json::Value::Null));
    assert_eq!(info["permissions"]["write"], "allow");

    let read_only = permissions::Permissions {
        sandbox: sandbox::SandboxPolicy::ReadOnly,
        ..policy
    };
    let info = report(read_only, Execution::Auto);
    assert_eq!(info["sandbox"], "read-only");
    assert_eq!(info["permissions"]["write"], "deny");
    assert_eq!(info["permissions"]["shell"], "allow");

    let off = permissions::Permissions { sandbox: sandbox::SandboxPolicy::Off, ..policy };
    let info = report(off, Execution::Auto);
    assert_eq!(info["sandbox"], "off");
    assert_eq!(info["sandbox_backend"], "off");
    assert_eq!(info["sandbox_assurance"], "DISABLED");

    let info = report(off, Execution::Plan);
    assert_eq!(info["sandbox"], "read-only");
    let backend = sandbox::SandboxPolicy::ReadOnly.backend();
    assert_eq!(info["sandbox_backend"], backend);
    assert_eq!(info["sandbox_assurance"], if backend == "unavailable" { "UNAVAILABLE" } else { "PARTIAL" });
    assert_eq!(info["permissions"]["write"], "deny");
    assert_eq!(info["permissions"]["shell"], "deny");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn readonly_report_uses_effective_network_denial() -> Result<()> {
    let marker = "LYON_TEST_READONLY_NETWORK_CHILD";
    if std::env::var_os(marker).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::readonly_report_uses_effective_network_denial"])
            .env("LYON_SHELL_NETWORK", "allow")
            .env(marker, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return Ok(());
    }
    assert_eq!(sandbox::SandboxPolicy::network_policy(), "allow");
    let options = Verification::resolve(None, None, "standard".into(), "auto".into(), true)?;
    let read_only = permissions::Permissions {
        sandbox: sandbox::SandboxPolicy::ReadOnly,
        ..permissions::Permissions::default()
    };
    let report = execution_report(read_only, std::path::Path::new("/"), Execution::Auto, Origin::default());
    assert_eq!(report["network"], "deny");
    let info = runtime_json(None, &options, read_only, Execution::Auto, vision::Status::Unknown, Origin::default());
    assert_eq!(info["shell_network_policy"], "deny");
    assert_eq!(info["execution_report"]["network"], "deny");
    let off = permissions::Permissions {
        sandbox: sandbox::SandboxPolicy::Off,
        ..permissions::Permissions::default()
    };
    assert_eq!(
        execution_report(off, std::path::Path::new("/"), Execution::Auto, Origin::default())["network"],
        "allow"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn child_no_new_privs_follows_the_parent_the_backend_and_the_network_policy() {
    use sandbox::SandboxPolicy;
    // `sandbox: off` with the network denied still forces it: the seccomp filter needs it.
    assert_eq!(child_no_new_privs(Some(false), "off", "deny"), (Some(true), vec!["network-deny"]));
    // A parent that carries it hands it to every child, sandbox or not.
    assert_eq!(child_no_new_privs(Some(true), "off", "default"), (Some(true), vec!["inherited"]));
    assert_eq!(child_no_new_privs(Some(false), "landlock", "default"), (Some(true), vec!["landlock"]));
    assert_eq!(
        child_no_new_privs(Some(true), "landlock", "deny"),
        (Some(true), vec!["inherited", "landlock", "network-deny"])
    );
    // Nothing forces it under `off`: sudo is not Lyon's to allow or refuse.
    assert_eq!(child_no_new_privs(Some(false), "off", "default"), (Some(false), vec![]));
    assert_eq!(child_no_new_privs(Some(false), "off", "allow"), (Some(false), vec![]));
    // Bubblewrap decides for its own children, and an unreadable parent flag is not a `false`.
    assert_eq!(child_no_new_privs(Some(false), "bwrap", "default"), (None, vec![]));
    assert_eq!(child_no_new_privs(None, "off", "default"), (None, vec![]));
    assert_eq!(child_no_new_privs(None, "bwrap", "deny"), (Some(true), vec!["network-deny"]));
    // The report says of this process what these say.
    let off = permissions::Permissions { sandbox: SandboxPolicy::Off, ..permissions::Permissions::default() };
    let report = execution_report(off, std::path::Path::new("/"), Execution::Auto, Origin::default());
    let (child, sources) = child_no_new_privs(parent_no_new_privs(), "off", SandboxPolicy::network_policy());
    assert_eq!(report["process"]["child_no_new_privs"], serde_json::json!(child));
    assert_eq!(report["process"]["child_no_new_privs_sources"], serde_json::json!(sources));
    assert_eq!(report["process"]["parent_no_new_privs"], serde_json::json!(parent_no_new_privs()));
}

#[cfg(target_os = "linux")]
#[test]
fn report_reads_this_process_privileges() {
    // SAFETY: PR_GET_NO_NEW_PRIVS only reads the flag of this process.
    let flag = unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0usize, 0usize, 0usize, 0usize) };
    assert_eq!(parent_no_new_privs(), Some(flag == 1), "/proc/self/status and prctl agree");
    assert_eq!(parse_no_new_privs("Name:\tlyon\nNoNewPrivs:\t1\n"), Some(true));
    assert_eq!(parse_no_new_privs("NoNewPrivs:\t0\n"), Some(false));
    assert_eq!(parse_no_new_privs("Name:\tlyon\n"), None);
    let report = execution_report(permissions::Permissions::default(), std::path::Path::new("/"), Execution::Auto, Origin::default());
    // SAFETY: getuid and geteuid only read the credentials of this process.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    assert_eq!(report["process"]["uid"], uid as u64);
    assert_eq!(report["process"]["euid"], euid as u64);
    assert_eq!(report["process"]["root"], euid == 0);
    assert_eq!(report["process"]["parent_no_new_privs"], flag == 1);
    // Nothing is claimed about administrator privileges beyond these facts.
    assert!(report.get("landlock_no_new_privs").is_none());
    assert_eq!(report["process"].as_object().map(|o| o.len()), Some(6));
}

#[test]
fn sources_name_the_layer_that_set_each_default() -> Result<()> {
    // `sources` reads the global layer from the configuration root, so a developer machine
    // with `~/.config/lyon-rust/permissions.json` would name `global` where nothing is set.
    // Rerun the assertions in a child whose configuration root is an empty temporary dir.
    let root = std::env::temp_dir().join(format!("lyon-sources-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = root.join("config");
    std::fs::create_dir_all(&config)?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "tests::sources_name_the_layer_that_set_each_default_child"])
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config)
        .env("LYON_SOURCES_ISOLATED", &root)
        .output()?;
    std::fs::remove_dir_all(&root)?;
    assert!(
        output.status.success(),
        "child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn sources_name_the_layer_that_set_each_default_child() -> Result<()> {
    let Some(isolated) = std::env::var_os("LYON_SOURCES_ISOLATED") else { return Ok(()) };
    let root = std::path::PathBuf::from(isolated).join("workspace");
    use permissions::{Change, Level, Permissions};
    std::fs::create_dir_all(root.join(".lyon"))?;
    std::fs::write(
        permissions::project_path(&root),
        r#"{"write":"deny","web":"allow","sandbox":"read-only"}"#,
    )?;
    let cli = Change { shell: Some(Level::Allow), ..Change::default() };
    // Only the files and the command line: what the command line sets is `cli`, what no
    // file sets is the default, and an untrusted project counts only where it tightens.
    let shown = displayed_policy(permissions::load(&root, &cli)?, Execution::Auto);
    let defaults = sources(shown, &root, Execution::Auto, &Origin { cli, session: None });
    assert_eq!(defaults.get(Field::Shell), "cli");
    assert_eq!(defaults.get(Field::Read), "builtin");
    assert_eq!(defaults.get(Field::Write), "read-only-sandbox");
    assert_eq!(defaults.get(Field::Web), "builtin");
    assert_eq!(defaults.get(Field::Sandbox), "project");
    assert_eq!(defaults.get(Field::Mode), "builtin");
    // Plan mode decides everything it denies, whatever the files and the command line say.
    let plan = displayed_policy(permissions::load(&root, &cli)?, Execution::Plan);
    let planned = sources(plan, &root, Execution::Plan, &Origin { cli, session: None });
    for field in [Field::Shell, Field::Web, Field::Mcp, Field::Write, Field::Sandbox] {
        assert_eq!(planned.get(field), "plan-mode", "{field:?}");
    }
    // Accept-edits is named only where it is what allows the write.
    std::fs::remove_file(permissions::project_path(&root))?;
    let auto = displayed_policy(Permissions::default(), Execution::AcceptEdits);
    let origin = Origin::default();
    assert_eq!(sources(auto, &root, Execution::AcceptEdits, &origin).get(Field::Write), "accept-edits");
    assert_eq!(sources(auto, &root, Execution::Auto, &origin).get(Field::Write), "unknown");
    // A session that replaced the policy is named for what it changed, and nothing else.
    let session = Permissions { write: Level::Allow, web: Level::Allow, sandbox: sandbox::SandboxPolicy::Off, ..Permissions::default() };
    let origin = Origin { cli, session: Some("full-access") };
    let sources = sources(session, &root, Execution::Auto, &origin);
    assert_eq!(sources.get(Field::Write), "session");
    assert_eq!(sources.get(Field::Web), "session");
    assert_eq!(sources.get(Field::Sandbox), "session");
    assert_eq!(sources.get(Field::Shell), "session");
    assert_eq!(sources.get(Field::Read), "builtin");
    // The report carries the sources next to the levels they explain.
    let report = execution_report(session, &root, Execution::Auto, origin);
    assert_eq!(report["sources"]["sandbox"], "session");
    assert_eq!(report["session_preset"], "full-access");
    assert_eq!(report["approval_defaults"]["write"]["source"], "session");
    assert_eq!(report["approval_defaults"]["write"]["interactive_source"], "session");
    assert_eq!(report["approval_defaults"]["read"]["source"], "builtin");
    assert_eq!(report["approval_defaults"]["shell"]["policy"], "ask");
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn permission_flags_fold_into_the_cli_overlay() {
    let empty = Args::try_parse_from(["Lyon"]).unwrap();
    assert_eq!(empty.compact_bytes, None);
    assert_eq!(Args::try_parse_from(["Lyon", "--compact-bytes=262144"]).unwrap().compact_bytes, Some(262144));
    assert_eq!(Args::try_parse_from(["Lyon", "--compact-bytes=0"]).unwrap().compact_bytes, Some(0));
    assert!(permission_cli(&empty).is_empty());
    let args =
        Args::try_parse_from(["Lyon", "--allow-web", "--mode", "plan", "--effort", "low"])
            .unwrap();
    assert_eq!(
        permission_cli(&args),
        permissions::Change {
            mode: Some(permissions::Mode::Plan),
            read: Some(permissions::Level::Allow),
            web: Some(permissions::Level::Allow),
            ..permissions::Change::default()
        }
    );
    // Each `--allow-*` but `--allow-read` is documented to include reading.
    let args = Args::try_parse_from(["Lyon", "--allow-shell"]).unwrap();
    assert_eq!(
        permission_cli(&args),
        permissions::Change {
            read: Some(permissions::Level::Allow),
            shell: Some(permissions::Level::Allow),
            ..permissions::Change::default()
        }
    );
    let args = Args::try_parse_from([
        "Lyon",
        "--dangerously-skip-permissions",
        "--mode",
        "accept-edits",
    ])
    .unwrap();
    assert_eq!(
        permission_cli(&args),
        permissions::Change {
            mode: None,
            read: Some(permissions::Level::Allow),
            write: Some(permissions::Level::Allow),
            shell: Some(permissions::Level::Allow),
            web: Some(permissions::Level::Allow),
            mcp: Some(permissions::Level::Allow),
            sandbox: None,
        }
    );
}

#[test]
fn effort_flag_is_optional_and_overrides_the_model() -> Result<()> {
    let args = Args::try_parse_from(["Lyon"]).unwrap();
    assert_eq!(args.effort, None, "no flag keeps the model's own effort");
    let model = model::Model::new("http://127.0.0.1:1", None, "fixture")?;
    let mut resolved = model.clone();
    resolved.effort = Effort::High;
    assert_eq!((model.effort, model.explicit_off), (Effort::None, false));
    resolved.apply_effort(args.effort);
    assert_eq!(resolved.effort, Effort::High);
    let args = Args::try_parse_from(["Lyon", "--effort", "max"]).unwrap();
    assert_eq!(args.effort, Some(Effort::Max));
    resolved.apply_effort(args.effort);
    assert_eq!(resolved.effort, Effort::Max);
    assert!(
        Args::try_parse_from(["Lyon", "--effort", "HIGH"]).is_err(),
        "the flag reads the level like /effort does"
    );
    Ok(())
}

#[test]
fn connect_takes_the_effort_of_the_new_model() -> Result<()> {
    let root = std::env::temp_dir().join(format!("lyon-connect-effort-{}", std::process::id()));
    std::fs::create_dir_all(&root)?;
    let (rt, mut chat) =
        commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
    chat.settings.effort = Effort::Max;
    let mut model = model::Model::new("http://127.0.0.1:1", None, "gpt-5")?;
    model.profile = Some("gpt".into());
    model.effort = Effort::High;
    assert_eq!(
        connect(&mut chat, model)?,
        crate::t!("已选择 gpt-5，下次发送时使用。")
    );
    assert_eq!(chat.settings.effort, Effort::High);
    assert_eq!(chat.settings.model.profile.as_deref(), Some("gpt"));
    assert_eq!(chat.engine.model().name, "gpt-5");
    assert!(idle_label(Some(&chat)).contains("gpt-5 · high"));
    connect(&mut chat, model::Model::new("http://127.0.0.1:1", None, "gpt-4o")?)?;
    let status = idle_label(Some(&chat));
    assert!(status.contains("gpt-4o") && !status.contains(" · none · "), "{status}");
    let mut plain = model::Model::new("http://127.0.0.1:1", None, "fixture")?;
    plain.effort = Effort::None;
    connect(&mut chat, plain)?;
    assert_eq!(
        chat.settings.effort,
        Effort::None,
        "switching back re-derives the effort as well"
    );
    drop((chat, rt));
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn batch_binds_target_policy_before_cli_overrides() -> Result<()> {
    use permissions::Level;
    let root = std::env::temp_dir().join(format!("lyon-batch-policy-{}", std::process::id()));
    let path = root.join("1");
    std::fs::create_dir_all(path.join(".lyon"))?;
    std::fs::write(
        path.join(".lyon/permissions.json"),
        r#"{"sandbox":"read-only","write":"deny","shell":"allow","web":"deny"}"#,
    )?;
    let (rt, mut base) =
        commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
    base.settings.permission_cli.write = Some(Level::Allow);
    let work = Workspace {
        root: root.clone(),
        source: None,
        read: true,
        write: true,
        shell: false,
        web: false,
    };
    let task = work.bind(&base, &path)?;
    let p = task.settings.permissions;
    assert_eq!(p.sandbox, sandbox::SandboxPolicy::ReadOnly);
    assert_eq!(
        (p.write, p.shell, p.web),
        (Level::Allow, Level::Ask, Level::Deny)
    );
    assert_eq!(base.settings.permissions.write, Level::Ask);
    drop((rt, base, task));
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn splash_lists_each_class_at_its_level() -> Result<()> {
    let root = std::env::temp_dir().join(format!("lyon-splash-{}", std::process::id()));
    std::fs::create_dir_all(&root)?;
    let mut settings = Settings {
        overrides: crate::Overrides::default(),
        local: true,
        permissions: permissions::Permissions::default(),
        session_policy: false,
        permission_cli: permissions::Change::default(),
        root: root.clone(),
        execution: Execution::Auto,
        effort: Effort::None,
        thinking: true,
        tools: Some(tools::Tools::new(&root, false, false)?),
        jobs: 1,
        schedule: scheduler::Policy::fixed(1),
        compact_bytes: 0,
        agents: 2,
        files: Vec::new(),
        model: model::Model::new("http://127.0.0.1:1", None, "fixture")?,
        agent: None,
        hooks: hooks::Hooks::default(),
    };
    assert_eq!(
        permissions(&settings),
        "mode: auto · tools: read/write?/shell?/web? · agents: 2"
    );
    settings.permissions.write = permissions::Level::Allow;
    settings.permissions.shell = permissions::Level::Deny;
    assert_eq!(
        permissions(&settings),
        "mode: auto · tools: read/write/web? · agents: 2"
    );
    settings.execution = Execution::Plan;
    assert_eq!(
        permissions(&settings),
        "mode: plan · tools: read · agents: 2"
    );
    settings.execution = Execution::AcceptEdits;
    assert_eq!(
        permissions(&settings),
        "mode: accept-edits · tools: read/write/web? · agents: 2"
    );
    settings.tools = None;
    assert_eq!(permissions(&settings), "mode: accept-edits · chat only");
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn main_probe_flags_parse_only_with_their_partners() {
    let args = Args::try_parse_from(["Lyon", "--list-models", "--probe", "--output-format", "json"])
        .unwrap();
    assert!(args.list_models && args.probe && !args.vision);
    assert!(Args::try_parse_from(["Lyon", "--list-models", "--probe", "--vision"]).unwrap().vision);
    assert!(matches!(args.output_format, Output::Json));
    let args =
        Args::try_parse_from(["Lyon", "--list-models", "--output-format", "stream-json"]).unwrap();
    assert!(args.list_models && !args.probe);
    let args =
        Args::try_parse_from(["Lyon", "-p", "hi", "--fallback-model", "backup/gpt",
            "--quality", "thorough", "--verify", "visual", "--vision-model", "a/img", "--review-model", "b"]).unwrap();
    assert_eq!((&*args.quality, &*args.verify), ("thorough", "visual"));
    assert_eq!(args.vision_model.as_deref(), Some("a/img"));
    assert_eq!(args.review_model.as_deref(), Some("b"));
    assert_eq!(args.fallback_model.as_deref(), Some("backup/gpt"));
    for rejected in [
        &["--probe"][..],
        &["--list-models", "--vision"],
        &["--vision", "--probe"],
        &["--quality", "high"],
        &["--verify", "none"],
        &["--runtime-info", "-p", "hi"],
        &["--fallback-model", "backup"],
        &["--list-models", "--probe", "--output-format", "xml"],
        &["--output-format", "stream-json"],
    ] {
        assert!(
            Args::try_parse_from(std::iter::once("Lyon").chain(rejected.iter().copied()))
                .is_err(),
            "{rejected:?}"
        );
    }
}

#[test]
fn main_startup_hint_names_both_switches() {
    let none = startup_hint(&[]);
    assert!(none.contains("--list-models --probe"));
    assert!(none.contains("-m <模型>") && none.contains("--fallback-model"));
    let some = startup_hint(&[("alpha".into(), "a1".into()), ("beta".into(), "b2".into())]);
    assert!(some.starts_with("可用替代"));
    assert!(some.contains("alpha/a1, beta/b2"));
    assert!(some.contains("-m <模型>") && some.contains("--fallback-model"));
}

fn overrides(api: Option<ApiMode>, env_api: Option<ApiMode>) -> Overrides {
    Overrides {
        api,
        api_version: None,
        aws_region: None,
        env_api,
        env_version: None,
        env_region: None,
    }
}

fn protocol_model(base: &str, name: &str, api: model::Api) -> Result<model::Model> {
    model::Model::configure_with(
        base,
        Some("k-fixture".to_owned()),
        name,
        true,
        api,
        model::wire::Options::default(),
    )
}

/// R48 §2 (Erratum 1): `--api` over a profile's own pin over `LYON_API`; a profile
/// that stays auto speaks what its address and model say; `auto` re-detects over
/// every lower selector, and a model name never selects a native protocol.
#[test]
fn r48_api_selectors_follow_the_precedence_chain() -> Result<()> {
    let generic = "https://example.invalid/v1";
    // `--api` over the pin and the environment.
    let mut m = protocol_model(generic, "claude-sonnet-4-5", model::Api::Anthropic)?;
    overrides(Some(ApiMode::Gemini), Some(ApiMode::Ollama)).apply(&mut m, true)?;
    assert_eq!(m.api, model::Api::Gemini);
    // The pin over the environment.
    let mut m = protocol_model(generic, "claude-sonnet-4-5", model::Api::Anthropic)?;
    overrides(None, Some(ApiMode::Ollama)).apply(&mut m, true)?;
    assert_eq!(m.api, model::Api::Anthropic);
    // An unpinned profile: the environment over what detection decided.
    let mut m = protocol_model(generic, "gpt-5", model::Api::Responses)?;
    overrides(None, Some(ApiMode::Ollama)).apply(&mut m, false)?;
    assert_eq!(m.api, model::Api::Ollama);
    // Nothing set: the detection made at profile resolution stands.
    let mut m = protocol_model(generic, "gpt-5", model::Api::Responses)?;
    overrides(None, None).apply(&mut m, false)?;
    assert_eq!(m.api, model::Api::Responses);
    // `auto` re-detects from the address first, whatever is pinned or set.
    let mut m = protocol_model("https://api.anthropic.com/v1", "gpt-5", model::Api::Gemini)?;
    overrides(Some(ApiMode::Auto), Some(ApiMode::Ollama)).apply(&mut m, true)?;
    assert_eq!(m.api, model::Api::Anthropic);
    let mut m = protocol_model("http://127.0.0.1:11434", "gpt-5", model::Api::Chat)?;
    overrides(Some(ApiMode::Auto), None).apply(&mut m, false)?;
    assert_eq!(m.api, model::Api::Ollama);
    // Then the model family; never a native protocol by name.
    let mut m = protocol_model(generic, "gpt-5", model::Api::Anthropic)?;
    overrides(Some(ApiMode::Auto), None).apply(&mut m, true)?;
    assert_eq!(m.api, model::Api::Responses);
    let mut m = protocol_model(generic, "claude-sonnet-4-5", model::Api::Gemini)?;
    overrides(Some(ApiMode::Auto), Some(ApiMode::Anthropic)).apply(&mut m, true)?;
    assert_eq!(m.api, model::Api::Chat);
    // An explicit key keeps the ambient Bedrock-origin rule out of this check.
    let mut m = model::Model::configure_with(
        generic,
        Some("sk-test".to_string()),
        "gemini-2.5-pro",
        true,
        model::Api::Bedrock,
        model::wire::Options::default(),
    )?;
    overrides(Some(ApiMode::Auto), None).apply(&mut m, true)?;
    assert_eq!(m.api, model::Api::Chat);
    Ok(())
}

/// R48 §2: `--api-version` and `--aws-region` apply only to their protocols; the
/// ambient values fill in only what the selected protocol uses.
#[test]
fn r48_version_and_region_selectors_apply_only_to_their_protocols() -> Result<()> {
    let azure = "https://res.openai.azure.com";
    let generic = "https://example.invalid/v1";
    let bedrock = model::wire::bedrock_root("us-east-1");
    let with = |api: Option<ApiMode>,
                version: Option<&str>,
                env_version: Option<&str>,
                region: Option<&str>,
                env_region: Option<&str>| Overrides {
        api_version: version.map(str::to_owned),
        aws_region: region.map(str::to_owned),
        env_version: env_version.map(str::to_owned),
        env_region: env_region.map(str::to_owned),
        ..overrides(api, None)
    };
    // Azure: the flag over the environment, else the default resolved on the route.
    let mut m = protocol_model(azure, "gpt-4o", model::Api::Azure)?;
    with(None, Some("2025-01-01"), Some("2024-12-01"), None, None).apply(&mut m, false)?;
    assert_eq!(m.api_version().as_deref(), Some("2025-01-01"));
    let mut m = protocol_model(azure, "gpt-5", model::Api::AzureResponses)?;
    with(None, None, Some("2024-12-01"), None, None).apply(&mut m, false)?;
    assert_eq!(m.api_version().as_deref(), Some("2024-12-01"));
    let mut m = protocol_model(azure, "gpt-4o", model::Api::Azure)?;
    overrides(None, None).apply(&mut m, false)?;
    assert_eq!(m.api_version(), None);
    let mut m = protocol_model(azure, "gpt-4o", model::Api::Azure)?;
    let error = with(None, Some("2024-02-30"), None, None, None)
        .apply(&mut m, false)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "api_version must be a date like 2024-10-21, optionally -preview"
    );
    // The flag on another protocol is refused; the ambient value is ignored there.
    let mut m = protocol_model(generic, "gpt-4o", model::Api::Chat)?;
    let error = with(None, Some("2024-10-21"), None, None, None)
        .apply(&mut m, false)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "--api-version applies to the azure and azure-responses protocols only"
    );
    let mut m = protocol_model(generic, "claude-sonnet-4-5", model::Api::Anthropic)?;
    with(None, None, Some("2024-10-21"), None, None).apply(&mut m, false)?;
    assert_eq!(m.api_version(), None);
    // Bedrock: the region from the flag over the environment; SigV4 takes no key.
    let bedrock_model = || {
        model::Model::configure_with(
            &bedrock,
            None,
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
            true,
            model::Api::Bedrock,
            model::wire::Options::default(),
        )
    };
    let mut m = bedrock_model()?;
    with(None, None, None, Some("eu-west-1"), Some("ap-south-1")).apply(&mut m, false)?;
    assert_eq!(m.region().as_deref(), Some("eu-west-1"));
    let mut m = bedrock_model()?;
    with(None, None, None, None, Some("ap-south-1")).apply(&mut m, false)?;
    assert_eq!(m.region().as_deref(), Some("ap-south-1"));
    let mut m = bedrock_model()?;
    let error = with(None, None, None, Some("us east 1"), None)
        .apply(&mut m, false)
        .unwrap_err();
    assert_eq!(error.to_string(), "region must look like us-east-1");
    let mut m = protocol_model(generic, "gpt-4o", model::Api::Chat)?;
    let error = with(None, None, None, Some("us-east-1"), None)
        .apply(&mut m, false)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "--aws-region applies to the bedrock protocol only"
    );
    let mut m = protocol_model(generic, "gpt-4o", model::Api::Chat)?;
    with(None, None, None, None, Some("us-east-1")).apply(&mut m, false)?;
    assert_eq!(m.region(), None);
    // The flags parse to their labels; anything else is refused with the fixed text.
    for (flag, good, bad) in [
        ("--api", "azure-responses", "claude"),
        ("--api-version", "2024-10-21", "v1"),
        ("--aws-region", "us-east-1", "us east 1"),
    ] {
        let args = Args::try_parse_from(["Lyon", flag, good, "--list-models"]).unwrap();
        match flag {
            "--api" => assert_eq!(args.api, Some(ApiMode::AzureResponses)),
            "--api-version" => assert_eq!(args.api_version.as_deref(), Some(good)),
            _ => assert_eq!(args.aws_region.as_deref(), Some(good)),
        }
        assert!(
            Args::try_parse_from(["Lyon", "--api", bad, "--list-models"]).is_err(),
            "{bad}"
        );
    }
    Ok(())
}

/// R48 §8: a native direct selection without an address takes the preset root, or
/// the regional runtime Bedrock derives from the region; Azure needs no key prompt
/// in runtime-info mode and Bedrock needs a region.
#[test]
fn r48_native_direct_roots_come_from_the_region_or_the_preset() {
    let region = overrides(None, None);
    let error = native_direct(model::Api::Bedrock, &region, false)
        .expect_err("no region");
    assert_eq!(
        error.to_string(),
        "--aws-region (or AWS_REGION) is required for the bedrock protocol without --base-url"
    );
    let eu = Overrides {
        aws_region: Some("eu-west-1".into()),
        ..overrides(None, None)
    };
    assert_eq!(
        native_direct(model::Api::Bedrock, &eu, false).unwrap(),
        (model::wire::bedrock_root("eu-west-1"), None)
    );
    let cn = Overrides {
        env_region: Some("cn-north-1".into()),
        ..overrides(None, None)
    };
    assert_eq!(
        native_direct(model::Api::Bedrock, &cn, true).unwrap(),
        (
            "https://bedrock-runtime.cn-north-1.amazonaws.com.cn".to_owned(),
            None
        )
    );
    let (base, key) = native_direct(model::Api::Anthropic, &region, true).unwrap();
    assert_eq!(base, "https://api.anthropic.com/v1");
    assert_eq!(key, None, "runtime-info mode prompts for nothing");
    assert_eq!(
        native_direct(model::Api::Azure, &region, true)
            .err()
            .unwrap()
            .to_string(),
        "--base-url is required for the azure and azure-responses protocols"
    );
}
