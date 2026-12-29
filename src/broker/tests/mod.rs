use super::*;

#[test]
fn tool_events_keep_call_id_and_status_on_the_wire() {
    for event in [
        Event::ToolStart {
            call_id: Some("call-7".into()),
            name: "shell".into(),
            title: "Shell".into(),
        },
        Event::ToolEnd {
            call_id: Some("call-7".into()),
            status: ToolStatus::Unknown,
            name: "shell".into(),
            summary: "shell timed out".into(),
            ok: false,
            elapsed: Duration::from_secs(1),
            preview: vec![],
        },
    ] {
        let public = event.json("s");
        let wire = WireEvent::Progress(event);
        assert_eq!(public["call_id"], "call-7");
        if public["type"] == "tool_end" {
            assert_eq!(public["status"], "unknown");
        }
        assert_eq!(WireEvent::from_json(&public), Some(wire.clone()));
        assert_eq!(WireEvent::from_json(&wire.to_json()), Some(wire));
    }
}

#[test]
fn thought_wire_event_carries_optional_tokens_and_decodes_legacy() {
    let wire = WireEvent::Progress(Event::Thought(ThoughtEvent::new(
        Duration::from_millis(320),
        3,
    )));
    let encoded = wire.to_json();
    assert_eq!(encoded, json!({"type": "thought", "elapsed_ms": 320, "tokens": 3}));
    assert!(encoded.get("text").is_none(), "hidden thought text must stay off the wire");
    assert_eq!(WireEvent::from_json(&encoded), Some(wire));
    let legacy = json!({"type": "thought", "elapsed_ms": 320});
    assert_eq!(
        WireEvent::from_json(&legacy),
        Some(WireEvent::Progress(Event::Thought(ThoughtEvent::new(
            Duration::from_millis(320),
            0,
        ))))
    );
}

#[test]
fn an_unsandboxed_review_reaches_attached_terminals_without_the_session_offer() {
    let review = |sandbox_choice| WireEvent::ApprovalRequested {
        id: 3,
        name: "shell".into(),
        summary: "lyon session probe".into(),
        rule: None,
        once_only: true,
        sandbox_choice,
    };
    let host_only = review(SandboxChoice::Required { allow_session: true });
    assert_eq!(host_only.to_json()["unsandboxed"], true);
    assert_eq!(WireEvent::from_json(&host_only.to_json()), Some(review(SandboxChoice::Required { allow_session: false })));
    for kept in [SandboxChoice::Required { allow_session: false }, SandboxChoice::Optional, SandboxChoice::None] {
        let event = review(kept);
        assert_eq!(WireEvent::from_json(&event.to_json()), Some(event));
    }
}

fn temp_descriptor(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lyon-broker-{tag}-{}-{}",
        std::process::id(),
        now_secs()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir.join("sess1.json")
}

#[tokio::test]
async fn lagged_stream_ends_instead_of_losing_terminal_event() {
    let (tx, rx) = broadcast::channel(2);
    tx.send((1, WireEvent::TurnDone)).unwrap();
    for seq in 2..10 { tx.send((seq, WireEvent::Progress(Event::Delta("x".into())))).unwrap(); }
    let stream = async_stream_events(Vec::new(), 0, rx);
    tokio::pin!(stream);
    assert!(tokio::time::timeout(Duration::from_secs(1), stream.next()).await.unwrap().is_none());
}

#[test]
fn broker_redirect_and_oversize_rejected56() {
    use std::io::{Read, Write};
    let rt = crate::runtime().unwrap();
    let desc = temp_descriptor("redirect56");
    let dst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    dst.set_nonblocking(true).unwrap();
    let addr = dst.local_addr().unwrap();
    let src = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = src.local_addr().unwrap().to_string();
    write_descriptor(&desc, &json!({"session_id":"sess1","token":"test","addr":origin})).unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = src.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0; 4096];
        assert!(sock.read(&mut buf).unwrap() > 0);
        write!(sock, "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr}/health\r\nContent-Length: 0\r\n\r\n").unwrap();
    });
    assert!(SessionClient::try_attach_at("sess1", &desc, rt.handle()).is_none());
    server.join().unwrap();
    assert_eq!(dst.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let (addr, token) = read_descriptor(&desc, "sess1").unwrap();
    let body = " ".repeat((2 << 20) + 1);
    assert_eq!(post_raw(rt.handle(), &addr, Some(&token), "/effort", Some("application/json"), &body), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(host.try_recv().is_none());
}

#[test]
fn private_broker_usage_lock_and_host56() {
    assert!(random_token(|_| false).is_none());
    let rt = crate::runtime().unwrap();
    let desc = temp_descriptor("private56");
    for addr in ["not-local.invalid:9", "192.0.2.1:9", "127.0.0.1:0"] {
        write_descriptor(&desc, &json!({"session_id":"sess1","token":"test","addr":addr})).unwrap();
        assert!(read_descriptor(&desc, "sess1").is_none());
    }
    let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let lock = desc.with_extension("lock");
    assert!(lock.exists());
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        for path in [&desc, &lock] {
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
    assert!(SessionHost::start_at("sess1", desc.clone(), rt.handle()).is_none());
    let event = WireEvent::Progress(Event::Usage {
        usage: crate::model::Usage { prompt: 12, completion: 3, total: 15, cached: 4, reasoning: 2 },
        prefix_hash: "fixture".into(),
    });
    host.publish(event.clone());
    let mut client = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let received = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            let _ = client.rx.recv().await;
            client.rx.recv().await
        }).await.unwrap()
    });
    assert_eq!(received, Some(event));
    let response = rt.block_on(client.client.post(format!("{}/cancel", client.base_url))
        .header("host", "not-local.invalid").bearer_auth(&client.token).send()).unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    client.post_json("/effort", json!({"effort":"invalid56"}));
    for _ in 0..100 {
        if client.is_closed() { break; }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(client.is_closed());
    drop(host);
    assert!(!desc.exists() && !lock.exists());
    assert!(SessionHost::start_at("sess1", desc, rt.handle()).is_some());
}

#[test]
fn turn_done_clears_state_for_new_event_subscribers() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2).enable_all().build().unwrap();
    let desc = temp_descriptor("turn-done");
    let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    host.publish(WireEvent::State {
        status: "⠼ 104s · 回复中".into(), queued: 1, busy: true,
    });
    host.publish(WireEvent::TurnDone);
    let mut client = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let event = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), client.rx.recv()).await.unwrap()
    });
    assert!(matches!(event, Some(WireEvent::State { ref status, queued: 0, busy: false })
        if status.is_empty()), "{event:?}");
    drop(host);
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}

#[test]
fn host_broadcasts_live_and_replay_events_and_accepts_remote_commands() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let desc = temp_descriptor("live");
    let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();

    let mut client_a = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();

    // Publish prompt + delta + approval while client A is attached.
    host.publish(WireEvent::State {
        status: "Working".into(),
        queued: 0,
        busy: true,
    });
    host.publish(WireEvent::Prompt {
        text: "hello".into(),
    });
    host.publish(WireEvent::Progress(Event::Delta("world".into())));
    let aid = host.next_approval_id();
    host.publish(WireEvent::ApprovalRequested {
        id: aid,
        name: "write_file".into(),
        summary: "Write a.txt".into(),
        rule: Some("write_file(a.txt)".into()),
        once_only: false,
        sandbox_choice: SandboxChoice::None,
    });

    // Client B attaches mid-turn and must immediately receive the replayed state,
    // in-flight events, and pending approval.
    let mut client_b = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();

    let collect = |client: &mut SessionClient| -> Vec<WireEvent> {
        let mut got = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            while let Some(ev) = client.try_recv() {
                got.push(ev);
            }
            if got
                .iter()
                .any(|e| matches!(e, WireEvent::ApprovalRequested { .. }))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        got
    };

    let a_events = collect(&mut client_a);
    let b_events = collect(&mut client_b);
    assert!(
        a_events
            .iter()
            .any(|e| matches!(e, WireEvent::Progress(Event::Delta(t)) if t == "world")),
        "{a_events:?}"
    );
    assert!(
        b_events
            .iter()
            .any(|e| matches!(e, WireEvent::Prompt { text } if text == "hello")),
        "{b_events:?}"
    );
    assert!(
        b_events
            .iter()
            .any(|e| matches!(e, WireEvent::ApprovalRequested { id, rule: Some(rule), .. } if *id == aid && rule == "write_file(a.txt)")),
        "{b_events:?}"
    );

    // Client B submits a prompt, approves, and cancels -> Host receives all 3 commands.
    for decision in ["unsandboxed_once", "unsandboxed_session"] {
        let response = rt.block_on(client_b.client.post(format!("{}/approve", client_b.base_url))
            .bearer_auth(&client_b.token)
            .json(&json!({"id":aid,"decision":decision}))
            .send()).unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    client_b.approve(aid, Decision::UnsandboxedOnce);
    client_b.approve(aid, Decision::UnsandboxedSession);
    client_b.submit("from client b".into());
    client_b.approve(aid, Decision::Always);
    client_b.cancel();

    let mut cmds = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline && cmds.len() < 3 {
        while let Some(cmd) = host.try_recv() {
            cmds.push(cmd);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(cmds.contains(&RemoteCommand::Submit {
        prompt: "from client b".into()
    }));
    assert!(cmds.contains(&RemoteCommand::Approve {
        id: aid,
        decision: Decision::Always
    }));
    assert!(cmds.contains(&RemoteCommand::Cancel));
    assert!(!cmds.iter().any(|cmd| matches!(cmd, RemoteCommand::Approve { decision: Decision::UnsandboxedOnce | Decision::UnsandboxedSession, .. })), "{cmds:?}");

    // Dropping host notifies clients and removes descriptor.
    drop(host);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline && !client_a.is_closed() {
        let _ = client_a.try_recv();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(client_a.is_closed());
    assert!(!desc.exists());
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}

/// Posts `body` to the host's `path` as a terminal holding `token` (or without
/// one) and returns the status.
fn post(
    rt: &tokio::runtime::Handle,
    addr: &str,
    token: Option<&str>,
    path: &str,
    body: Value,
) -> StatusCode {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(CMD_TIMEOUT)
        .build()
        .unwrap();
    rt.block_on(async {
        let mut request = client.post(format!("http://{addr}{path}")).json(&body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request.send().await.unwrap().status()
    })
}

/// Posts `body` to the host's `path` with `content_type` (or none), as a terminal
/// holding `token` (or without one), and returns the status.
fn post_raw(
    rt: &tokio::runtime::Handle,
    addr: &str,
    token: Option<&str>,
    path: &str,
    content_type: Option<&str>,
    body: &str,
) -> StatusCode {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(CMD_TIMEOUT)
        .build()
        .unwrap();
    rt.block_on(async {
        let mut request = client.post(format!("http://{addr}{path}")).body(body.to_owned());
        if let Some(content_type) = content_type {
            request = request.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request.send().await.unwrap().status()
    })
}

/// Reads `client` until `done` accepts what was read, or two seconds pass.
fn collect_until(
    client: &mut SessionClient,
    done: impl Fn(&[WireEvent]) -> bool,
) -> Vec<WireEvent> {
    let mut got = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        while let Some(event) = client.try_recv() {
            got.push(event);
        }
        if done(&got) {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    got
}

fn commands_until(host: &mut SessionHost, done: impl Fn(&[RemoteCommand]) -> bool) -> Vec<RemoteCommand> {
    let mut got = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        while let Some(command) = host.try_recv() {
            got.push(command);
        }
        if done(&got) {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    got
}

#[test]
fn a_question_reaches_attached_terminals_and_its_remote_answers_return_to_the_host() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let desc = temp_descriptor("question");
    let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let (addr, token) = read_descriptor(&desc, "sess1").unwrap();
    let mut client_a = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();

    let question = |events: &[WireEvent]| {
        events.iter().any(|event| matches!(
            event,
            WireEvent::QuestionRequested { id, question, options, multi }
                if *id == 7 && question == "用哪个方案？" && options.as_slice() == ["甲", "乙"] && *multi
        ))
    };
    host.publish(WireEvent::QuestionRequested {
        id: 7,
        question: "用哪个方案？".into(),
        options: vec!["甲".into(), "乙".into()],
        multi: true,
    });
    // A terminal attaching after the question was asked sees it at once.
    let mut client_b = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let a_events = collect_until(&mut client_a, question);
    let b_events = collect_until(&mut client_b, question);
    assert!(question(&a_events), "{a_events:?}");
    assert!(question(&b_events), "{b_events:?}");

    // Only the holder of the token may answer, and only with text or a cancel.
    assert_eq!(
        post(rt.handle(), &addr, None, "/v1/question", json!({"id": 7, "answer": "甲"})),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(rt.handle(), &addr, Some(&token), "/v1/question", json!({"id": 7, "answer": 3})),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(rt.handle(), &addr, Some(&token), "/v1/question", json!({"answer": "甲"})),
        StatusCode::BAD_REQUEST
    );

    // The answer posted to the endpoint reaches the host as a command, and so does
    // the attached terminal's cancel.
    assert_eq!(
        post(
            rt.handle(),
            &addr,
            Some(&token),
            "/v1/question",
            json!({"id": 7, "answer": "甲 乙"})
        ),
        StatusCode::ACCEPTED
    );
    client_a.answer_question(7, None);
    let commands = commands_until(&mut host, |commands| commands.len() >= 2);
    assert!(commands.contains(&RemoteCommand::AnswerQuestion {
        id: 7,
        answer: Some("甲 乙".into())
    }), "{commands:?}");
    assert!(
        commands.contains(&RemoteCommand::AnswerQuestion { id: 7, answer: None }),
        "{commands:?}"
    );

    // The host resolves the question: every terminal hears it, and one attaching
    // afterwards is not asked again.
    host.publish(WireEvent::QuestionResolved { id: 7 });
    let resolved = |events: &[WireEvent]| {
        events
            .iter()
            .any(|event| matches!(event, WireEvent::QuestionResolved { id } if *id == 7))
    };
    assert!(resolved(&collect_until(&mut client_a, resolved)));
    assert!(resolved(&collect_until(&mut client_b, resolved)));
    let mut client_c = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let mut c_events = collect_until(&mut client_c, |events| {
        events.iter().any(|event| matches!(event, WireEvent::State { .. }))
    });
    std::thread::sleep(Duration::from_millis(150));
    while let Some(event) = client_c.try_recv() {
        c_events.push(event);
    }
    assert!(!question(&c_events), "{c_events:?}");

    drop(host);
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}

#[test]
fn a_post_without_the_token_is_unauthorized_whatever_it_carries() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let desc = temp_descriptor("auth-first");
    let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let (addr, token) = read_descriptor(&desc, "sess1").unwrap();
    let bodies = [
        (None, "{\"text\":\"hi\"}"),
        (Some("text/plain"), "{\"text\":\"hi\"}"),
        (Some("application/json"), "{\"text\":"),
        (Some("application/json"), "[]"),
    ];
    // Not the parser's answer but the gate's, on every route that takes a body.
    for path in ["/prompt", "/approve", "/question", "/v1/question", "/effort"] {
        for (content_type, body) in bodies {
            assert_eq!(
                post_raw(rt.handle(), &addr, None, path, content_type, body),
                StatusCode::UNAUTHORIZED,
                "{path} {content_type:?} {body}"
            );
        }
    }
    // With the token, the same bodies get the parser's answer.
    for ((content_type, body), expected) in bodies.iter().zip([
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        StatusCode::BAD_REQUEST,
        StatusCode::BAD_REQUEST,
    ]) {
        assert_eq!(
            post_raw(rt.handle(), &addr, Some(&token), "/prompt", *content_type, body),
            expected,
            "{content_type:?} {body}"
        );
    }
    assert_eq!(
        post_raw(rt.handle(), &addr, Some(&token), "/prompt", Some("application/json"), "{\"text\":\"hi\"}"),
        StatusCode::ACCEPTED
    );
    std::thread::sleep(Duration::from_millis(150));
    // Nothing but the one well-formed, authorized prompt reached the host.
    let commands = std::iter::from_fn(|| host.try_recv()).collect::<Vec<_>>();
    assert!(
        matches!(&commands[..], [RemoteCommand::Submit { prompt }] if prompt == "hi"),
        "{commands:?}"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}

#[test]
fn latest_subagents_replayed_after_ring_eviction() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let sid = format!("test-subagents-replay-{}", std::process::id());
    let host = SessionHost::start(&sid, rt.handle()).unwrap();
    let snap = crate::engine::Snapshot {
        id: 7,
        role: "explore".into(),
        model: "glm-5.4".into(),
        phase: "tool".into(),
        current_tool: Some("read_file".into()),
        tools_done: 2,
        elapsed_secs: 1.0,
        status: "running".into(),
        tail: String::new(),
    };
    assert!(host.publish_subagents(&[snap], 1));
    for i in 0..300 {
        host.publish(WireEvent::Line { text: format!("line {i}") });
    }
    // Attach a brand-new peer AFTER >256 events evicted the ring; replay must still deliver Subagents.
    let desc_path = descriptor_path(&sid).unwrap();
    let mut client = SessionClient::try_attach(&sid, rt.handle()).unwrap();
    let mut saw_subagents = false;
    for _ in 0..60 {
        while let Some(ev) = client.try_recv() {
            if let WireEvent::Subagents { snapshots, queued } = ev
                && queued == 1 && snapshots.len() == 1 && snapshots[0].id == 7 {
                    saw_subagents = true;
                }
        }
        if saw_subagents {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(saw_subagents, "newly attached peer did not receive replayed latest_subagents after >256 events");
    drop(client);
    drop(host);
    let _ = std::fs::remove_file(&desc_path);
}


#[test]
fn latest_tasks_replayed_after_ring_eviction() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let sid = format!("test-tasks-replay-{}", std::process::id());
    let host = SessionHost::start(&sid, rt.handle()).unwrap();
    // A real busy turn: the host publishes State{busy:true} when the job starts.
    host.publish(WireEvent::State {
        status: "working".into(),
        queued: 0,
        busy: true,
    });
    let tasks = vec![
        json!({"text": "audit dock", "status": "completed"}),
        json!({"text": "verify reconnect", "status": "in_progress"}),
    ];
    host.publish(WireEvent::Progress(Event::TasksUpdated {
        tasks: tasks.clone(),
        done: 1,
    }));
    for i in 0..300 {
        host.publish(WireEvent::Line { text: format!("line {i}") });
    }
    // Attach a brand-new peer AFTER >256 events evicted the ring; replay must still
    // deliver the busy State and the live TasksUpdated that the attached dock renders.
    let desc_path = descriptor_path(&sid).unwrap();
    let mut client = SessionClient::try_attach(&sid, rt.handle()).unwrap();
    let mut got: Vec<WireEvent> = Vec::new();
    for _ in 0..60 {
        while let Some(ev) = client.try_recv() {
            got.push(ev);
        }
        if got.iter().any(|ev| matches!(ev, WireEvent::Progress(Event::TasksUpdated { .. }))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        matches!(got.first(), Some(WireEvent::State { busy: true, .. })),
        "attach replay did not open with the busy State of the running turn: {got:?}"
    );
    // The 256-line ring evicted the original TasksUpdated; the retained live copy
    // replays once, after the ring, so an attached dock renders the running checklist.
    assert_eq!(got.len(), 1 + RING_LIMIT + 1, "State + 256 ring events + live TasksUpdated: {} events", got.len());
    assert_eq!(
        got.iter().filter(|ev| matches!(ev, WireEvent::Progress(Event::TasksUpdated { .. }))).count(),
        1,
        "{got:?}"
    );
    match got.last() {
        Some(WireEvent::Progress(Event::TasksUpdated { tasks: got_tasks, done })) => {
            assert_eq!(got_tasks, &tasks, "replayed checklist differs from the live one");
            assert_eq!(*done, 1);
        }
        other => panic!("live TasksUpdated must be the last replayed event, got {other:?}"),
    }
    assert!(
        got[1..got.len() - 1].iter().all(|ev| matches!(ev, WireEvent::Line { .. })),
        "ring events between State and the live checklist are not the published lines: {got:?}"
    );
    drop(client);
    drop(host);
    let _ = std::fs::remove_file(&desc_path);
}

/// PLAN-DOCK-01: a prompt is published when *enqueued*. Queuing a follow-up while a
/// turn runs must not destroy the running turn's replayable checklist; the actual
/// turn boundary (TurnDone / idle State) must. Drives the real host + attach path.
#[test]
fn queued_prompt_keeps_running_turn_checklist_until_turn_done() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let sid = format!("test-tasks-queued-{}", std::process::id());
    let host = SessionHost::start(&sid, rt.handle()).unwrap();
    let desc_path = descriptor_path(&sid).unwrap();
    let tasks = |texts: &[(&str, &str)]| {
        texts
            .iter()
            .map(|(text, status)| json!({"text": text, "status": status}))
            .collect::<Vec<_>>()
    };
    let turn_a = tasks(&[("audit layout", "completed"), ("verify dock", "in_progress")]);

    // Drain everything an attach replays and return the events in order. Replay is
    // one batch on a local socket; two consecutive empty polls mean it is complete.
    let attach = |sid: &str| -> Vec<WireEvent> {
        let mut client = SessionClient::try_attach(sid, rt.handle()).unwrap();
        let mut got = Vec::new();
        let mut idle_polls = 0;
        for _ in 0..60 {
            let mut any = false;
            while let Some(ev) = client.try_recv() {
                got.push(ev);
                any = true;
            }
            idle_polls = if any { 0 } else { idle_polls + 1 };
            if !got.is_empty() && idle_polls >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        drop(client);
        got
    };
    let checklist = |events: &[WireEvent]| -> Option<(Vec<serde_json::Value>, usize)> {
        events.iter().find_map(|ev| match ev {
            WireEvent::Progress(Event::TasksUpdated { tasks, done }) => Some((tasks.clone(), *done)),
            _ => None,
        })
    };
    let busy_state = |events: &[WireEvent]| -> Option<bool> {
        events.iter().find_map(|ev| match ev {
            WireEvent::State { busy, .. } => Some(*busy),
            _ => None,
        })
    };

    // Turn A starts and publishes two consecutive checklists before any peer attaches;
    // only the latest snapshot must survive for replay.
    let turn_a_initial = tasks(&[("audit layout", "in_progress"), ("verify dock", "pending")]);
    host.publish(WireEvent::State { status: "working".into(), queued: 0, busy: true });
    host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_a_initial, done: 0 }));
    host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_a.clone(), done: 1 }));
    host.publish(WireEvent::Line { text: "A: first output".into() });

    // Prompt B is enqueued while A is still running: the host is busy and queued=1.
    host.publish(WireEvent::Prompt { text: "B follow-up".into() });
    host.publish(WireEvent::State { status: "working".into(), queued: 1, busy: true });

    // Attach mid-turn: exactly one checklist (the latest, not turn_a_initial) and ring replay, plus B queued.
    let mid = attach(&sid);
    assert_eq!(busy_state(&mid), Some(true), "peer did not attach into the running turn: {mid:?}");
    let mid_updates: Vec<_> = mid.iter().filter_map(|ev| match ev {
        WireEvent::Progress(Event::TasksUpdated { tasks, done }) => Some((tasks.clone(), *done)),
        _ => None,
    }).collect();
    assert_eq!(mid_updates, vec![(turn_a.clone(), 1)], "expected only latest checklist on first attach: {mid:?}");
    assert!(
        mid.iter().any(|ev| matches!(ev, WireEvent::Line { text } if text == "A: first output")),
        "queued prompt B destroyed turn A's ring: {mid:?}"
    );
    assert!(
        mid.iter().any(|ev| matches!(ev, WireEvent::Prompt { text } if text == "B follow-up")),
        "queued prompt B itself is not replayed: {mid:?}"
    );

    // Same turn, checklist advances: a fresh peer must see exactly one TasksUpdated,
    // the replacement, never the earlier snapshot alongside it.
    let turn_a_late = tasks(&[("audit layout", "completed"), ("verify dock", "completed"), ("ship it", "in_progress")]);
    host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_a_late.clone(), done: 2 }));
    let mid_late = attach(&sid);
    assert_eq!(busy_state(&mid_late), Some(true), "still the same busy turn: {mid_late:?}");
    let task_updates: Vec<_> = mid_late
        .iter()
        .filter_map(|ev| match ev {
            WireEvent::Progress(Event::TasksUpdated { tasks, done }) => Some((tasks.clone(), *done)),
            _ => None,
        })
        .collect();
    assert_eq!(task_updates.len(), 1, "expected exactly one replayed TasksUpdated, got {}: {mid_late:?}", task_updates.len());
    assert_eq!(
        task_updates.first(),
        Some(&(turn_a_late.clone(), 2)),
        "replayed checklist is not the replacement of turn A's advanced checklist: {mid_late:?}"
    );

    // Turn A finishes: this is the real turn boundary. The checklist retires even
    // though B is still queued and will start next.
    host.publish(WireEvent::TurnDone);
    host.publish(WireEvent::State { status: "working".into(), queued: 1, busy: true });
    let after = attach(&sid);
    assert_eq!(busy_state(&after), Some(true), "B should be starting: {after:?}");
    assert_eq!(checklist(&after), None, "turn A's checklist replayed after TurnDone: {after:?}");
    assert!(
        !after.iter().any(|ev| matches!(ev, WireEvent::Line { text } if text == "A: first output")),
        "turn A's ring replayed after TurnDone: {after:?}"
    );

    // B runs and publishes its own, different checklist; attach sees only B's.
    let turn_b = tasks(&[("run regressions", "pending")]);
    host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_b.clone(), done: 0 }));
    let during_b = attach(&sid);
    assert_eq!(checklist(&during_b), Some((turn_b.clone(), 0)), "{during_b:?}");

    // B finishes with nothing queued: the host goes idle and nothing replays.
    host.publish(WireEvent::TurnDone);
    host.publish(WireEvent::State { status: String::new(), queued: 0, busy: false });
    let idle = attach(&sid);
    assert_eq!(busy_state(&idle), Some(false), "{idle:?}");
    assert_eq!(checklist(&idle), None, "finished checklist replayed to an idle attach: {idle:?}");

    // A prompt against an idle host opens a new turn: anything before is retired.
    host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_b.clone(), done: 1 }));
    host.publish(WireEvent::Prompt { text: "C new task".into() });
    let fresh = attach(&sid);
    assert_eq!(checklist(&fresh), None, "idle prompt did not open a fresh turn: {fresh:?}");

    drop(host);
    let _ = std::fs::remove_file(&desc_path);
}

/// GET helper for the replay endpoint; returns (status, body).
fn get_json(
    rt: &tokio::runtime::Handle,
    addr: &str,
    token: Option<&str>,
    path: &str,
) -> (StatusCode, Value) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(CMD_TIMEOUT)
        .build()
        .unwrap();
    rt.block_on(async {
        let mut request = client.get(format!("http://{addr}{path}"));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let resp = request.send().await.unwrap();
        let status = resp.status();
        let body = resp.json::<Value>().await.unwrap_or(Value::Null);
        (status, body)
    })
}

/// Normalized semantic trace of one task, as a replay comparison sees it.
/// Fingerprint trace of live frames, the same projection the journal stores.
fn fingerprint_trace(events: &[WireEvent]) -> Vec<Value> {
    events.iter().map(WireEvent::fingerprint).collect()
}

/// [MSG-01]/[MSG-02] One session, two tasks stamped the way production stamps them
/// (`Envelope::begin_for`), reconnect mid-turn and after completion, more than 256
/// events, cancellation, cursor semantics and truncation. Attached terminals and
/// the replay endpoint must agree on the per-task order, the journal must carry
/// no content, `done` must survive a consumed terminal row, and truncation must
/// not be triggered by unrelated global sequence gaps.
#[test]
fn w4_msg02_task_replay_orders_events_by_task_id_across_shared_terminals() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let desc = temp_descriptor("msg02-replay");
    let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let (addr, token) = read_descriptor(&desc, "sess1").unwrap();
    let mut host_terminal = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();

    // ---- Task 1: concurrent tools, more than 256 events, then completion.
    let prompt1 = "first task".to_owned();
    let mut envelope = crate::progress::Envelope::default();
    let stamp = envelope.begin_for(&prompt1);
    let t1 = stamp.task_id.clone().unwrap();
    host.publish_stamped(WireEvent::Prompt { text: prompt1.clone() }, &t1, envelope.stamp().task_seq);
    let mut host_events = Vec::new();
    for i in 0..300usize {
        let call = format!("c{i}");
        host.publish_stamped(
            WireEvent::Progress(Event::ToolStart { call_id: Some(call.clone()), name: "shell".into(), title: "t".into() }),
            &t1, envelope.stamp().task_seq,
        );
        host.publish_stamped(
            WireEvent::Progress(Event::ToolEnd {
                call_id: Some(call), status: ToolStatus::Succeeded, name: "shell".into(),
                summary: format!("ok {i}"), ok: true, elapsed: Duration::from_millis(3), preview: vec![],
            }),
            &t1, envelope.stamp().task_seq,
        );
        // An attached terminal reads as frames arrive; a bounded stream that
        // outpaces its reader is closed by design, never silently truncated.
        if i % 50 == 49 {
            host_events.extend(collect_until(&mut host_terminal, |events| events.len() >= 100));
        }
    }
    // The attach snapshot (`State`) is live state, not part of the task trace.
    host_events.retain(|e| !matches!(e, WireEvent::State { .. }));
    assert_eq!(host_events.len(), 601, "replayed prompt plus 600 live frames, none lost while keeping up");
    assert!(host_events.iter().any(|e| *e == (WireEvent::Prompt { text: prompt1.clone() })), "the ring replay precedes the live frames");
    // A terminal attaching mid-turn first replays the bounded live ring (the last
    // RING_LIMIT events) and then reads live frames from that point on.
    let mut mid_terminal = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let mut mid_events = collect_until(&mut mid_terminal, |events| events.len() > RING_LIMIT);
    assert_eq!(mid_events.len(), RING_LIMIT + 1, "a late terminal replays a state snapshot plus exactly the live ring");
    assert!(matches!(mid_events[0], WireEvent::State { .. }), "{:?}", mid_events[0]);
    // 600 ring events were published; the ring holds the newest RING_LIMIT, so the
    // replay starts at tool event 600 - RING_LIMIT = 344 (ToolStart of call c172).
    assert_eq!(mid_events[1], WireEvent::Progress(Event::ToolStart { call_id: Some("c172".into()), name: "shell".into(), title: "t".into() }));
    assert_eq!(mid_events.last(), Some(&WireEvent::Progress(Event::ToolEnd { call_id: Some("c299".into()), status: ToolStatus::Succeeded, name: "shell".into(), summary: "ok 299".into(), ok: true, elapsed: Duration::from_millis(3), preview: vec![] })));
    host.publish_stamped(WireEvent::Progress(Event::Delta("first answer".into())), &t1, envelope.stamp().task_seq);
    host.publish_stamped(WireEvent::Progress(Event::Thinking("secret plan".into())), &t1, envelope.stamp().task_seq);
    host.publish_stamped(WireEvent::TurnDone, &t1, envelope.stamp().task_seq);
    let terminal = |events: &[WireEvent]| events.iter().any(|e| matches!(e, WireEvent::TurnDone));
    host_events.extend(collect_until(&mut host_terminal, terminal));
    mid_events.extend(collect_until(&mut mid_terminal, terminal));
    assert!(terminal(&host_events) && terminal(&mid_events), "{:?} / {:?}", host_events.len(), mid_events.len());
    // Exactly one terminal result and one answer, never duplicated.
    for events in [&host_events, &mid_events] {
        assert_eq!(events.iter().filter(|e| matches!(e, WireEvent::TurnDone)).count(), 1, "{events:?}");
        assert_eq!(events.iter().filter(|e| matches!(e, WireEvent::Progress(Event::Delta(_)))).count(), 1);
    }

    // ---- Task 2: a second task in the same session, cancelled, not completed.
    let prompt2 = "second task".to_owned();
    let mut envelope2 = crate::progress::Envelope::default();
    let t2 = envelope2.begin_for(&prompt2).task_id.unwrap();
    host.publish_stamped(WireEvent::Prompt { text: prompt2.clone() }, &t2, envelope2.stamp().task_seq);
    host.publish_stamped(
        WireEvent::Progress(Event::ToolStart { call_id: Some("x1".into()), name: "read_file".into(), title: "t".into() }),
        &t2, envelope2.stamp().task_seq,
    );
    host.publish_stamped(WireEvent::Error { text: "cancelled by user".into() }, &t2, envelope2.stamp().task_seq);
    host.publish_stamped(WireEvent::TurnDone, &t2, envelope2.stamp().task_seq);

    // ---- Replay by task id from a terminal attaching after everything completed.
    let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let r1 = late.replay_task(&t1, 0).expect("authenticated replay");
    assert_eq!(r1["task_id"], t1.as_str());
    assert_eq!(r1["done"], true);
    assert_eq!(r1["truncated"], false, "the journal keeps the whole task");
    let rows1 = r1["events"].as_array().unwrap();
    assert_eq!(rows1.len(), 604, "prompt, 600 tool events, answer, thinking, TurnDone");
    // The journal is content-free: identity, ordering and digests only.
    for row in rows1 {
        assert_eq!(row.as_object().unwrap().len(), 4, "{row}");
        assert!(row.get("event").is_none() && row.get("semantic").is_none(), "{row}");
    }
    assert!(!r1.to_string().contains("first task") && !r1.to_string().contains("first answer") && !r1.to_string().contains("secret plan") && !r1.to_string().contains("ok 299"), "{r1}");
    // task_seq is strictly increasing and contiguous from 1.
    let seqs: Vec<u64> = rows1.iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=604).collect::<Vec<_>>());
    let cats: Vec<&str> = rows1.iter().map(|r| r["category"].as_str().unwrap()).collect();
    assert_eq!(cats.first(), Some(&"prompt"));
    assert_eq!(cats.last(), Some(&"terminal"));
    assert!(cats.contains(&"answer"));
    // The host terminal kept up from the start, so its whole live trace and the
    // journal must agree row by row (the mid-turn terminal saw only the tail).
    let live = fingerprint_trace(&host_events);
    let journaled: Vec<Value> = rows1.iter().map(|r| r["fingerprint"].clone()).collect();
    assert_eq!(live.len(), journaled.len(), "{live:?}");
    assert_eq!(live, journaled, "live frames and journal rows are the same trace");
    let mid = fingerprint_trace(&mid_events[1..]);
    assert_eq!(mid, journaled[journaled.len() - mid.len()..], "the late terminal's ring replay is the journal's tail");

    // Replay is per task: t2 never leaks into t1 and vice versa.
    let r2 = late.replay_task(&t2, 0).unwrap();
    assert_eq!(r2["events"].as_array().unwrap().len(), 4, "prompt, tool, error, TurnDone all belong to t2");
    let r2_rows = r2["events"].as_array().unwrap();
    assert_eq!(r2_rows.iter().map(|r| r["task_seq"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3, 4]);
    assert_eq!(r2_rows[2]["category"], "error");
    assert_eq!(r2["done"], true, "a cancelled turn is still a finished task");
    assert!(!r2.to_string().contains("second task") && !r2.to_string().contains("cancelled by user"), "{r2}");
    let r1_again = late.replay_task(&t1, 0).unwrap();
    assert_eq!(r1_again["events"], r1["events"], "replay is deterministic");

    // Cursor: `after` skips what the client already has. `done` describes the task,
    // so it stays true when the cursor has consumed the terminal row itself, and
    // an `after` beyond everything the task produced is an empty, done, untruncated slice.
    let mid_seq = rows1[300]["seq"].as_u64().unwrap();
    let r1_after = late.replay_task(&t1, mid_seq).unwrap();
    let rest = r1_after["events"].as_array().unwrap();
    assert_eq!(rest.len(), rows1.len() - 301);
    assert!(rest.iter().all(|r| r["seq"].as_u64().unwrap() > mid_seq));
    let last_seq = rows1.last().unwrap()["seq"].as_u64().unwrap();
    let r1_consumed = late.replay_task(&t1, last_seq).unwrap();
    assert_eq!(r1_consumed["events"].as_array().unwrap().len(), 0);
    assert_eq!(r1_consumed["done"], true, "done is cursor-independent");
    assert_eq!(r1_consumed["truncated"], false, "an exhausted cursor is not truncation");
    let r1_u64max = late.replay_task(&t1, u64::MAX).unwrap();
    assert_eq!(r1_u64max["done"], true);
    assert_eq!(r1_u64max["truncated"], false, "the cursor never overflows into a truncation report");

    let (status, body) = get_json(rt.handle(), &addr, Some(&token), &format!("/replay?task_id={t2}&after=0"));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["events"].as_array().unwrap().len(), 4);
    assert_eq!(body["done"], true);
    // Truncation is explicit, never a silent prefix: the bounded journal drops
    // task 1's head once enough later traffic arrived. The flood also overflows
    // its own head: the oldest evictable rows go first, and a finished task's
    // terminal marker is pinned.
    let prompt3 = "third task".to_owned();
    let mut envelope3 = crate::progress::Envelope::default();
    let t3 = envelope3.begin_for(&prompt3).task_id.unwrap();
    host.publish_stamped(WireEvent::Prompt { text: prompt3.clone() }, &t3, envelope3.stamp().task_seq);
    let flood = JOURNAL_LIMIT + 10;
    for i in 0..flood {
        host.publish_stamped(WireEvent::Progress(Event::Retry { attempt: 1, max: 2, reason: format!("r{i}") }), &t3, envelope3.stamp().task_seq);
    }
    let r1_trunc = late.replay_task(&t1, 0).unwrap();
    assert_eq!(r1_trunc["done"], true, "the pinned terminal row keeps the task replayable as finished");
    assert_eq!(r1_trunc["truncated"], true, "the head was evicted");
    let rows1_trunc = r1_trunc["events"].as_array().unwrap();
    assert_eq!(rows1_trunc.len(), 1);
    assert_eq!(rows1_trunc[0]["category"], "terminal");
    // A finished task never loses its terminal marker: t2's rows were evicted by
    // the flood, but replay still reports the task as done and truncated.
    let r2_after = late.replay_task(&t2, 0).unwrap();
    assert_eq!(r2_after["done"], true);
    assert_eq!(r2_after["truncated"], true);
    assert_eq!(r2_after["events"].as_array().unwrap().len(), 1);
    assert_eq!(r2_after["events"][0]["category"], "terminal");
    // The flood lost its own head as well (every older evictable row went first).
    let r3 = late.replay_task(&t3, 0).unwrap();
    assert_eq!(r3["done"], false, "no terminal row yet");
    assert_eq!(r3["truncated"], true);
    let rows3 = r3["events"].as_array().unwrap();
    assert_eq!(rows3.len(), JOURNAL_LIMIT - 2, "the journal holds the flood's tail plus the two pinned markers");
    assert!(!r3.to_string().contains("\"prompt\""), "{r3}");
    // A task journaled after the flood is intact, and unrelated global gaps never
    // read as truncation: its rows follow a gap of thousands of rows of t3, and a
    // cursor inside t1 (a gap of the whole flood) changes nothing.
    let prompt4 = "fourth task".to_owned();
    let mut envelope4 = crate::progress::Envelope::default();
    let t4 = envelope4.begin_for(&prompt4).task_id.unwrap();
    host.publish_stamped(WireEvent::Prompt { text: prompt4.clone() }, &t4, envelope4.stamp().task_seq);
    host.publish_stamped(WireEvent::Progress(Event::Delta("fourth answer".into())), &t4, envelope4.stamp().task_seq);
    let r4 = late.replay_task(&t4, 0).unwrap();
    assert_eq!(r4["truncated"], false, "a task whose head is journaled is not truncated");
    assert_eq!(r4["done"], false);
    assert_eq!(r4["events"].as_array().unwrap().len(), 2);
    let r4_gap = late.replay_task(&t4, last_seq).unwrap();
    assert_eq!(r4_gap["truncated"], false, "a global gap before the task is not truncation");
    assert_eq!(r4_gap["events"].as_array().unwrap().len(), 2);
    let r3_after = late.replay_task(&t3, last_seq).unwrap();
    assert_eq!(r3_after["truncated"], true, "truncation is the task's own state, cursor-independent");

    // Authentication: the replay endpoint refuses a missing or wrong token.
    let (status, _) = get_json(rt.handle(), &addr, None, "/replay?task_id=t1");
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = get_json(rt.handle(), &addr, Some("wrong"), "/replay?task_id=t1");
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = get_json(rt.handle(), &addr, Some(&token), "/replay");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // The live SSE frames carry the additive fields; a legacy decoder ignores them.
    let frame = json!({ "seq": 1, "event": WireEvent::Prompt { text: "p".into() }.to_json(), "semantic": Value::Null, "category": "prompt" });
    assert_eq!(WireEvent::from_json(frame.get("event").unwrap()), Some(WireEvent::Prompt { text: "p".into() }));
    let mut with_unknown = WireEvent::Progress(Event::Delta("a".into())).to_json();
    with_unknown["task_id"] = json!("t1");
    with_unknown["task_seq"] = json!(9);
    with_unknown["category"] = json!("answer");
    with_unknown["future_field"] = json!({"nested": [1, 2, 3]});
    assert_eq!(WireEvent::from_json(&with_unknown), Some(WireEvent::Progress(Event::Delta("a".into()))));
    drop(host);
    assert!(!desc.exists());
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}

/// [MSG-01] The TUI journals the prompt under the session envelope's turn and the
/// job continues that same envelope, so within one task the prompt row is seq 1
/// and the job's first event is seq 2: no two rows of a task share a sequence, and
/// a queued prompt does not steal the running task's id.
#[test]
fn w4_msg01_stamped_prompt_and_job_events_are_one_ordered_task_and_queueing_keeps_the_running_task() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let desc = temp_descriptor("msg01");
    let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    // Production submit path: `Chat::open_turn` names the task and the Prompt is
    // journaled under that stamp; the job then takes the turn back.
    let mut session = crate::progress::Envelope::default();
    let prompt = "fix the bug".to_owned();
    let head = session.open_turn(&prompt);
    let id = head.task_id.clone().unwrap();
    host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id, head.task_seq);
    let job_head = session.take_turn(&prompt);
    assert_eq!(job_head.task_id.as_deref(), Some(id.as_str()), "the job resumes the submit-side task");
    let mut envelope = session.clone();
    host.publish_stamped(WireEvent::State { status: "running".into(), queued: 0, busy: true }, &id, envelope.stamp().task_seq);
    host.publish_stamped(WireEvent::Progress(Event::Delta("a".into())), &id, envelope.stamp().task_seq);
    // While busy, a second prompt is submitted: it opens its own turn and must not
    // re-point `current_task` away from the running task.
    let queued = "later task".to_owned();
    let head2 = session.open_turn(&queued);
    let id2 = head2.task_id.clone().unwrap();
    assert_ne!(id2, id, "a different prompt is a different task");
    host.publish_stamped(WireEvent::Prompt { text: queued.clone() }, &id2, head2.task_seq);
    host.publish_stamped(WireEvent::Progress(Event::Delta("b".into())), &id, envelope.stamp().task_seq);
    host.publish_stamped(WireEvent::TurnDone, &id, envelope.stamp().task_seq);
    // The queued job starts and resumes the turn its prompt was journaled under.
    let job_head2 = session.take_turn(&queued);
    assert_eq!(job_head2.task_id.as_deref(), Some(id2.as_str()));
    let mut envelope2 = session.clone();
    host.publish_stamped(WireEvent::State { status: "running".into(), queued: 0, busy: true }, &id2, envelope2.stamp().task_seq);
    host.publish_stamped(WireEvent::Progress(Event::Delta("c".into())), &id2, envelope2.stamp().task_seq);
    host.publish(WireEvent::TurnDone);

    // `State` is live state and is not journaled; the trace is the prompt, the two
    // answer deltas of the running job and its terminal event, strictly ordered.
    let r1 = late.replay_task(&id, 0).unwrap();
    assert_eq!(r1["events"].as_array().unwrap().len(), 4, "{r1}");
    let seqs: Vec<u64> = r1["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
    // Prompt seq 1, State seq 2 (live, not journaled), then delta 3 and done 4:
    // every journaled row of the task has its own strictly increasing sequence,
    // where a per-job envelope would have restarted the delta at 1.
    assert_eq!(seqs, [1, 3, 4, 5], "prompt is seq 1 and the job continues the task's sequence: no shared sequence in one task");
    assert_eq!(r1["done"], true);
    let r2 = late.replay_task(&id2, 0).unwrap();
    assert_eq!(r2["events"].as_array().unwrap().len(), 3, "prompt head, delta, TurnDone under the queued task: {r2}");
    assert_eq!(r2["done"], true, "the unstamped TurnDone closes the task the stamp adopted");
    let cats: Vec<&str> = r2["events"].as_array().unwrap().iter().map(|r| r["category"].as_str().unwrap()).collect();
    assert_eq!(cats, ["prompt", "answer", "terminal"]);
    let seqs: Vec<u64> = r2["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [1, 3, 4], "stamped rows continue the prompt's sequence; the unstamped TurnDone follows max + 1");
    drop(host);
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}

/// [MSG-02] The same prompt submitted twice is two turns, not one merged replay:
/// the submit side's turn suffix gives each a distinct task id, and the job that
/// runs the second copy resumes the second turn even while the first is queued.
#[test]
fn w4_msg02_repeated_prompt_opens_a_distinct_task_instead_of_merging_replays() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let desc = temp_descriptor("msg02");
    let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let mut session = crate::progress::Envelope::default();
    let prompt = "run the tests".to_owned();
    let first = session.open_turn(&prompt);
    let second = session.open_turn(&prompt);
    let (id1, id2) = (first.task_id.clone().unwrap(), second.task_id.clone().unwrap());
    assert_ne!(id1, id2, "a resubmitted prompt is a new task");
    host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id1, first.task_seq);
    host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id2, second.task_seq);
    // Jobs run in submit order and each takes back its own turn.
    let job1 = session.take_turn(&prompt);
    assert_eq!(job1.task_id.as_deref(), Some(id1.as_str()));
    let mut e1 = session.clone();
    host.publish_stamped(WireEvent::Progress(Event::Delta("first".into())), &id1, e1.stamp().task_seq);
    host.publish_stamped(WireEvent::TurnDone, &id1, e1.stamp().task_seq);
    let job2 = session.take_turn(&prompt);
    assert_eq!(job2.task_id.as_deref(), Some(id2.as_str()), "the second job resumes the second turn, not the first");
    let mut e2 = session.clone();
    host.publish_stamped(WireEvent::Progress(Event::Delta("second".into())), &id2, e2.stamp().task_seq);
    host.publish_stamped(WireEvent::TurnDone, &id2, e2.stamp().task_seq);
    let r1 = late.replay_task(&id1, 0).unwrap();
    let r2 = late.replay_task(&id2, 0).unwrap();
    let shape = |r: &serde_json::Value| -> Vec<(String, u64)> {
        r["events"].as_array().unwrap().iter().map(|r| (r["category"].as_str().unwrap().to_owned(), r.pointer("/fingerprint/digest/len").and_then(|v| v.as_u64()).unwrap_or(0))).collect()
    };
    // "run the tests" (13) + "first" (5) and "run the tests" (13) + "second" (6):
    // each replay holds exactly its own turn's rows.
    assert_eq!(shape(&r1), [("prompt".to_owned(), 13), ("answer".to_owned(), 5), ("terminal".to_owned(), 0)], "{r1}");
    assert_eq!(shape(&r2), [("prompt".to_owned(), 13), ("answer".to_owned(), 6), ("terminal".to_owned(), 0)], "{r2}");
    let seqs = |r: &serde_json::Value| -> Vec<u64> { r["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect() };
    assert_eq!(seqs(&r1), [1, 2, 3], "{r1}");
    assert_eq!(seqs(&r2), [1, 2, 3], "{r2}");
    assert_eq!((r1["done"].as_bool(), r2["done"].as_bool()), (Some(true), Some(true)));
    drop(host);
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}

#[test]
fn w4_msg02_explicit_task_id_prompts_still_get_distinct_turns() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let desc = temp_descriptor("msg02-explicit");
    let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let mut session = crate::progress::Envelope::default();
    let prompt = "task_id: fixed-task\nrun the tests".to_owned();
    let first = session.open_turn(&prompt);
    let second = session.open_turn(&prompt);
    let (id1, id2) = (first.task_id.clone().unwrap(), second.task_id.clone().unwrap());
    assert_ne!(id1, id2, "an explicit task_id is still scoped by the turn");
    host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id1, first.task_seq);
    host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id2, second.task_seq);
    for (id, answer) in [(&id1, "first"), (&id2, "second")] {
        let job = session.take_turn(&prompt);
        assert_eq!(job.task_id.as_deref(), Some(id.as_str()));
        let mut envelope = session.clone();
        host.publish_stamped(WireEvent::Progress(Event::Delta(answer.into())), id, envelope.stamp().task_seq);
        host.publish_stamped(WireEvent::TurnDone, id, envelope.stamp().task_seq);
        let replay = late.replay_task(id, 0).unwrap();
        let seqs: Vec<u64> = replay["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [1, 2, 3], "{replay}");
    }
    assert_eq!(late.replay_task(&id1, 0).unwrap()["events"][1]["category"], "answer");
    assert_eq!(late.replay_task(&id2, 0).unwrap()["events"][1]["category"], "answer");
    drop(host);
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}

#[test]
fn w4_msg01_interleaved_unstamped_and_stamped_events_never_reuse_sequences() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let desc = temp_descriptor("msg01-interleave");
    let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let mut session = crate::progress::Envelope::default();
    let prompt = "interleaved run".to_owned();
    let head = session.open_turn(&prompt);
    let id = head.task_id.clone().unwrap();
    host.publish_stamped(WireEvent::Prompt { text: prompt }, &id, head.task_seq);
    // Unstamped broker events and stamped host events alternate; later stamps
    // are behind the broker counter and must not reuse an already journaled seq.
    host.publish(WireEvent::Progress(Event::Delta("unstamped-one".into())));
    host.publish_stamped(WireEvent::Progress(Event::Delta("stamped-one".into())), &id, 1);
    host.publish(WireEvent::Progress(Event::Delta("unstamped-two".into())));
    host.publish_stamped(WireEvent::Progress(Event::Delta("stamped-two".into())), &id, 2);
    host.publish(WireEvent::TurnDone);
    let replay = late.replay_task(&id, 0).unwrap();
    let seqs: Vec<u64> = replay["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5, 6], "{replay}");
    assert_eq!(replay["done"], true);
    drop(host);
    let _ = std::fs::remove_dir_all(desc.parent().unwrap());
}
