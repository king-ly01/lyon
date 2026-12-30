// Part steer_tests of `broker.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

#[test]
fn steer_wire_event_and_post_route_and_legacy_404_degradation() {
    use lyon_contracts::generated::steering as cs;
    use lyon_contracts::validate;

    let delivered = vec![cs::SteeringItem {
        id: 1,
        text: "focus on tests".into(),
        priority: cs::SteeringPriority::UserSteer,
        source: cs::SteeringSource::Broker,
        created_at_ms: Some(1_767_225_600_000),
        seq: Some(1),
        checkpoint: Some(cs::SteeringCheckpoint::Cp2ToolWaveSkip),
    }];
    let ev = WireEvent::Progress(Event::Steered {
        turn_id: "sess-1".into(),
        checkpoint: "cp2_tool_wave_skip".into(),
        delivered: delivered.clone(),
        queue_depth_after: 0,
        text: "focus on tests".into(),
        mode: "one-at-a-time".into(),
        skipped_tools: 2,
    });
    let encoded = ev.to_json();
    assert_eq!(encoded["type"], "steered");
    assert_eq!(encoded["skipped_tools"], 2);
    assert_eq!(WireEvent::from_json(&encoded), Some(ev));
    validate("steering", "SteeredEvent", &encoded)
        .expect("WireEvent::to_json(Event::Steered) must satisfy lyon-contracts SteeredEvent");

    let pub_json = Event::Steered {
        turn_id: "sess-1".into(),
        checkpoint: "cp1_thinking_soft_cancel".into(),
        delivered,
        queue_depth_after: 1,
        text: "focus on tests".into(),
        mode: "all".into(),
        skipped_tools: 1,
    }
    .json("sess-1");
    assert_eq!(pub_json["type"], "steered");
    assert_eq!(pub_json["mode"], "all");
    assert_eq!(pub_json["skipped_tools"], 1);
    assert_eq!(pub_json["session"], "sess-1");
    validate("steering", "SteeredEvent", &pub_json)
        .expect("Event::Steered::json must satisfy lyon-contracts SteeredEvent");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let sid = format!("test-steer-broker-{}", std::process::id());
    let mut host = SessionHost::start(&sid, rt.handle()).unwrap();
    let desc_path = descriptor_path(&sid).unwrap();
    let client = SessionClient::try_attach(&sid, rt.handle()).unwrap();

    // Live admission loop backed by a real SteeringChannel (200 accept, 409 full, 410 closed).
    let channel = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
    let ch_srv = channel.clone();
    let stop_pump = Arc::new(AtomicBool::new(false));
    let stop_flag = stop_pump.clone();
    let pump = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            if let Some(cmd) = host.try_recv() {
                if let RemoteCommand::Steer {
                    prompt,
                    source,
                    priority,
                    reply,
                    ..
                } = cmd
                {
                    let src = source
                        .map(crate::engine::SteeringSource::from_contract)
                        .unwrap_or(crate::engine::SteeringSource::Broker);
                    let prio = priority
                        .map(crate::engine::SteeringPriority::from_contract)
                        .unwrap_or(crate::engine::SteeringPriority::UserSteer);
                    match ch_srv.push_with_priority(prompt, prio, src) {
                        Ok(item) => {
                            let depth = ch_srv.counts().0 as u32;
                            reply.respond(lyon_contracts::steering::SteerHttpResponse {
                                status: 200,
                                accepted: true,
                                item_id: Some(item.id),
                                queue_depth: Some(depth),
                                fallback: None,
                                error: None,
                            });
                        }
                        Err(err) if err == crate::engine::steering::STEER_CLOSED_ERR => {
                            reply.respond(lyon_contracts::steering::SteerHttpResponse {
                                status: 410,
                                accepted: false,
                                item_id: None,
                                queue_depth: None,
                                fallback: Some("queue_next_turn".to_owned()),
                                error: Some(err.to_owned()),
                            });
                        }
                        Err(err) => {
                            reply.respond(lyon_contracts::steering::SteerHttpResponse {
                                status: 409,
                                accepted: false,
                                item_id: None,
                                queue_depth: Some(ch_srv.counts().0 as u32),
                                fallback: None,
                                error: Some(err.to_owned()),
                            });
                        }
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        drop(host);
    });

    // 0) Capture actual wire HTTP body sent by SessionClient::steer via a raw loopback spy server.
    let spy_body: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let spy_slot = spy_body.clone();
    let spy_listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let spy_addr = spy_listener.local_addr().unwrap();
    let spy_router = Router::new()
        .route("/health", get(|| async { axum::Json(json!({"session_id": "spy-turn", "pid": std::process::id(), "version": "0.39.1"})) }))
        .route("/events", get(|| async { Sse::new(futures_util::stream::pending::<std::result::Result<SseEvent, std::convert::Infallible>>()) }))
        .route("/steer", post(move |body: String| {
            let slot = spy_slot.clone();
            async move {
                *slot.lock().unwrap() = Some(body);
                (StatusCode::OK, axum::Json(cs::SteerHttpResponse {
                    status: 200,
                    accepted: true,
                    item_id: Some(7),
                    queue_depth: Some(1),
                    fallback: None,
                    error: None,
                }))
            }
        }));
    let spy_srv = rt.spawn(async move { let _ = axum::serve(spy_listener, spy_router).await; });
    let spy_dir = std::env::temp_dir().join(format!("lyon-spy-steer-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&spy_dir);
    let spy_desc = spy_dir.join("spy-turn.json");
    write_descriptor(&spy_desc, &json!({
        "pid": std::process::id(), "version": "0.39.1", "addr": spy_addr.to_string(),
        "token": "spy-tok", "session_id": "spy-turn", "started_at": now_secs(),
    })).unwrap();
    let spy_client = SessionClient::try_attach_at("spy-turn", &spy_desc, rt.handle()).unwrap();
    assert_eq!(spy_client.steer("real wire steer".into()), SteerPostResult::Accepted);
    let raw_wire = spy_body.lock().unwrap().clone().expect("captured real POST /steer wire JSON");
    let wire_val: Value = serde_json::from_str(&raw_wire).unwrap();
    validate("steering", "SteerHttpRequest", &wire_val)
        .expect("actual SessionClient::steer wire request JSON must validate against lyon-contracts");
    drop(spy_client);
    spy_srv.abort();
    let _ = std::fs::remove_dir_all(&spy_dir);

    // 1) Valid SteerHttpRequest -> real HTTP 200 SteerHttpResponse validated by lyon-contracts.
    let req_ok = cs::SteerHttpRequest {
        turn_id: sid.clone(),
        text: "switch to rust".into(),
        source: Some(cs::SteeringSource::Broker),
        priority: Some(cs::SteeringPriority::UserSteer),
        mode: Some(cs::DeliveryMode::OneAtATime),
    };
    validate("steering", "SteerHttpRequest", &serde_json::to_value(&req_ok).unwrap()).unwrap();
    let resp_ok = client.steer_contract(&req_ok).expect("HTTP 200 response");
    assert_eq!(resp_ok.status, 200);
    assert!(resp_ok.accepted);
    assert_eq!(resp_ok.item_id, Some(1));
    assert_eq!(resp_ok.queue_depth, Some(1));
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_ok).unwrap())
        .expect("real 200 SteerHttpResponse must validate");

    // 2) Empty text -> real HTTP 422 SteerHttpResponse validated by lyon-contracts.
    let req_empty = cs::SteerHttpRequest {
        turn_id: sid.clone(),
        text: "   ".into(),
        source: Some(cs::SteeringSource::Broker),
        priority: Some(cs::SteeringPriority::UserSteer),
        mode: Some(cs::DeliveryMode::OneAtATime),
    };
    let resp_422 = client.steer_contract(&req_empty).expect("HTTP 422 response");
    assert_eq!(resp_422.status, 422);
    assert!(!resp_422.accepted);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_422).unwrap())
        .expect("real 422 SteerHttpResponse must validate");
    assert_eq!(client.steer("   ".into()), SteerPostResult::Rejected);
    assert!(!client.is_closed());

    // 3) Fill capacity to 16 -> 17th steer returns real HTTP 409 SteerHttpResponse validated by lyon-contracts.
    for i in 1..crate::engine::steering::STEER_CAPACITY {
        assert_eq!(client.steer(format!("fill-{i}")), SteerPostResult::Accepted);
    }
    let resp_409 = client.steer_contract(&req_ok).expect("HTTP 409 response");
    assert_eq!(resp_409.status, 409);
    assert!(!resp_409.accepted);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_409).unwrap())
        .expect("real 409 SteerHttpResponse must validate");

    // 4) Close channel -> real HTTP 410 SteerHttpResponse validated by lyon-contracts & SteerPostResult::Closed.
    channel.close();
    let resp_410 = client.steer_contract(&req_ok).expect("HTTP 410 response");
    assert_eq!(resp_410.status, 410);
    assert!(!resp_410.accepted);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_410).unwrap())
        .expect("real 410 SteerHttpResponse must validate");
    assert_eq!(client.steer("after close".into()), SteerPostResult::Closed);

    stop_pump.store(true, Ordering::Release);
    pump.join().unwrap();
    drop(client);
    let _ = std::fs::remove_file(&desc_path);

    // 5) Legacy host without POST /steer returns HTTP 404 -> graceful Unsupported + canonical 404 fallback contract, NOT closed.
    let legacy_listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let legacy_addr = legacy_listener.local_addr().unwrap();
    let legacy_router = Router::new()
        .route("/health", get(|| async { axum::Json(json!({"session_id": "legacy", "pid": std::process::id(), "version": "0.37.0"})) }))
        .route(
            "/events",
            get(|| async {
                Sse::new(futures_util::stream::pending::<
                    std::result::Result<SseEvent, std::convert::Infallible>,
                >())
            }),
        );
    let legacy_srv = rt.spawn(async move {
        let _ = axum::serve(legacy_listener, legacy_router).await;
    });
    let legacy_dir = std::env::temp_dir().join(format!("lyon-legacy-steer-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&legacy_dir);
    let legacy_desc = legacy_dir.join("legacy.json");
    write_descriptor(
        &legacy_desc,
        &json!({
            "pid": std::process::id(),
            "version": "0.37.0",
            "addr": legacy_addr.to_string(),
            "token": "legacy-tok",
            "session_id": "legacy",
            "started_at": now_secs(),
        }),
    )
    .unwrap();
    let legacy_client = SessionClient::try_attach_at("legacy", &legacy_desc, rt.handle()).unwrap();
    let resp_404 = legacy_client
        .steer_contract(&cs::SteerHttpRequest {
            turn_id: "legacy".into(),
            text: "mid-turn steer".into(),
            source: Some(cs::SteeringSource::Broker),
            priority: Some(cs::SteeringPriority::UserSteer),
            mode: Some(cs::DeliveryMode::OneAtATime),
        })
        .expect("HTTP 404 fallback response");
    assert_eq!(resp_404.status, 404);
    assert!(!resp_404.accepted);
    assert_eq!(resp_404.fallback.as_deref(), Some("queue_next_turn"));
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_404).unwrap())
        .expect("real 404 fallback SteerHttpResponse must validate");
    assert_eq!(
        legacy_client.steer("mid-turn steer".into()),
        SteerPostResult::Unsupported
    );
    assert!(
        !legacy_client.is_closed(),
        "HTTP 404 from an older host must degrade gracefully without closing the session"
    );
    drop(legacy_client);
    legacy_srv.abort();
    let _ = std::fs::remove_dir_all(&legacy_dir);

    // 6) Host command channel closed (cmd_rx dropped) -> steer_handler returns real HTTP 410 SteerHttpResponse.
    let (tx_ev, _) = broadcast::channel(4);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    drop(cmd_rx);
    let dead_state = Arc::new(BrokerState {
        session_id: "dead-turn".into(),
        token: "tok".into(),
        tx: tx_ev,
        cmd_tx,
        snapshot: Mutex::new(HostSnapshot::default()),
        bridge: Mutex::new(None),
        window_restorer: Mutex::new(Arc::new(restore_host_window)),
    });
    let dead_req = Request::builder()
        .method("POST")
        .uri("/steer")
        .header("authorization", "Bearer tok")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            json!({"turn_id": "dead-turn", "text": "late steer"}).to_string(),
        ))
        .unwrap();
    let dead_resp = rt.block_on(steer_handler(State(dead_state), dead_req));
    assert_eq!(dead_resp.status(), StatusCode::GONE);
    let dead_bytes = rt
        .block_on(axum::body::to_bytes(dead_resp.into_body(), 16 * 1024))
        .unwrap();
    let dead_val: Value = serde_json::from_slice(&dead_bytes).unwrap();
    assert_eq!(dead_val["status"], 410);
    assert_eq!(dead_val["accepted"], false);
    validate("steering", "SteerHttpResponse", &dead_val)
        .expect("closed-channel 410 SteerHttpResponse must validate against lyon-contracts");
}


#[test]
fn steer_client_rejects_malformed_and_inconsistent_2xx_responses() {
    use lyon_contracts::generated::steering as cs;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // Cases: (status, body) that MUST NEVER be accepted as SteerPostResult::Accepted.
    let bad_cases: [(&str, StatusCode, &str); 4] = [
        ("malformed-200", StatusCode::OK, "not valid json"),
        ("empty-202", StatusCode::ACCEPTED, ""),
        (
            "mismatched-200-409",
            StatusCode::OK,
            r#"{"status":409,"accepted":false,"error":"queue full"}"#,
        ),
        (
            "inconsistent-200-false",
            StatusCode::OK,
            r#"{"status":200,"accepted":false,"error":"nope"}"#,
        ),
    ];

    for (label, status, body) in bad_cases {
        let body_owned = body.to_owned();
        let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route(
                "/health",
                get(|| async {
                    axum::Json(json!({"session_id": "bad2xx", "pid": std::process::id(), "version": "0.39.1"}))
                }),
            )
            .route(
                "/events",
                get(|| async {
                    Sse::new(futures_util::stream::pending::<
                        std::result::Result<SseEvent, std::convert::Infallible>,
                    >())
                }),
            )
            .route(
                "/steer",
                post(move || {
                    let b = body_owned.clone();
                    async move { (status, b) }
                }),
            );
        let srv = rt.spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let dir = std::env::temp_dir().join(format!("lyon-bad2xx-{label}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let desc = dir.join("bad2xx.json");
        write_descriptor(
            &desc,
            &json!({
                "pid": std::process::id(),
                "version": "0.39.1",
                "addr": addr.to_string(),
                "token": "tok",
                "session_id": "bad2xx",
                "started_at": now_secs(),
            }),
        )
        .unwrap();
        let client = SessionClient::try_attach_at("bad2xx", &desc, rt.handle()).unwrap();
        let req = cs::SteerHttpRequest {
            turn_id: "active".into(),
            text: "pivot".into(),
            source: Some(cs::SteeringSource::Broker),
            priority: Some(cs::SteeringPriority::UserSteer),
            mode: Some(cs::DeliveryMode::OneAtATime),
        };
        let err = client
            .steer_contract(&req)
            .expect_err(&format!("{label}: must reject invalid/inconsistent 2xx payload"));
        assert!(
            matches!(err, SteerClientError::Malformed(_)),
            "{label}: expected Malformed, got {err:?}"
        );
        assert_eq!(
            client.steer("pivot".into()),
            SteerPostResult::Rejected,
            "{label}: high-level steer() must return Rejected, never Accepted"
        );
        assert!(
            !client.is_closed(),
            "{label}: malformed payload must not disconnect the session"
        );
        drop(client);
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn steer_handler_timeout_prevents_post_timeout_late_enqueue() {
    use lyon_contracts::generated::steering as cs;
    use lyon_contracts::validate;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let (tx_ev, _) = broadcast::channel(4);
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let state = Arc::new(BrokerState {
        session_id: "timeout-sess".into(),
        token: "tok".into(),
        tx: tx_ev,
        cmd_tx,
        snapshot: Mutex::new(HostSnapshot::default()),
        bridge: Mutex::new(None),
        window_restorer: Mutex::new(Arc::new(restore_host_window)),
    });
    let req = Request::builder()
        .method("POST")
        .uri("/steer")
        .header("authorization", "Bearer tok")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            json!({"turn_id": "turn_1", "text": "do not duplicate"}).to_string(),
        ))
        .unwrap();

    // Host does NOT pump cmd_rx before the 25ms timeout -> handler returns 410 and cancels admission.
    let resp = rt.block_on(steer_handler_with_timeout(
        state,
        req,
        Duration::from_millis(25),
    ));
    assert_eq!(resp.status(), StatusCode::GONE);
    let bytes = rt
        .block_on(axum::body::to_bytes(resp.into_body(), 16 * 1024))
        .unwrap();
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["status"], 410);
    assert_eq!(val["accepted"], false);
    assert_eq!(val["fallback"], "queue_next_turn");
    validate("steering", "SteerHttpResponse", &val)
        .expect("timeout 410 response must satisfy lyon-contracts");

    // Host now wakes up and pops the stale command -> responder MUST refuse admission (0 items pushed).
    let cmd = cmd_rx.try_recv().expect("queued command");
    let ch = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
    let mut admit_ran = false;
    match cmd {
        RemoteCommand::Steer { prompt, reply, .. } => {
            assert!(reply.is_closed(), "timed-out responder must report is_closed()==true");
            let out = reply.admit_and_respond(|| {
                admit_ran = true;
                let item = ch.push_steer(prompt, crate::engine::SteeringSource::Broker).unwrap();
                cs::SteerHttpResponse {
                    status: 200,
                    accepted: true,
                    item_id: Some(item.id),
                    queue_depth: Some(ch.counts().0 as u32),
                    fallback: None,
                    error: None,
                }
            });
            assert!(out.is_none(), "timed-out steer must not admit late");
        }
        other => panic!("unexpected command: {other:?}"),
    }
    assert!(!admit_ran, "admit closure must never execute after timeout");
    assert_eq!(ch.counts().0, 0, "no late duplicate steer may enter SteeringChannel");
}


#[test]
fn steer_gate_blocks_expired_deadline_and_dropped_http_handler() {
    use lyon_contracts::generated::steering as cs;

    // 1. Server admission timeout must stay strictly shorter than client HTTP timeout.
    assert!(
        STEER_ADMIT_TIMEOUT < CMD_TIMEOUT,
        "server admission deadline ({STEER_ADMIT_TIMEOUT:?}) must be strictly shorter than client CMD_TIMEOUT ({CMD_TIMEOUT:?})"
    );

    // 2. Expired gate deadline refuses admission even while reply_rx is still alive.
    let (responder, _live_rx) = SteerResponder::new_pair(Duration::from_millis(10));
    std::thread::sleep(Duration::from_millis(25));
    assert!(responder.is_closed(), "expired deadline must report is_closed()==true");
    let ch = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
    let mut ran = false;
    let res = responder.admit_and_respond(|| {
        ran = true;
        let item = ch.push_steer("late", crate::engine::SteeringSource::Broker).unwrap();
        cs::SteerHttpResponse {
            status: 200,
            accepted: true,
            item_id: Some(item.id),
            queue_depth: Some(1),
            fallback: None,
            error: None,
        }
    });
    assert!(res.is_none(), "expired gate must refuse admission");
    assert!(!ran, "admit closure must not execute after deadline expiry");
    assert_eq!(ch.counts().0, 0);

    // 3. Dropped/cancelled HTTP handler future triggers SteerCancelGuard and blocks late enqueue.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (tx_ev, _) = broadcast::channel(4);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let state = Arc::new(BrokerState {
            session_id: "drop-sess".into(),
            token: "tok".into(),
            tx: tx_ev,
            cmd_tx,
            snapshot: Mutex::new(HostSnapshot::default()),
            bridge: Mutex::new(None),
            window_restorer: Mutex::new(Arc::new(restore_host_window)),
        });
        let req = Request::builder()
            .method("POST")
            .uri("/steer")
            .header("authorization", "Bearer tok")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                json!({"turn_id": "turn_9", "text": "client disconnected"}).to_string(),
            ))
            .unwrap();

        let mut handler_fut = Box::pin(steer_handler_with_timeout(
            state,
            req,
            Duration::from_secs(30),
        ));
        // Poll handler until it enqueues RemoteCommand::Steer and parks awaiting reply_rx, then drop it.
        let cmd = tokio::select! {
            _ = &mut handler_fut => panic!("handler should stay pending before host responds"),
            received = cmd_rx.recv() => received.expect("command enqueued before client drop"),
        };
        drop(handler_fut); // simulates client TCP disconnect / cancellation

        let ch2 = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
        let mut ran2 = false;
        match cmd {
            RemoteCommand::Steer { prompt, reply, .. } => {
                assert!(reply.is_closed(), "dropped HTTP handler must mark gate closed");
                let out = reply.admit_and_respond(|| {
                    ran2 = true;
                    let item = ch2.push_steer(prompt, crate::engine::SteeringSource::Broker).unwrap();
                    cs::SteerHttpResponse {
                        status: 200,
                        accepted: true,
                        item_id: Some(item.id),
                        queue_depth: Some(1),
                        fallback: None,
                        error: None,
                    }
                });
                assert!(out.is_none(), "dropped HTTP handler must prevent late enqueue");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(!ran2, "admit closure must not execute after handler drop");
        assert_eq!(ch2.counts().0, 0);
    });
}

#[test]
fn approval_duplicate_stale_rejected_and_replay_hides_resolved_request() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dir = std::env::temp_dir().join(format!(
        "lyon-safe02-broker-{}-{}",
        std::process::id(),
        now_secs()
    ));
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let desc = dir.join("sess1.json");
    let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let mut client_a = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    host.publish(WireEvent::State { status: "working".into(), queued: 0, busy: true });
    let aid = host.next_approval_id();
    host.publish(WireEvent::ApprovalRequested {
        id: aid,
        name: "shell".into(),
        summary: "probe".into(),
        rule: None,
        once_only: true,
        sandbox_choice: SandboxChoice::None,
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut saw_live = false;
    while std::time::Instant::now() < deadline && !saw_live {
        while let Some(ev) = client_a.try_recv() {
            saw_live |= matches!(ev, WireEvent::ApprovalRequested { id, .. } if id == aid);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_live, "client A missed the live approval");

    let mut client_b = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut saw_replay = false;
    while std::time::Instant::now() < deadline && !saw_replay {
        while let Some(ev) = client_b.try_recv() {
            saw_replay |= matches!(ev, WireEvent::ApprovalRequested { id, .. } if id == aid);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_replay, "client B did not replay the pending approval");

    let post = |client: &SessionClient, decision: &str| {
        rt.block_on(
            client
                .client
                .post(format!("{}/approve", client.base_url))
                .bearer_auth(&client.token)
                .json(&json!({"id": aid, "decision": decision}))
                .send(),
        )
        .unwrap()
        .status()
    };
    assert_eq!(post(&client_a, "once"), StatusCode::ACCEPTED);
    assert_eq!(post(&client_b, "once"), StatusCode::CONFLICT, "duplicate answer");
    host.publish(WireEvent::ApprovalResolved { id: aid, decision: "once".into() });
    let mut approvals = 0;
    while let Some(cmd) = host.try_recv() {
        if matches!(cmd, RemoteCommand::Approve { id, .. } if id == aid) {
            approvals += 1;
        }
    }
    assert_eq!(approvals, 1, "duplicate decision reached the host");
    host.publish(WireEvent::Prompt { text: "after resolution".into() });
    assert_eq!(post(&client_b, "once"), StatusCode::CONFLICT, "stale id");

    let mut client_c = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut c_events = Vec::new();
    while std::time::Instant::now() < deadline {
        while let Some(ev) = client_c.try_recv() {
            let done = matches!(&ev, WireEvent::Prompt { text } if text == "after resolution");
            c_events.push(ev);
            if done {
                break;
            }
        }
        if c_events.iter().any(|ev| matches!(ev, WireEvent::Prompt { text } if text == "after resolution")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!c_events.iter().any(|ev| matches!(ev, WireEvent::ApprovalRequested { .. })), "{c_events:?}");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_bridge_v1_handshake_gates_and_serves_all_eight_routes() {
    use lyon_contracts::live_session::{
        BridgeHandshakeResponse, LiveDescriptor, LiveEventEnvelope, SessionContextResponse,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let sid = format!("test-bridge-v1-{}", std::process::id());
    let mut host = SessionHost::start(&sid, rt.handle()).unwrap();
    host.set_active_model("bridge-test-model");
    host.publish(WireEvent::Progress(Event::ToolStart {
        call_id: Some("call-1".into()),
        name: "shell".into(),
        title: "Shell".into(),
    }));
    let desc_path = descriptor_path(&sid).unwrap();
    let (addr, token) = read_descriptor(&desc_path, &sid).unwrap();
    let client = reqwest::Client::builder().no_proxy().timeout(CMD_TIMEOUT).build().unwrap();
    let base = format!("http://{addr}");
    let send = |method: reqwest::Method, path: &'static str, body: Option<Value>, auth: bool| {
        rt.block_on(async {
            let mut req = client.request(method, format!("{base}{path}"));
            if let Some(body) = body {
                req = req.json(&body);
            }
            if auth {
                req = req.bearer_auth(&token);
            }
            let resp = req.send().await.unwrap();
            let status = resp.status();
            let (code, text) = (resp.status().as_u16(), resp.text().await.unwrap());
            let _ = status;
            (code, serde_json::from_str(&text).unwrap_or(Value::Null))
        })
    };
    let post = |path: &'static str, body: Value, auth: bool| send(reqwest::Method::POST, path, Some(body), auth);
    let get = |path: &'static str, auth: bool| send(reqwest::Method::GET, path, None, auth);
    let handshake = |min_v: u32, max_v: u32, caps: Vec<&str>| {
        let caps = Value::Array(caps.into_iter().map(|c| Value::String(c.into())).collect());
        post("/v1/handshake", json!({"min_bridge_v": min_v, "max_bridge_v": max_v, "capabilities": caps}), true)
    };

    // Every v1 route except the handshake is gated on a negotiated session.
    assert_eq!(get("/v1/session/context", true).0, 412);
    assert_eq!(get("/v1/events", true).0, 412);
    assert_eq!(post("/v1/prompt", json!({"text": "hi"}), false).0, 412);
    assert_eq!(post("/v1/cancel", json!({}), true).0, 412);

    // Malformed handshakes are rejected outright.
    assert_eq!(handshake(0, 2, vec!["observe"]).0, 400);
    assert_eq!(handshake(3, 2, vec!["observe"]).0, 400);
    assert_eq!(handshake(1, 2, vec![]).0, 400);
    assert_eq!(handshake(1, 2, vec![""]).0, 400);
    assert_eq!(post("/v1/handshake", json!({"min_bridge_v": 1}), true).0, 400);
    assert_eq!(post("/v1/handshake", json!({"min_bridge_v": 1, "max_bridge_v": 2, "capabilities": ["observe"]}), false).0, 401);

    // A window with no overlap negotiates nothing but still answers contract-valid JSON.
    let (code, rejected) = handshake(9, 9, vec!["observe"]);
    assert_eq!(code, 200);
    assert_eq!(rejected["accepted"], false);
    assert_eq!(rejected["negotiated_v"], 2);
    assert_eq!(get("/v1/session/context", true).0, 412, "rejected handshake must not open the gate");

    let (code, body) = handshake(1, 3, vec!["observe", "prompt", "steer", "approve", "cancel", "record", "window_restore", "quantum"]);
    assert_eq!(code, 200);
    lyon_contracts::validate("live_session", "BridgeHandshakeResponse", &body).unwrap();
    let hs: BridgeHandshakeResponse = serde_json::from_value(body.clone()).unwrap();
    assert!(hs.accepted);
    assert_eq!(hs.negotiated_v, 2, "client max 3 negotiates down to host max 2");
    assert_eq!(hs.capabilities.len(), 7, "unknown capability is dropped: {:?}", hs.capabilities);
    assert!(!hs.host_version.is_empty());
    let desc = LiveDescriptor {
        session_id: sid.clone(),
        min_bridge_v: 1,
        max_bridge_v: 2,
        capabilities: hs.capabilities.clone(),
        execution_mode: lyon_contracts::desktop::ExecutionMode::AutoAct,
        hide_mode: "auto".into(),
        remote_relay_url: None,
    };
    lyon_contracts::validate::validate_live_handshake(&desc, &hs).expect("negotiated handshake satisfies the contract");

    // GET /v1/session/context mirrors the live session and still requires the bearer token.
    assert_eq!(get("/v1/session/context", false).0, 401);
    let (code, ctx) = get("/v1/session/context", true);
    assert_eq!(code, 200);
    lyon_contracts::validate("live_session", "SessionContextResponse", &ctx).unwrap();
    let ctx: SessionContextResponse = serde_json::from_value(ctx).unwrap();
    assert_eq!(ctx.session_id, sid);
    assert_eq!(ctx.active_model, "bridge-test-model");
    assert!(!ctx.workspace.is_empty());
    assert!(!ctx.turn_active);

    // GET /v1/events serves the live-session envelope ring.
    assert_eq!(get("/v1/events", false).0, 401);
    let (code, events) = get("/v1/events", true);
    assert_eq!(code, 200);
    let envelopes: Vec<LiveEventEnvelope> =
        events["events"].as_array().unwrap().iter().map(|v| serde_json::from_value(v.clone()).unwrap()).collect();
    assert!(!envelopes.is_empty(), "published progress must surface as a live event");
    for envelope in &envelopes {
        assert_eq!(envelope.session_id, sid);
        assert!(!envelope.event_type.is_empty());
        assert!(serde_json::from_str::<Value>(&envelope.payload_json).is_ok());
    }
    lyon_contracts::validate::validate_live_event_sequence(&envelopes).expect("event envelopes are contract-valid");

    // Live-session record + window-restore validate against contracts and bound their rings.
    let record = json!({"session_id": sid, "action_id": "act-1", "status": "verified", "summary": "opened panel", "timestamp_ms": 1_700_000_000_000u64});
    let (code, recorded) = post("/v1/session/record", record.clone(), true);
    assert_eq!(code, 200);
    assert_eq!(recorded["accepted"], true);
    assert_eq!(recorded["recorded"], 1);
    let mut bad_record = record.clone();
    bad_record["status"] = json!("");
    assert_eq!(post("/v1/session/record", bad_record, true).0, 422);
    let mut foreign = record;
    foreign["session_id"] = json!("other-session");
    assert_eq!(post("/v1/session/record", foreign, true).0, 409);

    let (code, restored) = post("/v1/window/restore", json!({"session_id": sid, "reason": "user returned", "force": true}), true);
    assert_eq!(code, 200);
    assert_eq!(restored["accepted"], true);
    assert_eq!(restored["force"], true);
    assert_eq!(restored["pending"], 1);
    assert_eq!(post("/v1/window/restore", json!({"session_id": sid, "reason": ""}), true).0, 422);

    // Prompt / steer / approve / cancel drive the same host command channel as the legacy routes.
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_pump = seen.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_pump = stop.clone();
    let pump = std::thread::spawn(move || {
        loop {
            let stopping = stop_pump.load(Ordering::Acquire);
            match host.try_recv() {
                Some(RemoteCommand::Steer { reply, .. }) => reply.respond(
                    lyon_contracts::steering::SteerHttpResponse {
                        status: 200,
                        accepted: true,
                        item_id: Some(1),
                        queue_depth: Some(1),
                        fallback: None,
                        error: None,
                    },
                ),
                Some(other) => seen_pump.lock().unwrap().push(format!("{other:?}")),
                None if stopping => break,
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        drop(host);
    });

    assert_eq!(post("/v1/prompt", json!({"text": "hello bridge"}), true).0, 202);
    let (code, steered) = post("/v1/steer", json!({"turn_id": "active", "text": "focus on tests"}), true);
    assert_eq!(code, 200);
    assert_eq!(steered["accepted"], true);
    assert_eq!(post("/v1/approve", json!({"id": 999, "decision": "once"}), true).0, 409);
    assert_eq!(post("/v1/cancel", json!({}), false).0, 401, "cancel still demands the bearer token");
    assert_eq!(post("/v1/cancel", json!({}), true).0, 202);

    // Legacy broker routes are untouched by the v1 additions.
    assert_eq!(get("/health", true).0, 200);
    assert_eq!(post("/prompt", json!({"text": "legacy"}), true).0, 202);
    stop.store(true, Ordering::Release);
    pump.join().unwrap();

    let logged = seen.lock().unwrap().clone();
    assert!(logged.iter().any(|c| c.contains("Submit { prompt: \"hello bridge\"")), "{logged:?}");
    assert!(logged.iter().any(|c| c.contains("Submit { prompt: \"legacy\"")), "{logged:?}");
    assert!(logged.iter().any(|c| c.contains("Cancel")), "{logged:?}");
    let _ = std::fs::remove_file(&desc_path);
}

/// Reads one SSE frame (up to the blank line) from a byte stream.
#[cfg(test)]
async fn read_sse_frame<S, T>(stream: &mut S, buf: &mut Vec<u8>) -> Option<String>
where
    S: futures_util::Stream<Item = Result<T, reqwest::Error>> + Unpin,
    T: AsRef<[u8]>,
{
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
            let frame = String::from_utf8_lossy(&buf[..pos]).into_owned();
            buf.drain(..pos + 2);
            return Some(frame);
        }
        let chunk = tokio::time::timeout(Duration::from_secs(5), stream.next()).await.ok()?;
        buf.extend_from_slice(chunk?.ok()?.as_ref());
    }
}

#[cfg(test)]
fn v1_test_host(sid: &str) -> (tokio::runtime::Runtime, SessionHost, String, String, PathBuf) {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let host = SessionHost::start(sid, rt.handle()).unwrap();
    let desc_path = descriptor_path(sid).unwrap();
    let (addr, token) = read_descriptor(&desc_path, sid).unwrap();
    (rt, host, format!("http://{addr}"), token, desc_path)
}

#[test]
fn v1_events_streams_live_sse_frames_and_keeps_json_compat() {
    let sid = format!("test-v1-sse-{}", std::process::id());
    let (rt, host, base, token, desc_path) = v1_test_host(&sid);
    host.set_active_model("sse-model");
    let client = reqwest::Client::builder().no_proxy().timeout(CMD_TIMEOUT).build().unwrap();
    rt.block_on(async {
        let hs = client
            .post(format!("{base}/v1/handshake"))
            .bearer_auth(&token)
            .json(&json!({"min_bridge_v": 1, "max_bridge_v": 2, "capabilities": ["observe"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(hs.status().as_u16(), 200);
    });
    host.publish(WireEvent::Progress(Event::ToolStart {
        call_id: Some("replay-1".into()),
        name: "shell".into(),
        title: "Shell".into(),
    }));

    // A caller that asks for JSON still gets the envelope ring.
    let legacy = rt.block_on(async {
        client
            .get(format!("{base}/v1/events"))
            .bearer_auth(&token)
            .header("accept", "application/json")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    assert!(legacy.contains("\"events\"") && legacy.contains("tool_start"), "{legacy}");

    let stream_client = reqwest::Client::builder().no_proxy().build().unwrap();
    rt.block_on(async {
        let resp = stream_client
            .get(format!("{base}/v1/events"))
            .bearer_auth(&token)
            .header("accept", "text/event-stream")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let headers = resp.headers().clone();
        assert!(headers["content-type"].to_str().unwrap().starts_with("text/event-stream"), "{headers:?}");
        assert_eq!(headers["cache-control"], "no-cache");
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        // 1. The ring is replayed as `id:` / `event:` / `data:` frames.
        let replay = read_sse_frame(&mut stream, &mut buf).await.expect("replay frame");
        assert!(replay.contains("event: tool_start"), "{replay}");
        assert!(replay.lines().any(|l| l.strip_prefix("id: ").is_some_and(|v| v.parse::<u64>().is_ok())), "{replay}");
        assert!(replay.contains("\"call_id\":\"replay-1\""), "{replay}");
        // 2. An event published after the connect arrives live on the same stream.
        host.publish(WireEvent::Line { text: "live-after-connect".into() });
        let live = read_sse_frame(&mut stream, &mut buf).await.expect("live frame");
        assert!(live.contains("event: line"), "{live}");
        let data = live.lines().find_map(|l| l.strip_prefix("data: ")).expect("data line");
        let payload: Value = serde_json::from_str(data).unwrap();
        assert_eq!(payload["type"], "line");
        assert_eq!(payload["text"], "live-after-connect");
    });
    // `?stream=1` opens the same stream without an Accept header.
    rt.block_on(async {
        let resp = stream_client
            .get(format!("{base}/v1/events?stream=1"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        host.publish(WireEvent::Line { text: "stream-query".into() });
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        let mut seen = String::new();
        while let Some(frame) = read_sse_frame(&mut stream, &mut buf).await {
            seen.push_str(&frame);
            if seen.contains("stream-query") {
                break;
            }
        }
        assert!(seen.contains("event: line") && seen.contains("stream-query"), "{seen}");
    });
    drop(host);
    let _ = std::fs::remove_file(&desc_path);
}

#[test]
fn v1_window_restore_runs_host_restorer_and_streams_outcome() {
    use lyon_contracts::live_session::WindowRestoreRequest;
    let sid = format!("test-window-restore-{}", std::process::id());
    let (rt, host, base, token, desc_path) = v1_test_host(&sid);
    let calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    host.set_window_restorer(Arc::new(move |request: &WindowRestoreRequest| {
        recorded.lock().unwrap().push((request.reason.clone(), request.force.unwrap_or(false)));
        WindowRestoreOutcome::new(true, "test-restorer", "panel mapped")
    }));
    let client = reqwest::Client::builder().no_proxy().timeout(CMD_TIMEOUT).build().unwrap();
    rt.block_on(async {
        let hs = client
            .post(format!("{base}/v1/handshake"))
            .bearer_auth(&token)
            .json(&json!({"min_bridge_v": 1, "max_bridge_v": 2, "capabilities": ["window_restore"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(hs.status().as_u16(), 200);
    });
    let stream_client = reqwest::Client::builder().no_proxy().build().unwrap();
    rt.block_on(async {
        let resp = stream_client
            .get(format!("{base}/v1/events"))
            .bearer_auth(&token)
            .header("accept", "text/event-stream")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        // A foreign session id is refused before the host restorer runs.
        let foreign = client
            .post(format!("{base}/v1/window/restore"))
            .bearer_auth(&token)
            .json(&json!({"session_id": "other-session", "reason": "nope"}))
            .send()
            .await
            .unwrap();
        assert_eq!(foreign.status().as_u16(), 409);
        assert!(calls.lock().unwrap().is_empty(), "409 must not restore anything");

        let resp = client
            .post(format!("{base}/v1/window/restore"))
            .bearer_auth(&token)
            .json(&json!({"session_id": sid, "reason": "user returned", "force": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
        assert_eq!(body["accepted"], true);
        assert_eq!(body["restored"], true, "the response reports what the restorer did: {body}");
        assert_eq!(body["backend"], "test-restorer");
        assert_eq!(body["detail"], "panel mapped");
        assert_eq!(body["pending"], 1);
        assert_eq!(calls.lock().unwrap().as_slice(), [("user returned".to_owned(), true)]);

        // The real outcome is also pushed to subscribers as a live SSE frame.
        let frame = read_sse_frame(&mut stream, &mut buf).await.expect("window_restored frame");
        assert!(frame.contains("event: window_restored"), "{frame}");
        let data = frame.lines().find_map(|l| l.strip_prefix("data: ")).expect("data line");
        let payload: Value = serde_json::from_str(data).unwrap();
        assert_eq!(payload["type"], "window_restored");
        assert_eq!(payload["restored"], true);
        assert_eq!(payload["reason"], "user returned");
        assert_eq!(payload["force"], true);
        let parsed = WireEvent::from_json(&payload).expect("window_restored round-trips");
        assert_eq!(parsed.to_json()["type"], "window_restored");
    });

    // The default OS restorer answers with a structured outcome instead of claiming success.
    let outcome = restore_host_window(&WindowRestoreRequest {
        session_id: sid.clone(),
        reason: "smoke".into(),
        force: None,
    });
    assert!(!outcome.backend.is_empty() && !outcome.detail.is_empty(), "{outcome:?}");
    drop(host);
    let _ = std::fs::remove_file(&desc_path);
}
