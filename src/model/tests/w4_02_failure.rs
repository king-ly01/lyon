use super::*;
use super::tests::{event, server, server_sequence};
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[test]
fn model03_retry_jitter_is_injectable_bounded_and_never_shortens_wait() {
    let base = Duration::from_millis(800);
    let cap = Duration::from_millis(100);
    let mut saw_spread = false;
    for sample in 0..64u64 {
        let wait = jittered(base, sample, cap);
        assert!(wait >= base && wait <= base + cap, "{wait:?}");
        saw_spread |= wait > base;
    }
    assert!(saw_spread && jittered(Duration::ZERO, 9, cap) == Duration::ZERO);
}

#[test]
fn model10_account_scope_probe_and_vision_ids_isolate_credentials() {
    let base = "http://127.0.0.1:12345/v1";
    let a = Model::without_proxy(base, Some("secret-alpha".into()), "same-model").unwrap();
    let b = Model::without_proxy(base, Some("secret-beta".into()), "same-model").unwrap();
    let anon = Model::without_proxy(base, None, "same-model").unwrap();
    assert_ne!(a.account_scope(), b.account_scope());
    assert_ne!(a.account_scope(), anon.account_scope());
    let probe_a = probe_id("", &a.name, a.url.as_str(), a.api, &a.account_scope());
    let probe_b = probe_id("", &b.name, b.url.as_str(), b.api, &b.account_scope());
    for id in [a.account_scope(), a.vision_id(), probe_a.clone(), a.diagnostic_name(), a.diagnostic_profile()] {
        assert!(!id.contains("secret-alpha") && !id.contains("secret-beta"), "credential leaked in diagnostic: {id}");
    }
    assert_ne!(a.vision_id(), b.vision_id());
    assert_ne!(probe_a, probe_b);
    let switched = a.reconfigure(Api::Responses, a.options.clone()).unwrap();
    assert_ne!(switched.vision_id(), a.vision_id(), "protocol switch must not inherit another capability bucket");
    let restored = switched.reconfigure(a.api, a.options.clone()).unwrap();
    assert_eq!(restored.vision_id(), a.vision_id(), "restoring the same configuration restores its isolated bucket");
}

#[test]
fn model06_non_retryable_failure_cannot_switch_from_text_alone() {
    let failure: Box<dyn std::error::Error + Send + Sync> =
        FinalFailure { text: "model HTTP 503: try another".into(), retryable: false }.into();
    assert!(switchable_error(&*failure).is_none(), "typed refusal suppresses fallback");
    let quota: Box<dyn std::error::Error + Send + Sync> =
        FinalFailure { text: "model HTTP 429: quota exhausted".into(), retryable: true }.into();
    assert!(switchable_error(&*quota).is_some());
    for text in ["model HTTP 400: unsupported reasoning_effort", "model HTTP 422: unknown stream_options"] {
        let refusal: Box<dyn std::error::Error + Send + Sync> =
            FinalFailure { text: text.into(), retryable: false }.into();
        assert!(switchable_error(&*refusal).is_none(), "{text} must not fall back");
    }
}

#[tokio::test]
async fn model06_typed_refusal_blocks_protocol_downgrade_and_usage_adaptation() {
    let refused = br#"{"error":{"message":"refused","retryable":false}}"#.to_vec();
    let (base, requests, count, handle) = server_sequence(vec![("404 Not Found", refused)]);
    let responses = Model::configure(&base, None, "protocol", true, Api::Responses).unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let error = responses.complete(&[], &[], &tx).await.unwrap_err().to_string();
    handle.join().unwrap();
    assert!(error.contains("refused"), "original refusal survives: {error}");
    assert_eq!(count.load(Ordering::SeqCst), 1, "404 refusal must not downgrade protocol");
    assert!(requests.try_recv().unwrap().starts_with("POST /v1/responses"));

    let (base, requests, count, handle) = server_sequence(vec![
        ("400 Bad Request", br#"{"error":{"message":"unknown parameter stream_options","retryable":false}}"#.to_vec()),
    ]);
    let chat = Model::new(&base, None, "usage").unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let error = chat.complete(&[], &[], &tx).await.unwrap_err().to_string();
    handle.join().unwrap();
    assert!(error.contains("unknown parameter"), "original refusal survives: {error}");
    assert_eq!(count.load(Ordering::SeqCst), 1, "usage-option adaptation must not bypass retryable:false");
    assert!(requests.try_recv().unwrap().starts_with("POST /v1/chat/completions"));
}

#[tokio::test]
async fn model06_typed_refusal_is_non_retryable_and_feeds_account_gate() {
    for (status, body) in [
        ("404 Not Found", r#"{"error":{"message":"missing","retryable":false}}"#),
        ("400 Bad Request", r#"{"error":{"message":"unsupported stream_options","retryable":false}}"#),
        ("401 Unauthorized", r#"{"error":{"message":"bad key","retryable":false}}"#),
        ("429 Too Many Requests", r#"{"error":{"message":"quota","type":"insufficient_quota","retryable":false}}"#),
        ("503 Service Unavailable", r#"{"error":{"message":"down","retryable":false}}"#),
    ] {
        let (base, _requests, _count, handle) = server_sequence(vec![(status, body.as_bytes().to_vec())]);
        let mut model = Model::new(&base, None, "refused").unwrap();
        let gate = crate::scheduler::Gate::new(crate::scheduler::Policy::default());
        model.provider = Some(gate.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let error = model.complete(&[], &[], &tx).await.unwrap_err();
        handle.join().unwrap();
        assert_eq!(switchable_error(&*error), None, "{status} refusal must not fall back");
        let failure = error.downcast_ref::<FinalFailure>().expect("typed final failure");
        assert!(!failure.retryable, "{status} refusal stays non-retryable");
        assert!(tokio::time::timeout(Duration::from_millis(20), gate.acquire_paced()).await.is_err(), "{status} must throttle its account gate");
    }
}

#[tokio::test]
async fn model06_failed_remote_stream_feeds_gate_and_settles_reported_usage() {
    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
        "event: error\ndata: {\"error\":{\"message\":\"upstream broke\"}}\n\n"
    );
    let (base, _requests, _count, handle) = server_sequence(vec![("200 OK", body.as_bytes().to_vec())]);
    let mut model = Model::new(&base, None, "stream-failure").unwrap();
    let gate = crate::scheduler::Gate::new(crate::scheduler::Policy::default());
    model.provider = Some(gate.clone());
    let states = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = states.clone();
    let budget = crate::scheduler::Budget(
        crate::scheduler::Policy::default(),
        Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
            persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                Ok(())
            })),
            ..crate::scheduler::Spend::default()
        })),
        Arc::default(),
        None,
    );
    model.budget = Some(budget.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
    handle.join().unwrap();
    assert!(error.contains("upstream broke"), "{error}");
    {
        let spend = budget.1.lock().unwrap();
        assert_eq!((spend.requests, spend.tokens, spend.in_flight), (1, 5, 0));
    }
    assert_eq!(states.lock().unwrap().last().unwrap(), &(1, 5, 0, "settled"));
    assert!(tokio::time::timeout(Duration::from_millis(20), gate.acquire_paced()).await.is_err(), "failed stream throttles the gate");
}

#[tokio::test]
async fn model06_error_replies_settle_reported_usage() {
    let cases: [(&'static [u8], Api, &'static str, u64); 2] = [
        (
            br#"{"error":{"message":"denied"},"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}}"#,
            Api::Chat,
            "model returned an error",
            5,
        ),
        (
            br#"{"status":"failed","error":{"message":"denied"},"usage":{"input_tokens":4,"output_tokens":1,"total_tokens":5}}"#,
            Api::Responses,
            "incomplete or rejected",
            5,
        ),
    ];
    for (body, api, expected, tokens) in cases {
        let (base, _requests, handle) = server("200 OK", "application/json", body, false);
        let mut model = Model::configure(&base, None, "error-usage", false, api).unwrap();
        let states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = states.clone();
        let budget = crate::scheduler::Budget(
            crate::scheduler::Policy::default(),
            Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
                persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                    recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                    Ok(())
                })),
                ..crate::scheduler::Spend::default()
            })),
            Arc::default(),
            None,
        );
        model.budget = Some(budget.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        handle.join().unwrap();
        assert!(error.contains(expected), "{error}");
        let spend = budget.1.lock().unwrap();
        assert_eq!((spend.requests, spend.tokens, spend.in_flight), (1, tokens, 0));
        assert_eq!(states.lock().unwrap().last().unwrap().3, "settled");
    }
}

#[tokio::test]
async fn model06_first_delta_failure_settles_reported_usage() {
    let truncated = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4}}]}\n\n".to_vec();
    let ok = format!("{}data: [DONE]\r\n\r\n", event(json!({"content":"ok"}), json!("stop"))).into_bytes();
    let (base, _requests, _count, handle) = server_sequence(vec![("200 OK", truncated), ("200 OK", ok)]);
    let mut model = Model::configure(&base, None, "first-delta-usage", false, Api::Chat).unwrap();
    let states = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = states.clone();
    let budget = crate::scheduler::Budget(
        crate::scheduler::Policy::default(),
        Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
            persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                Ok(())
            })),
            ..crate::scheduler::Spend::default()
        })),
        Arc::default(),
        None,
    );
    model.budget = Some(budget.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let reply = model.complete(&[], &[], &tx).await.unwrap();
    handle.join().unwrap();
    assert_eq!(reply, json!({"role":"assistant","content":"ok"}));
    let spend = budget.1.lock().unwrap();
    assert_eq!((spend.requests, spend.tokens, spend.in_flight), (2, 4, 0));
    assert_eq!(states.lock().unwrap().last().unwrap().3, "settled");
}

/// A native stream that fails after it already reported usage settles those tokens: an
/// interruption and a terminal stream error are final, so refunding them would
/// undercount the provider's billing.
#[tokio::test]
async fn model06_native_stream_faults_after_output_settle_observed_usage() {
    let prefix = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
    );
    let error_event = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"upstream broke\"}}\n\n";
    let cases: [(&'static str, String, &'static str); 2] = [
        ("cut", prefix.to_owned(), "model response interrupted"),
        ("200 OK", format!("{prefix}{error_event}"), "upstream broke"),
    ];
    for (status, body, expected) in cases {
        let (base, _requests, _count, handle) =
            server_sequence(vec![(status, body.into_bytes())]);
        let mut model = Model::configure_with(
            &base,
            Some("sk-ant-fixture".to_owned()),
            "claude-sonnet-4-5",
            true,
            Api::Anthropic,
            Options::default(),
        )
        .unwrap();
        let states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = states.clone();
        let budget = crate::scheduler::Budget(
            crate::scheduler::Policy::default(),
            Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
                persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                    recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                    Ok(())
                })),
                ..crate::scheduler::Spend::default()
            })),
            Arc::default(),
            None,
        );
        model.budget = Some(budget.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let history = [json!({"role":"user","content":"hi"})];
        let error = model.complete(&history, &[], &tx).await.unwrap_err();
        handle.join().unwrap();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(
            error
                .downcast_ref::<StreamFailure>()
                .is_some_and(|failure| failure.remote && failure.usage.total() == 11),
            "{status}: {error}"
        );
        let spend = budget.1.lock().unwrap();
        assert_eq!((spend.requests, spend.tokens, spend.in_flight), (1, 11, 0), "{status}");
        assert_eq!(states.lock().unwrap().last().unwrap().3, "settled");
    }
}

/// A native stream whose `message_start` reported usage and that then failed before
/// any output delta settles those tokens too: the error is final, so refunding them
/// would undercount the provider's billing.
#[tokio::test]
async fn model06_native_stream_faults_before_output_settle_observed_usage() {
    let body = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\n\n",
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"upstream broke\"}}\n\n",
    );
    let (base, _requests, count, handle) = server_sequence(vec![("200 OK", body.as_bytes().to_vec())]);
    let mut model = Model::configure_with(
        &base,
        Some("sk-ant-fixture".to_owned()),
        "claude-sonnet-4-5",
        true,
        Api::Anthropic,
        Options::default(),
    )
    .unwrap();
    let states = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = states.clone();
    let budget = crate::scheduler::Budget(
        crate::scheduler::Policy::default(),
        Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
            persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                Ok(())
            })),
            ..crate::scheduler::Spend::default()
        })),
        Arc::default(),
        None,
    );
    model.budget = Some(budget.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let history = [json!({"role":"user","content":"hi"})];
    let error = model.complete(&history, &[], &tx).await.unwrap_err();
    handle.join().unwrap();
    assert!(error.to_string().contains("upstream broke"), "{error}");
    assert!(
        error
            .downcast_ref::<StreamFailure>()
            .is_some_and(|failure| failure.remote && failure.usage.total() == 15),
        "{error}"
    );
    let spend = budget.1.lock().unwrap();
    assert_eq!((spend.requests, spend.tokens, spend.in_flight), (1, 15, 0));
    assert_eq!(states.lock().unwrap().last().unwrap(), &(1, 15, 0, "settled"));
    assert_eq!(count.load(Ordering::SeqCst), 1, "an error event never retries");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model06_remote_failure_publishes_cooldown_before_releasing_provider_slot() {
    let mut body = Vec::new();
    for _ in 0..20 {
        body.extend_from_slice(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}\n\n");
    }
    body.extend_from_slice(b"event: error\ndata: {\"error\":{\"message\":\"upstream broke\"}}\n\n");
    let (base, _requests, handle) = server("200 OK", "text/event-stream", &body, true);
    let mut first = Model::configure(&base, None, "cooldown-race", true, Api::Chat).unwrap();
    let gate = crate::scheduler::Gate::new_provider(crate::scheduler::Policy::default());
    first.provider = Some(gate.clone());
    let second = first.clone();
    let (tx, _rx) = tokio::sync::mpsc::channel(128);
    let first_task = tokio::spawn(async move { first.complete(&[], &[], &tx).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let competing = tokio::spawn(async move {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        second.complete(&[], &[], &tx).await
    });
    assert!(first_task.await.unwrap().is_err());
    let early = tokio::time::timeout(Duration::from_millis(150), competing).await;
    if let Ok(joined) = early {
        handle.join().unwrap();
        panic!("competing request started before cooldown was published: {joined:?}");
    }
    handle.join().unwrap();
}

#[tokio::test]
async fn model10_protocol_fallback_expires_and_failed_fallback_is_not_cached() {
    let (base, requests, _count, handle) = server_sequence(vec![
        ("404 Not Found", br#"{\"error\":{\"message\":\"missing\"}}"#.to_vec()),
        ("400 Bad Request", br#"{\"error\":{\"message\":\"bad fallback\",\"retryable\":false}}"#.to_vec()),
        ("404 Not Found", br#"{\"error\":{\"message\":\"still missing\"}}"#.to_vec()),
    ]);
    let model = Model::configure(&base, None, "fallback", true, Api::Responses).unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let _ = model.complete(&[], &[], &tx).await.unwrap_err();
    assert_eq!(model.effective_api(), Api::Responses, "rejected fallback must not be cached");
    let _ = model.complete(&[], &[], &tx).await.unwrap_err();
    handle.join().unwrap();
    let first = requests.recv().unwrap();
    let second = requests.recv().unwrap();
    let third = requests.recv().unwrap();
    assert!(first.starts_with("POST /v1/responses"), "{first}");
    assert!(second.starts_with("POST /v1/chat/completions"), "{second}");
    assert!(third.starts_with("POST /v1/responses"), "unvalidated Chat fallback must reprobe: {third}");

    let (base, requests, _count, handle) = server_sequence(vec![
        ("404 Not Found", br#"{\"error\":{\"message\":\"missing\"}}"#.to_vec()),
        ("200 OK", format!("{}data: [DONE]\r\n\r\n", event(json!({"content":"ok"}), json!("stop"))).into_bytes()),
        ("404 Not Found", br#"{\"error\":{\"message\":\"reprobe\"}}"#.to_vec()),
    ]);
    let model = Model::configure(&base, None, "fallback-ok", true, Api::Responses).unwrap();
    let reply = model.complete(&[], &[], &tx).await.unwrap();
    assert_eq!(reply, json!({"role":"assistant","content":"ok"}));
    assert_eq!(model.effective_api(), Api::Chat, "validated fallback is cached");
    *model.api_fallback.lock().unwrap() = Some(Instant::now() - API_FALLBACK_TTL - Duration::from_secs(1));
    assert_eq!(model.effective_api(), Api::Responses, "expired cache reprobes Responses");
    let _ = model.complete(&[], &[], &tx).await.unwrap_err();
    handle.join().unwrap();
    assert!(requests.recv().unwrap().starts_with("POST /v1/responses"));
    assert!(requests.recv().unwrap().starts_with("POST /v1/chat/completions"));
    assert!(requests.recv().unwrap().starts_with("POST /v1/responses"));
}
