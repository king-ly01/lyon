use super::*;

#[test]
fn responses_retry_boundary_checks_all_calls() {
    let mut decoder = Decoder { api: Api::Responses, ..Default::default() };
    for (i, (id, name, args)) in [(" ", "read", "{}"), ("b", "", "{}"),
        ("c", "read", "[]"), ("d", "read", "{")].into_iter().enumerate() {
        decoder.calls.insert(i, json!({"id":id,"function":{"name":name,"arguments":args}}));
        assert!(!decoder.attempt_committed());
    }
    decoder.calls.get_mut(&3).unwrap()["function"]["arguments"] = json!("{}");
    assert!(decoder.attempt_committed());
    decoder.calls.clear();
    decoder.emitted = true;
    assert!(decoder.attempt_committed());
}

#[tokio::test]
async fn max_tool_calls_boundary_consistent_rb4() {
    let cap = crate::engine::MAX_TOOL_CALLS;
    // One cap, two boundaries: the decoder accepts the index of the last call a full
    // batch may hold and refuses the next one, which is the single call over the limit
    // the executor refuses — so a batch of exactly `cap` calls runs, and no more.
    assert!(crate::engine::tool_call_index_in_cap(cap as u64 - 1));
    assert!(!crate::engine::tool_call_index_in_cap(cap as u64));
    assert!(crate::engine::tool_batch_in_cap(cap));
    assert!(!crate::engine::tool_batch_in_cap(cap + 1));
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let mut decoder = Decoder::default();
    let chunk = |index: usize| {
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":index,"id":"c","type":"function","function":{"name":"read_file","arguments":"{}"}}
        ]}}]})
        .to_string()
    };
    decoder.data = chunk(cap - 1);
    decoder.event(&tx).await.unwrap();
    assert!(decoder.calls.contains_key(&(cap - 1)));
    decoder.data = chunk(cap);
    let error = decoder.event(&tx).await.unwrap_err().to_string();
    assert!(error.contains("invalid tool index"), "{error}");
    assert_eq!(decoder.calls.len(), 1, "the refused call is not recorded");
}

#[test]
fn authenticated_http_is_local_only() {
    assert!(Model::new("http://example.org/v1", Some("fake".into()), "test").is_err());
    assert!(Model::new("http://[::1]/v1", Some("fake".into()), "test").is_ok());
    assert!(
        Model::without_proxy("http://example.org/v1", Some("fake".into()), "test").is_err()
    );
    assert!(Model::without_proxy("http://[::1]/v1", Some("fake".into()), "test").is_ok());
}

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

#[test]
fn max_retries_can_only_reduce_the_default_budget() {
    for (value, expected) in [
        (None, 6),
        (Some(""), 6),
        (Some("invalid"), 6),
        (Some("-1"), 6),
        (Some("0"), 0),
        (Some(" 3 "), 3),
        (Some("6"), 6),
        (Some("7"), 6),
        (Some("18446744073709551616"), 6),
    ] {
        assert_eq!(parse_max_retries(value), expected, "{value:?}");
    }
}

#[test]
fn retry_after_seconds_respect_backoff_and_cap() {
    let backoff = Duration::from_secs(4);
    for (value, secs) in [
        (None, 4),
        (Some(""), 4),
        (Some("invalid"), 4),
        (Some("-1"), 4),
        (Some("0"), 4),
        (Some("3"), 4),
        (Some(" 21 "), 21),
        (Some("30"), 30),
        (Some("31"), 30),
        (Some("18446744073709551615"), 30),
    ] {
        let wait = retry_delay(value, SystemTime::UNIX_EPOCH, backoff);
        assert_eq!(wait, Duration::from_secs(secs), "{value:?}");
    }
}

#[test]
fn retry_after_dates_are_relative_to_now_with_the_same_bounds() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
    for (date, secs) in [
        ("Thu, 01 Jan 1970 00:00:09 GMT", 4),
        ("Thu, 01 Jan 1970 00:00:10 GMT", 4),
        ("Thu, 01 Jan 1970 00:00:12 GMT", 4),
        ("Thu, 01 Jan 1970 00:00:35 GMT", 25),
        ("Thu, 01 Jan 1970 00:00:41 GMT", 30),
    ] {
        let wait = retry_delay(Some(date), now, Duration::from_secs(4));
        assert_eq!(wait, Duration::from_secs(secs), "{date}");
    }
}

#[test]
fn streaming_idle_timeout_accepts_only_seconds_in_range() {
    for (value, secs) in [
        (None, 300),
        (Some(""), 300),
        (Some("invalid"), 300),
        (Some("-1"), 300),
        (Some("0"), 300),
        (Some("1"), 1),
        (Some(" 123 "), 123),
        (Some("3600"), 3600),
        (Some("3601"), 300),
        (Some("18446744073709551616"), 300),
    ] {
        assert_eq!(parse_idle_timeout(value), Duration::from_secs(secs), "{value:?}");
    }
}

#[tokio::test]
async fn header_timeout_exhausts_retries_and_is_safe_and_switchable() {
    // TCP connects, but the listener never sends response headers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/private-path", listener.local_addr().unwrap());
    let mut model = Model::without_proxy(&base, Some("secret-key".into()), "test").unwrap();
    model.idle_read_timeout = Duration::from_secs(1);
    model.client = build_streaming_client(&model.url, true, true, model.idle_read_timeout).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(RETRY_LIMIT + 1);
    let error = tokio::time::timeout(Duration::from_secs(12), model.complete(&[], &[], &tx))
        .await
        .unwrap()
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "model request failed: timeout waiting for response headers (1s; try increasing LYON_MODEL_IDLE_SECS)"
    );
    for attempt in 1..=RETRY_LIMIT {
        assert_eq!(rx.try_recv().unwrap(), Event::Retry {
            attempt, max: RETRY_LIMIT, reason: error.clone(),
        });
    }
    assert_eq!(switchable(&error), Some(Switch::Unavailable));
}

#[tokio::test]
async fn send_connection_and_other_failures_are_safe_and_switchable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/private-path", listener.local_addr().unwrap());
    drop(listener);
    let (tx, _rx) = tokio::sync::mpsc::channel(RETRY_LIMIT + 1);
    for (key, expected) in [("secret-key", CONNECT_FAILED), ("invalid\nkey", REQUEST_FAILED)] {
        let model = Model::without_proxy(&base, Some(key.into()), "test").unwrap();
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        assert_eq!(error, expected);
        assert_eq!(switchable(&error), Some(Switch::Unavailable));
    }
    assert_eq!(switchable(CONNECT_TIMEOUT), Some(Switch::Unavailable));
    assert_eq!(switchable("model response interrupted"), None);
}

pub(super) fn server(
    status: &str,
    content_type: &str,
    body: &[u8],
    fragmented: bool,
) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let body = body.to_vec();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_nodelay(true).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0u8];
        while !request.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        let headers_in = String::from_utf8(request.clone()).unwrap();
        let length: usize = headers_in
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap_or(0);
        let mut data = vec![0; length];
        socket.read_exact(&mut data).unwrap();
        request.extend_from_slice(&data);
        tx.send(String::from_utf8(request).unwrap()).unwrap();
        if socket.write_all(headers.as_bytes()).is_err() {
            return;
        }
        if fragmented {
            for byte in body {
                if socket.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_micros(100));
            }
        } else {
            let _ = socket.write_all(&body);
        }
    });
    (base, rx, handle)
}

pub(super) fn event(delta: Value, finish: Value) -> String {
    format!(
        "data: {}\r\n\r\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    )
}

#[tokio::test]
async fn responses_stream_and_json_agree_without_duplicate_text_or_calls() {
    let call = json!({"type":"function_call","name":"lookup","arguments":"{}","call_id":"c"});
    let response = json!({"status":"completed","error":null,"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":6},"output":[
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"你好"}]},call
    ]});
    let stream = [
        json!({"type":"response.created"}),
        json!({"type":"response.output_text.delta","delta":"你"}),
        json!({"type":"response.output_text.delta","delta":"好"}),
        json!({"type":"response.output_text.done","text":"你好"}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":response}),
    ]
    .into_iter()
    .map(|v| format!("data: {v}\r\n\r\n"))
    .collect::<String>();
    for (mime, body) in [
        ("text/event-stream", stream),
        ("application/json", response.to_string()),
    ] {
        let (base, _request, handle) = server("200 OK", mime, body.as_bytes(), true);
        let model = Model::configure(&base, None, "test", true, Api::Responses).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let (message, usage) = model.complete_with_usage(&[], &[], &tx).await.unwrap();
        assert_eq!(
            usage,
            Usage {
                prompt: 3,
                completion: 2,
                total: 6, ..Default::default() }
        );
        assert_eq!(
            message,
            json!({"role":"assistant","content":"你好","tool_calls":[{"type":"function","id":"c","function":{"name":"lookup","arguments":"{}"}}]})
        );
        if mime == "text/event-stream" {
            assert_eq!(rx.try_recv().unwrap(), Event::Delta("你".into()));
            assert_eq!(rx.try_recv().unwrap(), Event::Delta("好".into()));
        } else {
            assert_eq!(rx.try_recv().unwrap(), Event::Delta("你好".into()));
        }
        assert!(rx.try_recv().is_err());
        handle.join().unwrap();
    }
}

#[tokio::test]
async fn responses_reject_failures_truncation_and_reflected_credentials() {
    for body in [
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"x\",\"arguments\":\"{}\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"fixture-secret\"}}}\n\n",
        "data: {\"type\":\"response.incomplete\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"status\":\"incomplete\",\"call_id\":\"c\",\"name\":\"x\",\"arguments\":\"{}\"}]}}\n\n",
        "data: {\"type\":\"error\",\"message\":\"fixture-secret\"}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\ndata: [DONE]\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"fixture-\"}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"secret\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"fixture-secret\",\"arguments\":\"{}\"}]}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"x\",\"arguments\":\"[]\"}]}}\n\n",
    ] {
        let (base, _request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), false);
        let model = Model::configure(
            &base,
            Some("fixture-secret".into()),
            "test",
            false,
            Api::Responses,
        )
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        assert!(!error.contains("fixture"));
        while let Ok(event) = rx.try_recv() {
            assert_eq!(event, Event::Delta("partial".into()));
        }
        handle.join().unwrap();
    }
}

#[tokio::test]
async fn reasoning_stream_preserves_fragments_and_stops_at_first_output() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut decoder = Decoder {
        thought: Some(Thought::new(true, std::time::Instant::now())),
        ..Decoder::default()
    };
    for field in [
        "reasoning_content",
        "reasoning_content",
        "reasoning",
        "thinking",
    ] {
        let part = format!("{field} {} {}", "A".repeat(120), "中".repeat(111));
        decoder.data = json!({"choices":[{"index":0,"delta":{field:part}}]}).to_string();
        decoder.event(&tx).await.unwrap();
        assert_eq!(rx.try_recv().unwrap(), Event::Thinking(part));
    }
    decoder.data =
        json!({"choices":[{"index":0,"delta":{"content":"正文"},"finish_reason":"stop"}]})
            .to_string();
    decoder.event(&tx).await.unwrap();
    assert!(matches!(rx.try_recv(), Ok(Event::Thought(_))));
    assert_eq!(rx.try_recv().unwrap(), Event::Delta("正文".into()));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn silent_wait_ignores_empty_tool_arrays_and_role() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut decoder = Decoder {
        thought: Some(Thought::new(
            false,
            std::time::Instant::now() - Duration::from_millis(301),
        )),
        ..Decoder::default()
    };
    decoder.data=json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"","tool_calls":[]}}]}).to_string();
    decoder.event(&tx).await.unwrap();
    assert!(rx.try_recv().is_err());
    decoder.data=json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"read","type":"function","function":{"name":"read_file","arguments":"{}"}}]}}]}).to_string();
    decoder.event(&tx).await.unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(Event::Thought(thought)) if thought.elapsed>=Duration::from_millis(300))
    );
}

#[tokio::test]
async fn hidden_reasoning_stream_reports_token_estimate_without_text() {
    let body = format!(
        "{}{}data: [DONE]\r\n\r\n",
        event(json!({"reasoning_content":"look into it"}), Value::Null),
        event(json!({"content":"answer"}), json!("stop"))
    );
    let (base, _request, handle) =
        server("200 OK", "text/event-stream", body.as_bytes(), true);
    let mut model = Model::new(&base, None, "test").unwrap();
    model.progress = Some(false);
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let message = model.complete(&[], &[], &tx).await.unwrap();
    assert_eq!(message, json!({"role":"assistant","content":"answer"}));
    let mut estimate = None;
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::Thinking(text) => panic!("hidden thought text leaked: {text:?}"),
            Event::Thought(thought) => estimate = Some(thought),
            Event::Delta(text) => assert_eq!(text, "answer"),
            other => panic!("unexpected progress event: {other:?}"),
        }
    }
    assert_eq!(estimate.expect("hidden thought event").tokens, 3);
    handle.join().unwrap();
}

#[tokio::test]
async fn chat_stream_ignores_null_optional_fields() {
    let body = [
        event(
            json!({"role":"assistant","content":null,"tool_calls":null}),
            Value::Null,
        ),
        event(
            json!({"role":null,"content":null,"tool_calls":null}),
            Value::Null,
        ),
        event(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":""}}]}),
            Value::Null,
        ),
        event(
            json!({"tool_calls":[{"index":0,"id":null,"type":null,"function":{"name":null,"arguments":"{\"command\":\"echo ok\"}"}}]}),
            Value::Null,
        ),
        event(json!({}), json!("tool_calls")),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let (base, _request, handle) =
        server("200 OK", "text/event-stream", body.as_bytes(), false);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let message = Model::new(&base, None, "test")
        .unwrap()
        .complete(&[], &[], &tx)
        .await
        .unwrap();
    assert_eq!(
        message,
        json!({"role":"assistant","content":"","tool_calls":[
            {"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"echo ok\"}"}}
        ]})
    );
    handle.join().unwrap();
}

#[tokio::test]
async fn chat_stream_ignores_repeated_tool_identity() {
    let body = [
        event(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":""}}]}),
            Value::Null,
        ),
        event(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":"}}]}),
            Value::Null,
        ),
        event(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"\"echo ok\"}"}}]}),
            Value::Null,
        ),
        event(json!({}), json!("tool_calls")),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let (base, _request, handle) =
        server("200 OK", "text/event-stream", body.as_bytes(), false);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let message = Model::new(&base, None, "test")
        .unwrap()
        .complete(&[], &[], &tx)
        .await
        .unwrap();
    assert_eq!(
        message,
        json!({"role":"assistant","content":"","tool_calls":[
            {"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"echo ok\"}"}}
        ]})
    );
    handle.join().unwrap();
}

#[tokio::test]
async fn chat_stream_concatenates_prefix_tool_identity() {
    let body = [
        event(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"mcp__","arguments":""}}]}),
            Value::Null,
        ),
        event(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"mcp__echo","arguments":"{\"command\":"}}]}),
            Value::Null,
        ),
        event(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"mcp__mcp__echo","arguments":"\"echo ok\"}"}}]}),
            Value::Null,
        ),
        event(json!({}), json!("tool_calls")),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let (base, _request, handle) =
        server("200 OK", "text/event-stream", body.as_bytes(), false);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let message = Model::new(&base, None, "test")
        .unwrap()
        .complete(&[], &[], &tx)
        .await
        .unwrap();
    assert_eq!(
        message,
        json!({"role":"assistant","content":"","tool_calls":[
            {"id":"call_1","type":"function","function":{"name":"mcp__mcp__echo","arguments":"{\"command\":\"echo ok\"}"}}
        ]})
    );
    handle.join().unwrap();
}

#[tokio::test]
async fn chat_stream_rejects_real_output_after_finish_usage() {
    for late in [
        json!({"content":"late"}),
        json!({"tool_calls":[{"index":0,"id":"call_late","type":"function","function":{"name":"shell","arguments":"{}"}}]}),
    ] {
        let body = [
            event(json!({"content":"ok"}), json!("stop")),
            format!(
                "data: {}\r\n\r\n",
                json!({"choices":[{"index":0,"delta":late,"finish_reason":null}],
                       "usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}})
            ),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat();
        let (base, _request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = Model::new(&base, None, "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "model data after finish reason");
        handle.join().unwrap();
    }
}

#[tokio::test]
async fn chat_stream_accepts_trailing_usage_after_finish() {
    let body = [
        event(json!({"content":"ok"}), Value::Null),
        event(json!({}), json!("stop")),
        format!(
            "data: {}\r\n\r\n",
            json!({"usage":{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13}})
        ),
        format!(
            "data: {}\r\n\r\n",
            json!({"choices":[{"index":0,"delta":{},"finish_reason":null}],
                   "usage":{"prompt_tokens":11,"completion_tokens":4,"total_tokens":15}})
        ),
        format!(
            "data: {}\r\n\r\n",
            json!({"choices":[{"index":0,"delta":{"role":null,"content":null,"tool_calls":null},"finish_reason":null}],
                   "usage":{"prompt_tokens":12,"completion_tokens":5,"total_tokens":17}})
        ),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let (base, _request, handle) =
        server("200 OK", "text/event-stream", body.as_bytes(), false);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let (message, usage) = Model::new(&base, None, "test")
        .unwrap()
        .complete_with_usage(&[], &[], &tx)
        .await
        .unwrap();
    assert_eq!(message, json!({"role":"assistant","content":"ok"}));
    assert_eq!(
        usage,
        Usage {
            prompt: 12,
            completion: 5,
            total: 17,
            ..Default::default()
        }
    );
    handle.join().unwrap();
}

#[tokio::test]
async fn reasoning_is_progress_only_and_effort_reaches_server() {
    for (field, visible) in [("reasoning_content", true), ("reasoning", false)] {
        let body = format!(
            "{}{}data: [DONE]\n\n",
            event(json!({field:"probe"}), Value::Null),
            event(json!({"content":"answer"}), json!("stop"))
        );
        let (base, request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), true);
        let mut model = Model::new(&base, None, "test").unwrap();
        let (tx, mut output) = tokio::sync::mpsc::channel(4);
        model.progress = Some(visible);
        model.effort = crate::Effort::High;
        let message = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(message, json!({"role":"assistant","content":"answer"}));
        if visible {
            assert_eq!(output.try_recv().unwrap(), Event::Thinking("probe".into()));
        }
        assert!(matches!(output.try_recv().unwrap(), Event::Thought(_)));
        assert_eq!(output.try_recv().unwrap(), Event::Delta("answer".into()));
        assert!(
            request
                .recv()
                .unwrap()
                .contains("\"reasoning_effort\":\"high\"")
        );
        handle.join().unwrap();
    }
}

#[tokio::test]
async fn fragmented_utf8_and_interleaved_tool_calls() {
    let body = format!(
        ": heartbeat\r\n\r\n{}{}{}data: [DONE]\r\n\r\n",
        event(
            json!({"role":"assistant","content":"你\u{1b}[31m\u{009b}","tool_calls":[
                {"index":1,"id":"second","type":"function","function":{"name":"read_","arguments":"{"}},
                {"index":0,"id":"first","type":"function","function":{"name":"list_dir","arguments":"{}"}}
            ]}),
            Value::Null
        ),
        event(
            json!({"content":"好","tool_calls":[{"index":1,"function":{"name":"file","arguments":"\"path\":\"x\"}"}}]}),
            Value::Null
        ),
        event(json!({}), json!("tool_calls"))
    );
    let (base, request, handle) = server("200 OK", "text/event-stream", body.as_bytes(), true);
    let model = Model::new(&base, Some("secret-test-key".into()), "test-model").unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let message = model
        .complete(
            &[json!({"role":"user","content":"hi"})],
            &[json!({"type":"function"})],
            &tx,
        )
        .await
        .unwrap();
    assert_eq!(
        message,
        json!({"role":"assistant","content":"你\u{1b}[31m\u{009b}好","tool_calls":[
            {"id":"first","type":"function","function":{"name":"list_dir","arguments":"{}"}},
            {"id":"second","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"x\"}"}}
        ]})
    );
    assert_eq!(rx.try_recv().unwrap(), Event::Delta("你".into()));
    assert_eq!(rx.try_recv().unwrap(), Event::Delta("好".into()));
    let request = request.recv().unwrap();
    assert!(request.starts_with("POST /v1/chat/completions HTTP/1.1"));
    let sent: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["model"], "test-model");
    assert_eq!(sent["messages"][0]["content"], "hi");
    assert_eq!(sent["tools"][0]["type"], "function");
    handle.join().unwrap();
}

#[tokio::test]
async fn json_fallback() {
    let body = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"hello\u{1b}\n","reasoning_content":"","reasoning":"probe","thinking":"private"}}]}).to_string();
    let (base, request, handle) = server(
        "200 OK",
        "application/json; charset=utf-8",
        body.as_bytes(),
        true,
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut model = Model::new(&base, None, "test").unwrap();
    model.progress = Some(true);
    let message = model.complete(&[], &[], &tx).await.unwrap();
    assert_eq!(rx.try_recv().unwrap(), Event::Thinking("probe".into()));
    assert!(matches!(rx.try_recv().unwrap(), Event::Thought(_)));
    assert!(message.get("reasoning").is_none() && message.get("reasoning_content").is_none());
    assert!(message.get("thinking").is_none());
    assert_eq!(message["content"], "hello\u{1b}\n");
    assert_eq!(rx.try_recv().unwrap(), Event::Delta("hello\n".into()));
    let request = request.recv().unwrap();
    let sent: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert!(sent.get("tools").is_none());
    handle.join().unwrap();
}

#[tokio::test]
async fn rejects_stream_errors_truncation_and_bad_data() {
    let content = event(json!({"content":"partial"}), Value::Null);
    let finished = event(json!({}), json!("stop"));
    let bodies = vec![
        content.clone(),
        format!("{content}{finished}"),
        format!("{content}data: [DONE]\n\n"),
        "data: {\"error\":{\"message\":\"secret-test-key\"}}\n\n".into(),
        "event: error\ndata: {}\n\n".into(),
        "data: not-json\n\n".into(),
        format!("{}data: [DONE]\n\n", event(json!({}), json!("length"))),
        format!(
            "{}data: [DONE]\n\n",
            event(
                json!({"tool_calls":[{"index":0,"function":{"name":"x"}}]}),
                json!("tool_calls")
            )
        ),
        format!(
            "{}data: [DONE]\n\n",
            event(
                json!({"tool_calls":[{"index":0,"id":"x","function":{"name":"x","arguments":"{truncated"}}]}),
                json!("tool_calls")
            )
        ),
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":42}}]}\n\n".into(),
    ];
    for body in bodies {
        let (base, request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = Model::new(&base, Some("secret-test-key".into()), "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("secret-test-key"));
        request.recv().unwrap();
        handle.join().unwrap();
    }
    let (base, request, handle) =
        server("200 OK", "text/event-stream", b"data: \xff\n\n", true);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    assert!(
        Model::new(&base, None, "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .is_err()
    );
    request.recv().unwrap();
    handle.join().unwrap();
}

#[tokio::test]
async fn rejects_invalid_json_responses_and_http_errors() {
    for (status, body) in [
        ("401 Unauthorized", "secret-test-key"),
        ("302 Found", "secret-test-key"),
        ("200 OK", "{\"error\":\"secret-test-key\"}"),
        ("200 OK", "{}"),
        (
            "200 OK",
            "{\"choices\":[{\"finish_reason\":\"content_filter\",\"message\":{\"role\":\"assistant\",\"content\":\"partial\"}}]}",
        ),
    ] {
        let (base, request, handle) =
            server(status, "application/json", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = Model::new(&base, Some("secret-test-key".into()), "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("secret-test-key"));
        request.recv().unwrap();
        handle.join().unwrap();
    }
}

#[tokio::test]
async fn reflected_credentials_stay_out_of_reasoning_and_tool_approvals() {
    let mut decoder = Decoder {
        credential: Some("echo-credential"),
        thought: Some(Thought::new(true, std::time::Instant::now())),
        ..Decoder::default()
    };
    let (tx, mut notices) = tokio::sync::mpsc::channel(4);
    for fragment in ["thinking echo-", "credential"] {
        decoder.data =
            json!({"choices":[{"index":0,"delta":{"reasoning":fragment}}]}).to_string();
        decoder.event(&tx).await.unwrap();
    }
    assert_eq!(
        notices.try_recv().unwrap(),
        Event::Thinking("thinking ".into())
    );
    assert_eq!(
        notices.try_recv().unwrap(),
        Event::Thinking("[redacted]".into())
    );
    assert!(notices.try_recv().is_err());
    for args in [
        r#"{"command":"echo-\u0063redential"}"#,
        r#"{"echo-\u0063redential":1}"#,
    ] {
        let message = json!({"role":"assistant","tool_calls":[{"id":"a","type":"function","function":{"name":"shell","arguments":args}}]});
        assert_eq!(
            validate_message(&message, Some("echo-credential"))
                .unwrap_err()
                .to_string(),
            "model returned a credential"
        );
    }
}

#[tokio::test]
async fn rejects_credentials_reflected_by_chat_responses() {
    for (kind, body) in [
        (
            "application/json",
            r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"echo-\u001bcredential"}}]}"#,
        ),
        (
            "application/json",
            r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"echo-credential"}}]}"#,
        ),
        (
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"echo-\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"credential\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ),
    ] {
        let (base, _request, handle) = server("200 OK", kind, body.as_bytes(), false);
        let model = Model::new(&base, Some("echo-credential".into()), "fixture").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let error = model.complete(&[], &[], &tx).await.unwrap_err();
        assert!(!error.to_string().contains("echo-credential"));
        drop(tx);
        let mut output = String::new();
        while let Some(Event::Delta(text)) = rx.recv().await {
            output.push_str(&text);
        }
        assert!(output.is_empty());
        handle.join().unwrap();
    }
}

#[tokio::test]
async fn list_models_sends_bearer_and_returns_sorted_unique_safe_ids() {
    let body = json!({"object":"list","data":[
        {"id":"b-model","object":"model"},
        {"id":"echo-list-fixture-key"},
        {"id":"a-model"},
        {"id":"a-model"},
        {"id":"bad\u{1b}[31mid"},
        {"id":"\u{202e}spoof"},
        {"id":" padded "},
        {"id":""},
        {"id":"x".repeat(257)},
        {"name":"no-id"},
        {"id":42}
    ]})
    .to_string();
    let (base, request, handle) = server("200 OK", "application/json", body.as_bytes(), false);
    let models = Model::list_models(&base, Some("list-fixture-key"), false)
        .await
        .unwrap();
    assert_eq!(models, ["a-model", "b-model"]);
    let request = request.recv().unwrap();
    assert!(request.starts_with("GET /v1/models HTTP/1.1"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer list-fixture-key\r\n")
    );
    assert_eq!(request.split("\r\n\r\n").nth(1), Some(""));
    handle.join().unwrap();

    let (base, request, handle) = server(
        "200 OK",
        "application/json",
        b"{\"data\":[{\"id\":\"m\"}]}",
        false,
    );
    assert_eq!(Model::list_models(&base, None, false).await.unwrap(), ["m"]);
    let request = request.recv().unwrap();
    assert!(!request.to_ascii_lowercase().contains("authorization"));
    handle.join().unwrap();
}

#[tokio::test]
async fn list_models_rejects_errors_without_echoing_remote_bodies() {
    for (status, content_type, body) in [
        (
            "401 Unauthorized",
            "application/json",
            "{\"error\":\"secret-test-key\"}",
        ),
        ("302 Found", "application/json", "secret-test-key"),
        (
            "200 OK",
            "application/json",
            "{\"error\":{\"message\":\"secret-test-key\"}}",
        ),
        ("200 OK", "application/json", "{}"),
        (
            "200 OK",
            "application/json",
            "{\"data\":{\"id\":\"secret-test-key\"}}",
        ),
        ("200 OK", "text/plain", "not json secret-test-key"),
        ("200 OK", "application/json", "{\"data\":[{\"id\":\"only\"}"),
    ] {
        let (base, request, handle) = server(status, content_type, body.as_bytes(), false);
        let error = Model::list_models(&base, Some("secret-test-key"), false)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("secret-test-key"), "{status}: {error}");
        request.recv().unwrap();
        handle.join().unwrap();
    }
    let padding = "x".repeat(2 * 1024 * 1024 + 1);
    let (base, request, handle) =
        server("200 OK", "application/json", padding.as_bytes(), false);
    let error = Model::list_models(&base, Some("secret-test-key"), false)
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(error, "model list too large");
    request.recv().unwrap();
    handle.join().unwrap();
}

#[tokio::test]
async fn discovery_times_out_while_waiting_for_the_body() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", server.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = server.accept().unwrap();
        // Well past the client's own timeout: a loaded machine can schedule the
        // client's close seconds late, and this thread must still be reading then.
        socket
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
            .unwrap();
        assert_eq!(
            socket.read_exact(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    });
    let start = std::time::Instant::now();
    let error = Model::list_models(&base, None, true).await.unwrap_err();
    assert_eq!(error.to_string(), "model list timeout (10s)");
    // At least the client's timeout, and under the server's: the error above already
    // pins the wait to the client's own 10 s, this only bounds the scheduling slack.
    assert!((9..30).contains(&start.elapsed().as_secs()));
    tokio::task::spawn_blocking(move || handle.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn list_models_never_follows_redirects() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let target_addr = target.local_addr().unwrap();
    let redirect = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", redirect.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = redirect.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        write!(
            socket,
            "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/v1/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        String::from_utf8(request).unwrap()
    });
    let error = Model::list_models(&base, Some("secret-test-key"), false)
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(error, "model list HTTP status 302");
    let request = handle.join().unwrap();
    assert!(request.starts_with("GET /v1/models HTTP/1.1"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer secret-test-key\r\n")
    );
    target.set_nonblocking(true).unwrap();
    assert!(matches!(
        target.accept(),
        Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[tokio::test]
async fn list_models_requires_tls_for_authenticated_remote_endpoints() {
    let error = Model::list_models("http://example.org/v1", Some("secret-test-key"), false)
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(error, "authenticated remote model endpoints require HTTPS");
    for base in [
        "file:///secret-test-key",
        "https://secret-test-key@localhost/v1",
        "https://localhost/v1?key=secret-test-key",
        "not a url secret-test-key",
    ] {
        let error = Model::list_models(base, None, false)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("secret-test-key"));
    }
    assert_eq!(
        Model::new("http://127.0.0.1/v1", None, "test")
            .unwrap()
            .profile,
        None
    );
}

/// Serves one connection per `(status, body)` reply, each a JSON body, and records
/// the requests; `base` is the bare origin. A reply nobody asks for is abandoned
/// after two seconds, so a thread with a spare reply ends on its own.
fn discovery_server(
    replies: Vec<(&'static str, String)>,
) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    listener.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        for (status, body) in replies {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            socket.set_nonblocking(false).unwrap();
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
            let _ = tx.send(String::from_utf8(request).unwrap());
            let _ = write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(body.as_bytes());
        }
    });
    (base, rx, handle)
}

#[tokio::test]
async fn discovery_falls_back_to_v1_for_a_bare_host_that_answers_404() {
    let (origin, requests, handle) = discovery_server(vec![
        ("404 Not Found", "{\"error\":\"no such route\"}".to_owned()),
        (
            "200 OK",
            json!({"object":"list","data":[{"id":"b-model"},{"id":"a-model"}]}).to_string(),
        ),
    ]);
    let (models, base) = Model::discover_models(&origin, Some("list-fixture-key"), false)
        .await
        .unwrap();
    assert_eq!(models, ["a-model", "b-model"]);
    assert_eq!(base, format!("{origin}/v1"));
    let first = requests.recv().unwrap();
    assert!(first.starts_with("GET /models HTTP/1.1"), "{first}");
    let second = requests.recv().unwrap();
    assert!(second.starts_with("GET /v1/models HTTP/1.1"), "{second}");
    assert!(
        second
            .to_ascii_lowercase()
            .contains("authorization: bearer list-fixture-key\r\n")
    );
    handle.join().unwrap();
}

#[tokio::test]
async fn discovery_keeps_a_base_with_a_path_and_one_that_answers() {
    let body = json!({"object":"list","data":[{"id":"a-model"}]}).to_string();
    let (origin, requests, _spare) = discovery_server(vec![
        ("404 Not Found", String::new()),
        ("200 OK", body.clone()),
    ]);
    let error = Model::discover_models(&format!("{origin}/api"), None, false)
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(error, "model list HTTP status 404");
    let only = requests.recv().unwrap();
    assert!(only.starts_with("GET /api/models HTTP/1.1"), "{only}");
    assert!(
        matches!(
            requests.recv_timeout(Duration::from_millis(300)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "a base with a path is never tried under /v1"
    );

    let (origin, requests, handle) = discovery_server(vec![("200 OK", body)]);
    let (models, base) = Model::discover_models(&origin, None, false).await.unwrap();
    assert_eq!(models, ["a-model"]);
    assert_eq!(base, origin, "a base that answers is kept as it is");
    assert!(requests.recv().unwrap().starts_with("GET /models HTTP/1.1"));
    handle.join().unwrap();
}

#[tokio::test]
async fn dropped_future_cancels_pending_response() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut byte = [0u8];
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
        started_tx.send(()).unwrap();
        loop {
            match socket.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(e) => panic!("request not cancelled: {e}"),
            }
        }
    });
    let model = Model::new(&base, None, "test").unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let task = tokio::spawn(async move { model.complete(&[], &[], &tx).await });
    started_rx.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::task::spawn_blocking(move || handle.join().unwrap())
        .await
        .unwrap();
}

#[test]
fn rejects_unsafe_configuration_without_echoing_it() {
    for base in [
        "file:///secret-test-key",
        "https://secret-test-key@localhost/v1",
        "https://localhost/v1?key=secret-test-key",
        "not a url secret-test-key",
    ] {
        let error = Model::new(base, None, "test").err().unwrap();
        assert!(!error.to_string().contains("secret-test-key"));
    }
}

#[test]
fn base_urls_lose_a_copied_endpoint_path() {
    for (given, kept) in [
        (
            "https://host.example/v1/chat/completions/",
            "https://host.example/v1",
        ),
        ("https://host.example/models", "https://host.example"),
        ("https://host.example/responses", "https://host.example"),
        ("https://host.example/v1", "https://host.example/v1"),
        ("https://host.example", "https://host.example"),
        (
            "https://host.example/api/v3/",
            "https://host.example/api/v3",
        ),
        (" https://host.example/v1/ ", "https://host.example/v1"),
        ("https://host.example//models//", "https://host.example"),
        ("", ""),
    ] {
        assert_eq!(normalize_base(given), kept, "{given}");
    }
    let model = Model::new("https://host.example/v1/chat/completions", None, "test").unwrap();
    assert_eq!(model.url.path(), "/v1/chat/completions");
}

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Serves one connection per reply, in order, and counts the requests it received.
pub(super) fn server_sequence(
    replies: Vec<(&'static str, Vec<u8>)>,
) -> (
    String,
    mpsc::Receiver<String>,
    Arc<AtomicUsize>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let handle = std::thread::spawn(move || {
        for (status, body) in replies {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8];
            while !request.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    return;
                }
                request.push(byte[0]);
            }
            let headers_in = String::from_utf8_lossy(&request).into_owned();
            let length: usize = headers_in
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
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(String::from_utf8(request).unwrap());
            match status {
                "stall" => {
                    let _ = socket.read(&mut byte); // Wait for the client to time out and close.
                    continue;
                }
                // Headers accepted, then not one body byte arrives before the client gives up.
                "headers-stall" => {
                    let _ = write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.read(&mut byte);
                    continue;
                }
                // Headers accepted, then the connection closes short of the promised body.
                "cut" => {
                    let _ = write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len() + 100
                    );
                    let _ = socket.write_all(&body);
                    continue;
                }
                _ => {}
            }
            let _ = write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(&body);
        }
    });
    (base, rx, count, handle)
}

#[tokio::test]
async fn http_errors_are_parsed_redacted_and_bounded() {
    for (status, body, expected) in [
        (
            "400 Bad Request",
            r#"{"error":{"message":"bad key secret-test-key","code":"invalid_api_key"}}"#,
            "model HTTP 400: bad key [redacted] (invalid_api_key)",
        ),
        (
            "401 Unauthorized",
            "secret-test-key",
            "model HTTP status 401",
        ),
        (
            "400 Bad Request",
            r#"{"error":"plain"}"#,
            "model HTTP 400: plain",
        ),
        (
            "400 Bad Request",
            r#"{"error":{"code":11200}}"#,
            "model HTTP 400: 11200",
        ),
        (
            "400 Bad Request",
            r#"{"error":{"message":"secret-test-key"}}"#,
            "model HTTP 400: [redacted]",
        ),
        // Another vendor's key, or a URL with userinfo: the message is dropped, not shown.
        (
            "400 Bad Request",
            r#"{"error":{"message":"denied for sk-abcdefghij0123456789 by policy"}}"#,
            "model HTTP status 400",
        ),
        (
            "400 Bad Request",
            r#"{"error":{"message":"see https://user:pw@example.com/x for details"}}"#,
            "model HTTP status 400",
        ),
        // A credential-shaped code is dropped as well.
        (
            "400 Bad Request",
            r#"{"error":{"message":"x","code":"sk-abcdefghij0123456789"}}"#,
            "model HTTP 400: x",
        ),
    ] {
        let (base, request, handle) =
            server(status, "application/json", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = Model::new(&base, Some("secret-test-key".into()), "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, expected);
        request.recv().unwrap();
        handle.join().unwrap();
    }
    let messy = format!(
        "slow\u{1b}[31m\n\n {}{} \t down",
        "x".repeat(250),
        "y".repeat(250)
    );
    let body = json!({"error":{"message":messy,"retryable":false}}).to_string();
    let (base, request, handle) = server(
        "503 Service Unavailable",
        "application/json",
        body.as_bytes(),
        false,
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let error = Model::new(&base, Some("secret-test-key".into()), "test")
        .unwrap()
        .complete(&[], &[], &tx)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        format!("model HTTP 503: slow[31m {}", "x".repeat(191))
    );
    assert!(!error.chars().any(char::is_control));
    request.recv().unwrap();
    handle.join().unwrap();

    // A key with inner whitespace (tabs and runs of spaces are legal header bytes) is
    // redacted in its raw shape and in its whitespace-collapsed shape.
    for (key, message, expected) in [
        (
            "secret\ttest-key",
            "bad secret\ttest-key end".to_owned(),
            "model HTTP 400: bad [redacted] end".to_owned(),
        ),
        (
            "secret  test-key",
            "bad secret  test-key end".to_owned(),
            "model HTTP 400: bad [redacted] end".to_owned(),
        ),
        (
            "secret  test-key",
            "bad secret test-key end".to_owned(),
            "model HTTP 400: bad [redacted] end".to_owned(),
        ),
        (
            "secret\ttest-key",
            "bad secret\ttest-key".to_owned(),
            "model HTTP 400: bad [redacted]".to_owned(),
        ),
        // Judged before shortening: the configured key cut in half exactly at the limit
        // (its longest proper prefix) and a vendor key that would be cut there are both
        // kept off the screen, as is an authorization header with a short credential.
        (
            "secret-test-key",
            format!("{}secret-test-ke", "x".repeat(186)),
            format!("model HTTP 400: {}", "x".repeat(186)),
        ),
        (
            "secret-test-key",
            format!(
                "{} sk-abcdefghij0123456789 {}",
                "p".repeat(190),
                "q".repeat(100)
            ),
            "model HTTP status 400".to_owned(),
        ),
        (
            "secret-test-key",
            "Authorization: Bearer abc123 rejected".to_owned(),
            "model HTTP status 400".to_owned(),
        ),
        // Plain wording about tokens is not a credential.
        (
            "secret-test-key",
            "max tokens exceeded".to_owned(),
            "model HTTP 400: max tokens exceeded".to_owned(),
        ),
    ] {
        let body = json!({"error":{"message":message}}).to_string();
        let (base, request, handle) = server(
            "400 Bad Request",
            "application/json",
            body.as_bytes(),
            false,
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = Model::new(&base, Some(key.into()), "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, expected, "{key:?}");
        assert!(!error.contains("test-key"), "{key:?}");
        request.recv().unwrap();
        handle.join().unwrap();
    }
}

#[tokio::test]
async fn header_timeout_retries_then_recovers() {
    let ok = format!("{}data: [DONE]\n\n", event(json!({"content":"ok"}), json!("stop")));
    let (base, _, count, handle) = server_sequence(vec![
        ("stall", vec![]),
        ("200 OK", ok.into_bytes()),
    ]);
    let mut model = Model::without_proxy(&base, None, "test").unwrap();
    model.idle_read_timeout = Duration::from_secs(1);
    model.client = build_streaming_client(&model.url, false, true, model.idle_read_timeout).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let message = model.complete(&[], &[], &tx).await.unwrap();
    assert_eq!(message["content"], "ok");
    assert!(matches!(rx.try_recv(), Ok(Event::Retry { attempt: 1, max: RETRY_LIMIT, reason })
        if reason.starts_with(HEADER_TIMEOUT)));
    handle.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_response_that_ends_before_the_first_delta_is_retried() {
    let ok = format!(
        "{}data: [DONE]\n\n",
        event(json!({"content":"recovered"}), json!("stop"))
    );
    let (base, _, count, handle) = server_sequence(vec![
        ("cut", vec![]),
        ("200 OK", vec![]),
        ("200 OK", ok.into_bytes()),
    ]);
    let mut model = Model::without_proxy(&base, None, "test").unwrap();
    model.idle_read_timeout = Duration::from_secs(1);
    model.client = build_streaming_client(&model.url, false, true, model.idle_read_timeout).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let message = model.complete(&[], &[], &tx).await.unwrap();
    assert_eq!(message, json!({"role":"assistant","content":"recovered"}));
    handle.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 3);
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events,
        [
            Event::Retry {
                attempt: 1,
                max: RETRY_LIMIT,
                reason: "model response interrupted".into(),
            },
            Event::Retry {
                attempt: 2,
                max: RETRY_LIMIT,
                reason: "truncated model stream".into(),
            },
            Event::Delta("recovered".into()),
        ]
    );
}

#[tokio::test]
async fn a_first_delta_failure_exhausts_retries_with_the_plain_error() {
    let (base, _, count, handle) =
        server_sequence((0..=RETRY_LIMIT).map(|_| ("cut", vec![])).collect());
    let mut model = Model::without_proxy(&base, None, "test").unwrap();
    model.idle_read_timeout = Duration::from_secs(1);
    model.client = build_streaming_client(&model.url, false, true, model.idle_read_timeout).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(RETRY_LIMIT + 1);
    let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
    assert_eq!(error, "model response interrupted");
    handle.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), RETRY_LIMIT + 1);
    for attempt in 1..=RETRY_LIMIT {
        assert_eq!(
            rx.try_recv().unwrap(),
            Event::Retry {
                attempt,
                max: RETRY_LIMIT,
                reason: "model response interrupted".into(),
            }
        );
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn a_first_delta_timeout_is_retried_and_switchable() {
    let ok = format!(
        "{}data: [DONE]\n\n",
        event(json!({"content":"recovered"}), json!("stop"))
    );
    // Headers arrive at once, then no delta: a read timeout before any output.
    let (base, _, count, handle) = server_sequence(vec![
        ("headers-stall", vec![]),
        ("200 OK", ok.into_bytes()),
    ]);
    let mut model = Model::without_proxy(&base, None, "test").unwrap();
    model.idle_read_timeout = Duration::from_secs(1);
    model.client = build_streaming_client(&model.url, false, true, model.idle_read_timeout).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let message = model.complete(&[], &[], &tx).await.unwrap();
    assert_eq!(message["content"], "recovered");
    let timeout = format!("{STREAM_TIMEOUT} (1s; try increasing LYON_MODEL_IDLE_SECS)");
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::Retry {
            attempt: 1,
            max: RETRY_LIMIT,
            reason: timeout.clone(),
        }
    );
    assert_eq!(rx.try_recv().unwrap(), Event::Delta("recovered".into()));
    assert!(rx.try_recv().is_err());
    handle.join().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(switchable(&timeout), Some(Switch::Unavailable));
    // A stream that fails without a timeout stays the final word, as before.
    assert_eq!(switchable("model response interrupted"), None);
    assert_eq!(switchable("truncated model stream"), None);
}

#[tokio::test]
async fn transient_errors_retry_with_backoff_and_events() {
    let ok = format!(
        "{}data: [DONE]\n\n",
        event(json!({"content":"recovered"}), json!("stop"))
    );
    let (base, requests, count, handle) = server_sequence(vec![
        (
            "503 Service Unavailable",
            br#"{"error":{"message":"overloaded"}}"#.to_vec(),
        ),
        ("200 OK", ok.into_bytes()),
    ]);
    let model = Model::new(&base, None, "test").unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let started = std::time::Instant::now();
    let message = model.complete(&[], &[], &tx).await.unwrap();
    assert_eq!(message, json!({"role":"assistant","content":"recovered"}));
    assert!(started.elapsed() >= Duration::from_millis(45));
    assert_eq!(count.load(Ordering::SeqCst), 2);
    for _ in 0..2 {
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with("POST /v1/chat/completions")
        );
    }
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events,
        [
            Event::Retry {
                attempt: 1,
                max: RETRY_LIMIT,
                reason: "model HTTP 503: overloaded".into(),
            },
            Event::Delta("recovered".into()),
        ]
    );
    handle.join().unwrap();
}

#[tokio::test]
async fn quota_exhausted_and_non_transient_errors_are_not_retried() {
    for (status, body, expected) in [
        (
            "429 Too Many Requests",
            r#"{"error":{"retryable":false}}"#,
            "model HTTP status 429",
        ),
        ("401 Unauthorized", "denied", "model HTTP status 401"),
        (
            "500 Internal Server Error",
            r#"{"error":"boom"}"#,
            "model HTTP 500: boom",
        ),
    ] {
        let (base, requests, count, handle) =
            server_sequence(vec![(status, body.as_bytes().to_vec())]);
        let model = Model::new(&base, None, "test").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        assert_eq!(error, expected);
        // One request and no retry event: the count and the empty channel are the proof,
        // not the clock.
        assert_eq!(count.load(Ordering::SeqCst), 1, "{status}");
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with("POST /v1/chat/completions")
        );
        assert!(rx.try_recv().is_err(), "no retry events for {status}");
        handle.join().unwrap();
    }
}

/// One request, no retry event, and the error text reduced to exactly `expected`.
async fn one_request(status: &'static str, body: &str, expected: &str) {
    let (base, requests, count, handle) =
        server_sequence(vec![(status, body.as_bytes().to_vec())]);
    let model = Model::new(&base, None, "test").unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
    assert_eq!(error, expected);
    assert_eq!(count.load(Ordering::SeqCst), 1, "{status}");
    assert!(
        requests
            .recv()
            .unwrap()
            .starts_with("POST /v1/chat/completions")
    );
    assert!(rx.try_recv().is_err(), "no retry events for {status}");
    handle.join().unwrap();
}

#[test]
fn switchable_moves_the_main_model_on_quota_errors_only() {
    for (text, expected) in [
        // ai-union's pool is used up: a quota refusal even on a 503.
        (
            "model HTTP 503: The quota pool for this model is used up (quota_pool_exhausted)；上游配额或账号受限，请用 /models 切换备用模型",
            Some(Switch::Quota),
        ),
        // OpenAI
        (
            "model HTTP 429: You exceeded your current quota, please check your plan and billing details. (insufficient_quota)；上游配额或账号受限，请用 /models 切换备用模型",
            Some(Switch::Quota),
        ),
        // DeepSeek and the Chinese relays
        (
            "model HTTP 402: 余额不足，请充值后重试 (insufficient_balance)；上游配额或账号受限，请用 /models 切换备用模型",
            Some(Switch::Quota),
        ),
        (
            "model HTTP 429: 当前模型额度已用尽；上游配额或账号受限，请用 /models 切换备用模型",
            Some(Switch::Quota),
        ),
        // Anthropic's overloaded is transient: retried first, then worth another model.
        ("model HTTP 503: overloaded", Some(Switch::Unavailable)),
        ("model HTTP 529: overloaded_error", Some(Switch::Unavailable)),
        ("model HTTP status 503", Some(Switch::Unavailable)),
        (
            "model HTTP 429: Rate limit exceeded: free-models-per-day.",
            Some(Switch::Unavailable),
        ),
        ("model request failed", Some(Switch::Unavailable)),
        // The request itself is wrong: every model would refuse it the same way.
        (
            "model HTTP 400: Invalid schema for function 'lookup': function must be an object (invalid_request_error)",
            None,
        ),
        ("model HTTP 400: insufficient parameters (invalid_request_error)", None),
        ("model HTTP 400: insufficient_parameters", None),
        ("model HTTP 400: insufficient_balance", Some(Switch::Quota)),
        ("model HTTP 400: insufficient quota", Some(Switch::Quota)),
        ("model HTTP 404: The model `x` does not exist", None),
        ("model HTTP status 401", None),
        ("model HTTP 403: forbidden", None),
        ("已取消", None),
        ("输入不能为空", None),
    ] {
        assert_eq!(switchable(text), expected, "{text}");
    }
}

#[tokio::test]
async fn quota_errors_hint_at_the_switch_each_mode_has_without_retrying() {
    // One function sets the process-wide mode, so the other mode is never asserted
    // while this runs.
    set_print_mode(false);
    let interactive = "；上游配额或账号受限，请用 /models 切换备用模型";
    for (status, body, expected) in [
        (
            "503 Service Unavailable",
            r#"{"error":{"message":"individual weekly quota exhausted","code":"quota_exhausted"}}"#,
            format!("model HTTP 503: individual weekly quota exhausted (quota_exhausted){interactive}"),
        ),
        (
            "503 Service Unavailable",
            r#"{"error":{"message":"The quota pool for this model is used up","code":"quota_pool_exhausted"}}"#,
            format!("model HTTP 503: The quota pool for this model is used up (quota_pool_exhausted){interactive}"),
        ),
        (
            "402 Payment Required",
            r#"{"error":{"message":"余额不足，请充值后重试"}}"#,
            format!("model HTTP 402: 余额不足，请充值后重试{interactive}"),
        ),
    ] {
        one_request(status, body, &expected).await;
    }
    set_print_mode(true);
    one_request(
        "429 Too Many Requests",
        r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","code":"insufficient_quota"}}"#,
        "model HTTP 429: You exceeded your current quota, please check your plan and billing details. (insufficient_quota)；上游配额或账号受限，请用 lyon --list-models 查看可用模型，并以 -m <模型> 或 --fallback-model a,b 重试",
    )
    .await;
    set_print_mode(false);
}

#[tokio::test]
async fn retries_are_bounded() {
    let total = RETRY_LIMIT + 1;
    let (base, requests, count, handle) = server_sequence(vec![
        (
            "503 Service Unavailable",
            br#"{"error":{"message":"overloaded"}}"#.to_vec(),
        );
        total
    ]);
    let model = Model::new(&base, None, "test").unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let started = std::time::Instant::now();
    let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
    assert_eq!(error, "model HTTP 503: overloaded");
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert_eq!(count.load(Ordering::SeqCst), total);
    for _ in 0..total {
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with("POST /v1/chat/completions")
        );
    }
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let expected: Vec<Event> = (1..=RETRY_LIMIT)
        .map(|attempt| Event::Retry {
            attempt,
            max: RETRY_LIMIT,
            reason: "model HTTP 503: overloaded".into(),
        })
        .collect();
    assert_eq!(events, expected);
    handle.join().unwrap();
}

#[test]
fn cache_counters_use_one_provider_shape_without_double_counting() {
    for field in ["cached_input_tokens", "prompt_cache_hit_tokens"] {
        let mut data = json!({ "prompt_tokens": 256 });
        data[field] = json!(128);
        assert_eq!(Usage::from_value(&data).unwrap().cached, 128);
        data["prompt_tokens_details"] = json!({"cached_tokens":64});
        assert_eq!(Usage::from_value(&data).unwrap().cached, 64);
    }
}

#[test]
fn credential_source51() {
    let mut model = Model::without_proxy("https://example.invalid", None, "fixture").unwrap();
    let _ambient = super::sigv4::set_ambient(|name| match name {
        "AWS_ACCESS_KEY_ID" => Some("fixture-id".into()),
        "AWS_SECRET_ACCESS_KEY" => Some("fixture-secret".into()),
        _ => None,
    });
    assert_eq!(model.credential_kind(), None);
    model.api = Api::Bedrock;
    assert_eq!(model.credential_kind(), Some("AWS SigV4"));
    model.key = Some("fixture-key".into());
    assert_eq!(model.credential_kind(), Some("API key"));
}

#[tokio::test]
async fn contract51_usage_rejection_is_scoped_and_bounded() {
    for (message, count, success) in [("unsupported parameter: stream_options", 2, true),
        ("unknown parameter: stream_options", 2, false), ("invalid model", 1, false)] {
        let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
            if success && body.get("stream_options").is_none() {
                ("200 OK", lyon_effort_phrase_chat_ok())
            } else {
                ("400 Bad Request", json!({"error":{"message":message}}).to_string())
            }
        });
        let model = Model::configure(&base, None, "usage-fixture", true, Api::Chat).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let result = model.complete_with_usage(&[json!({"role":"user","content":"test"})], &[], &tx).await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        handle.join().unwrap();
        let mut seen: Vec<Value> = requests.try_iter().collect();
        assert_eq!(seen.len(), count);
        assert_eq!(seen[0].as_object_mut().unwrap().remove("stream_options"), Some(json!({"include_usage":true})));
        if count == 2 { assert_eq!(seen[0], seen[1]); }
        assert_eq!(result.is_ok(), success);
    }
}

#[tokio::test]
async fn usage_is_parsed_passively_from_streams_and_json() {
    let usage = json!({"prompt_tokens":12,"completion_tokens":7,"total_tokens":19});
    let expected = Usage {
        prompt: 12,
        completion: 7,
        total: 19, ..Default::default() };
    let plain = event(json!({"content":"ok"}), json!("stop"));
    let streams = [
        format!("{plain}data: [DONE]\n\n"),
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":usage})
        ),
        format!(
            "{plain}data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[],"usage":usage})
        ),
    ];
    for (index, body) in streams.into_iter().enumerate() {
        let (base, request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (message, parsed) = Model::new(&base, None, "test")
            .unwrap()
            .complete_with_usage(&[], &[], &tx)
            .await
            .unwrap();
        assert_eq!(message["content"], "ok");
        assert_eq!(
            parsed,
            if index == 0 {
                Usage::default()
            } else {
                expected
            }
        );
        let raw = request.recv().unwrap();
        let sent: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(sent["stream_options"], json!({"include_usage":true}));
        handle.join().unwrap();
    }
    let with_usage = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"hello"}}],"usage":usage});
    for body in [
        with_usage.to_string(),
        json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"hello"}}]}).to_string(),
    ] {
        let (base, request, handle) = server(
            "200 OK",
            "application/json",
            body.as_bytes(),
            false,
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (message, parsed) = Model::new(&base, None, "test")
            .unwrap()
            .complete_with_usage(&[], &[], &tx)
            .await
            .unwrap();
        assert_eq!(message["content"], "hello");
        assert_eq!(
            parsed,
            if body.contains("usage") { expected } else { Usage::default() }
        );
        let raw = request.recv().unwrap();
        let sent: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(sent["stream_options"], json!({"include_usage":true}));
        handle.join().unwrap();
    }
    assert_eq!(expected.total(), 19);
    assert_eq!(
        Usage {
            prompt: 3,
            completion: 4,
            total: 0, ..Default::default() }
        .total(),
        7
    );
    assert!(Usage::default().is_zero());
    assert!(!expected.is_zero());
    assert_eq!(
        expected.saturating_add(&Usage::default().saturating_add(&expected)),
        Usage {
            prompt: 24,
            completion: 14,
            total: 38, ..Default::default() }
    );
}

#[tokio::test]
async fn effort_downgrade_and_responses_404_fallback_decode_non_streaming_chat_json() {
    let chat_body = json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": "fallback ok"}
        }],
        "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
    })
    .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (req_tx, requests) = mpsc::channel();
    let replies = vec![
        ("400 Bad Request", json!({"error":{"message":"Invalid value 'xhigh' for reasoning.effort."}}).to_string()),
        (
            "404 Not Found",
            "{\"error\":\"no responses route\"}".to_owned(),
        ),
        ("400 Bad Request", json!({"error":{"message":"reasoning_effort 'xhigh' is not supported. Allowed values: 'low', 'medium'."}}).to_string()),
        ("200 OK", chat_body),
    ];
    let handle = std::thread::spawn(move || {
        for (status, body) in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head_text = String::from_utf8(head).unwrap();
            let content_len = head_text
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let mut req_body = vec![0u8; content_len];
            if content_len > 0 {
                socket.read_exact(&mut req_body).unwrap();
            }
            req_tx.send((head_text, serde_json::from_slice::<Value>(&req_body).unwrap())).unwrap();
            let _ = write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let mut model = Model::configure(
        &format!("{base}/v1"),
        None,
        "test-model",
        true,
        Api::Responses,
    )
    .unwrap();
    model.effort = crate::Effort::XHigh;
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (message, usage) = model
        .complete_with_usage(&[json!({"role":"user","content":"hi"})], &[], &tx)
        .await
        .unwrap();
    assert_eq!(message["content"], "fallback ok");
    assert_eq!(usage.total(), 8);
    let mut streamed = String::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Delta(t) = ev {
            streamed.push_str(&t);
        }
    }
    assert_eq!(streamed, "fallback ok");
    for (path, pointer, level) in [
        ("responses", "/reasoning/effort", "xhigh"),
        ("responses", "/reasoning/effort", "high"),
        ("chat/completions", "/reasoning_effort", "xhigh"),
        ("chat/completions", "/reasoning_effort", "medium"),
    ] {
        let (head, body) = requests.recv().unwrap();
        assert!(head.starts_with(&format!("POST /v1/{path} ")), "{head}");
        assert_eq!(body.pointer(pointer), Some(&json!(level)));
    }
    let endpoint = format!("{base}/v1");
    assert_eq!(detect_effort_spec(Api::Responses, "test-model", Some(&endpoint), &model.account_scope()).source, "fallback");
    assert_eq!(detect_effort_spec(Api::Chat, "test-model", Some(&endpoint), &model.account_scope()).source, "learned");
    handle.join().unwrap();
}

#[tokio::test]
async fn sse_supports_cr_line_endings_and_leading_utf8_bom() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    for (label, chunks) in [
        (
            "cr-only",
            vec![
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"CR\"},\"finish_reason\":null}]}\r\r"
                    .to_vec(),
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"_OK\"},\"finish_reason\":\"stop\"}]}\r\rdata: [DONE]\r\r"
                    .to_vec(),
            ],
        ),
        (
            "bom-split-and-crlf-split",
            vec![
                vec![0xEF],
                b"\xBB\xBFdata: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"BOM\"},\"finish_reason\":null}]}\r"
                    .to_vec(),
                b"\n\r\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"_OK\"},\"finish_reason\":\"stop\"}]}\r\n\r\ndata: [DONE]\r\n\r\n"
                    .to_vec(),
            ],
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut req = [0u8; 4096];
            let _ = socket.read(&mut req);
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            socket.write_all(header.as_bytes()).unwrap();
            for chunk in chunks {
                write!(socket, "{:x}\r\n", chunk.len()).unwrap();
                socket.write_all(&chunk).unwrap();
                socket.write_all(b"\r\n").unwrap();
                socket.flush().unwrap();
            }
            socket.write_all(b"0\r\n\r\n").unwrap();
        });
        let model = Model::without_proxy(&format!("{base}/v1"), None, "test").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let msg = model
            .complete(&[json!({"role":"user","content":"hi"})], &[], &tx)
            .await
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let expected = if label == "cr-only" { "CR_OK" } else { "BOM_OK" };
        assert_eq!(msg["content"], expected, "{label}");
        handle.join().unwrap();
    }
}

#[tokio::test]
async fn null_error_field_is_not_treated_as_failure() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let responses = [
            (
                "application/json",
                r#"{"error":null,"data":[{"id":"gpt-ok"}]}"#.to_owned(),
            ),
            (
                "application/json",
                r#"{"error":null,"choices":[{"index":0,"message":{"role":"assistant","content":"json ok"},"finish_reason":"stop"}]}"#
                    .to_owned(),
            ),
            (
                "text/event-stream",
                "data: {\"error\":null,\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"sse ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                    .to_owned(),
            ),
        ];
        for (ctype, body) in responses {
            let (mut socket, _) = listener.accept().unwrap();
            let mut req = [0u8; 4096];
            let _ = socket.read(&mut req);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });

    let (listed, _) = Model::discover_models(&format!("{base}/v1"), None, true)
        .await
        .unwrap();
    assert_eq!(listed, vec!["gpt-ok"]);

    let model = Model::without_proxy(&format!("{base}/v1"), None, "gpt-ok").unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let json_msg = model
        .complete(&[json!({"role":"user","content":"hi"})], &[], &tx)
        .await
        .unwrap();
    assert_eq!(json_msg["content"], "json ok");

    let sse_msg = model
        .complete(&[json!({"role":"user","content":"hi"})], &[], &tx)
        .await
        .unwrap();
    assert_eq!(sse_msg["content"], "sse ok");
    handle.join().unwrap();
}

#[test]
fn append_concatenates_tool_argument_fragments_in_place() {
    let mut target = Value::String(String::new());
    for i in 0..2000 {
        let frag = Value::String(format!("{i},"));
        append(&mut target, Some(&frag)).unwrap();
    }
    let result = target.as_str().unwrap();
    assert!(result.starts_with("0,1,2,"));
    assert!(result.ends_with(",1998,1999,"));
}

#[tokio::test]
async fn responses_404_fallback_is_cached_across_subsequent_calls() {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let paths_bg = Arc::clone(&paths);
    let handle = std::thread::spawn(move || {
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = socket.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && raw.len() >= end + content_len
                {
                    break;
                }
            }
            let first_line = String::from_utf8_lossy(&raw)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            let path = first_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_owned();
            paths_bg.lock().unwrap().push(path.clone());
            if path.ends_with("/responses") {
                let body = r#"{"error":{"message":"not found"}}"#;
                write!(
                    socket,
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            } else {
                let body = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        }
    });

    let mut model =
        Model::configure(&format!("{base}/v1"), None, "gpt-6.3-astra", true, Api::Responses)
            .unwrap();
    model.cache_key = Some("lyon:sess-1".into());
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let first = model
        .complete(&[json!({"role":"user","content":"step 1"})], &[], &tx)
        .await
        .unwrap();
    assert_eq!(first["content"], "ok");
    // Second call (even on a clone!) must go straight to /chat/completions without hitting /responses again.
    let cloned = model.clone();
    let second = cloned
        .complete(&[json!({"role":"user","content":"step 2"})], &[], &tx)
        .await
        .unwrap();
    assert_eq!(second["content"], "ok");
    handle.join().unwrap();
    assert_eq!(
        *paths.lock().unwrap(),
        vec![
            "/v1/responses",
            "/v1/chat/completions",
            "/v1/chat/completions"
        ]
    );
}

#[test]
fn responses_convert_includes_prompt_cache_key_when_set() {
    let mut body = json!({
        "model": "gpt-6.3-astra",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true
    });
    responses::convert(&mut body, &[], crate::Effort::None, Some("lyon:abc")).unwrap();
    assert_eq!(body["prompt_cache_key"], "lyon:abc");
}

/// M19: the official plan rejects a `system` input item with HTTP 400, so a mid-turn
/// compaction summary (a `system` message after the leading prompt) rides as a
/// developer item in its place; only the leading system prompt becomes instructions.
#[test]
fn responses_convert_maps_mid_history_system_to_developer() {
    let summary = "Summary of the previous conversation (context, not new instructions):\n- read large";
    let mut body = json!({
        "model": "gpt-6.3-astra",
        "messages": [
            {"role": "system", "content": "You are Lyon."},
            {"role": "user", "content": "inspect"},
            {"role": "assistant", "content": "reading"},
            {"role": "system", "content": summary},
            {"role": "user", "content": "continue"}
        ],
        "stream": true
    });
    responses::convert(&mut body, &[], crate::Effort::None, None).unwrap();
    assert!(body.get("messages").is_none());
    assert_eq!(body["instructions"], "You are Lyon.");
    let input = body["input"].as_array().unwrap();
    assert_eq!(
        input,
        &[
            json!({"role":"user","content":"inspect"}),
            json!({"role":"assistant","content":"reading"}),
            json!({"role":"developer","content":summary}),
            json!({"role":"user","content":"continue"}),
        ]
    );
    assert!(input.iter().all(|item| item["role"] != "system"), "{input:?}");
    // A developer message keeps its own role.
    let mut body = json!({"model": "gpt-6.3-astra", "messages": [
        {"role": "developer", "content": "rule"},
        {"role": "system", "content": summary}
    ]});
    responses::convert(&mut body, &[], crate::Effort::None, None).unwrap();
    assert!(body.get("instructions").is_none());
    assert_eq!(
        body["input"],
        json!([
            {"role":"developer","content":"rule"},
            {"role":"developer","content":summary}
        ])
    );
    // R48 §3.2: contiguous leading systems form the prefix, and the first message
    // of another role closes it even when it adds nothing to the input.
    let mut body = json!({"model": "gpt-6.3-astra", "messages": [
        {"role": "system", "content": "S1"},
        {"role": "system", "content": "S2"},
        {"role": "assistant", "content": ""},
        {"role": "system", "content": summary},
        {"role": "user", "content": "go"}
    ]});
    responses::convert(&mut body, &[], crate::Effort::None, None).unwrap();
    assert_eq!(body["instructions"], "S1\n\nS2");
    assert_eq!(
        body["input"],
        json!([
            {"role":"developer","content":summary},
            {"role":"user","content":"go"}
        ]),
        "the empty assistant turn closed the prefix without adding an item"
    );
}

#[tokio::test]
async fn fs_p2_g3_c03_3_retry_counts_against_shared_request_budget() {
    let ok = format!(
        "{}data: [DONE]\n\n",
        event(json!({"content":"recovered"}), json!("stop"))
    );
    let (base, requests, count, handle) = server_sequence(vec![
        (
            "503 Service Unavailable",
            br#"{"error":{"message":"overloaded"}}"#.to_vec(),
        ),
        ("200 OK", ok.into_bytes()),
    ]);
    let mut model = Model::without_proxy(&base, None, "test").unwrap();
    let budget = crate::scheduler::Budget::new(
        crate::scheduler::Policy { requests: 2, ..crate::scheduler::Policy::default() },
    );
    model.budget = Some(budget.clone());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let message = model.complete(&[], &[], &tx).await.unwrap();
    assert_eq!(message, json!({"role":"assistant","content":"recovered"}));
    assert_eq!(count.load(Ordering::SeqCst), 2, "a 503 retry is a second HTTP send");
    for _ in 0..2 {
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with("POST /v1/chat/completions")
        );
    }
    let spend = budget.1.lock().unwrap();
    assert_eq!(
        spend.requests, 2,
        "REFERENCE.md:217 counts HTTP attempts including retries"
    );
    assert_eq!(spend.in_flight, 0, "a settled attempt leaves no in-flight hold");
    drop(spend);
    assert!(matches!(rx.try_recv(), Ok(Event::Retry { attempt: 1, .. })));
    assert!(matches!(rx.try_recv(), Ok(Event::Delta(_))));
    handle.join().unwrap();
}

#[tokio::test]
async fn fs_p2_g3_c03_3_request_limit_blocks_the_retry_before_send() {
    let (base, requests, count, handle) = server_sequence(vec![(
        "503 Service Unavailable",
        br#"{"error":{"message":"overloaded"}}"#.to_vec(),
    )]);
    let mut model = Model::without_proxy(&base, None, "test").unwrap();
    let budget = crate::scheduler::Budget::new(
        crate::scheduler::Policy { requests: 1, ..crate::scheduler::Policy::default() },
    );
    model.budget = Some(budget.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
    assert!(error.contains("request_limit"), "{error}");
    assert_eq!(count.load(Ordering::SeqCst), 1, "no second HTTP send past requests=1");
    assert!(
        requests
            .recv()
            .unwrap()
            .starts_with("POST /v1/chat/completions")
    );
    let spend = budget.1.lock().unwrap();
    assert_eq!(spend.requests, 1);
    assert_eq!(spend.in_flight, 0);
    drop(spend);
    handle.join().unwrap();
}

#[tokio::test]
async fn lyon_presend_budget_25_invalid_header_does_not_spend_request_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let mut model = Model::without_proxy(
        &base,
        Some("synthetic\ninvalid-key".into()),
        "test",
    )
    .unwrap();
    let budget = crate::scheduler::Budget::new(
        crate::scheduler::Policy { requests: 1, ..crate::scheduler::Policy::default() },
    );
    model.budget = Some(budget.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
    assert_eq!(error, REQUEST_FAILED);
    assert!(
        listener.accept().is_err(),
        "invalid header must fail before any TCP connection"
    );
    let spend = budget.1.lock().unwrap();
    assert_eq!(
        spend.requests, 0,
        "header preparation before send must not spend a request"
    );
    assert_eq!(spend.in_flight, 0);
}

fn lyon_effort_phrase_gateway(
    reply: impl Fn(&Value) -> (&'static str, String) + Send + 'static,
) -> (
    String,
    mpsc::Receiver<Value>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
            let (mut socket, _) = match listener.accept() {
                Ok(accepted) => accepted,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("accept failed: {error}"),
            };
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head_text = String::from_utf8(head).unwrap();
            let content_len = head_text
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let mut body = vec![0u8; content_len];
            socket.read_exact(&mut body).unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap();
            let (status, response) = reply(&value);
            tx.send(value).unwrap();
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
            let _ = socket.flush();
        }
    });
    (base, rx, stop, handle)
}

fn lyon_effort_phrase_chat_ok() -> String {
    json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": "effort recovered"}
        }],
        "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
    })
    .to_string()
}

#[test]
fn lyon_effort_phrase_not_supported_parameter_is_learned_for_chat_only() {
    let origin = "http://lyon-effort-phrase-unit.invalid";
    let model = "lyon-custom-phrase-model";
    let learned = capabilities::learn_effort_from_400(
        Api::Chat,
        origin,
        model,
        "reasoning_effort is a not-supported parameter",
    )
    .expect("a rejected effort parameter must be learned");
    assert_eq!(learned.mode, EffortMode::Unsupported);
    assert_eq!(learned.source, "learned");
    assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "").source, "fallback");
    capabilities::record_learned_effort(Api::Chat, origin, model, "", learned);
    let chat = detect_effort_spec(Api::Chat, model, Some(origin), "");
    assert_eq!(chat.mode, EffortMode::Unsupported);
    assert_eq!(chat.source, "learned");
    assert_ne!(
        detect_effort_spec(Api::Responses, model, Some(origin), "").source,
        "learned",
        "learning stays scoped to the protocol that rejected it"
    );
    let case_origin = "http://lyon-effort-phrase-case.invalid";
    let case_learned = capabilities::learn_effort_from_400(
        Api::Chat,
        case_origin,
        model,
        "Reasoning_Effort is a Not-Supported Parameter.",
    )
    .expect("the phrase is matched case-insensitively");
    assert_eq!(case_learned.mode, EffortMode::Unsupported);
}

#[tokio::test]
async fn lyon_effort_phrase_xhigh_and_max_retry_once_without_effort_field() {
    for (requested, wire) in [
        (crate::Effort::XHigh, "xhigh"),
        (crate::Effort::Max, "max"),
    ] {
        let ok = lyon_effort_phrase_chat_ok();
        let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
            if body.get("reasoning_effort").is_some() {
                (
                    "400 Bad Request",
                    json!({"error": {"message": "reasoning_effort is a not-supported parameter"}})
                        .to_string(),
                )
            } else {
                ("200 OK", ok.clone())
            }
        });
        let mut model = Model::configure(
            &base,
            None,
            "lyon-custom-phrase-model",
            true,
            Api::Chat,
        )
        .unwrap();
        model.effort = requested;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let result = model
            .complete_with_usage(
                &[json!({"role": "user", "content": "hi"})],
                &[],
                &tx,
            )
            .await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        handle.join().unwrap();
        let seen: Vec<Value> = requests.try_iter().collect();
        assert_eq!(seen.len(), 2, "{wire}: expected exactly one retry, saw {seen:?}");
        assert_eq!(seen[0].get("reasoning_effort"), Some(&json!(wire)), "{wire}");
        assert!(
            seen[1].get("reasoning_effort").is_none(),
            "{wire}: retry still carried an effort field: {}",
            seen[1]
        );
        let (message, _) = result.unwrap_or_else(|error| panic!("{wire}: {error}"));
        assert_eq!(message["content"], "effort recovered", "{wire}");
    }
}

#[test]
fn lyon_effort_phrase_rejected_value_does_not_learn_or_poison_cache() {
    let origin = "http://lyon-effort-phrase-negative.invalid";
    let model = "lyon-custom-negative-model";
    for text in [
        "reasoning_effort 'xhigh' is a not-supported parameter",
        "value 'xhigh' for reasoning_effort is a not-supported value",
    ] {
        assert!(
            capabilities::learn_effort_from_400(Api::Chat, origin, model, text).is_none(),
            "{text}"
        );
        let spec = detect_effort_spec(Api::Chat, model, Some(origin), "");
        assert_ne!(spec.source, "learned", "{text}");
        assert_ne!(spec.mode, EffortMode::Unsupported, "{text}");
        assert_eq!(spec.openai_wire(crate::Effort::High), Some("high"), "{text}");
    }
}

#[tokio::test]
async fn lyon_effort_phrase_rejected_value_keeps_later_turns_sending_effort() {
    let ok = lyon_effort_phrase_chat_ok();
    let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
        if body.get("reasoning_effort") == Some(&json!("xhigh")) {
            (
                "400 Bad Request",
                json!({"error": {"message": "value 'xhigh' for reasoning_effort is a not-supported value"}})
                    .to_string(),
            )
        } else {
            ("200 OK", ok.clone())
        }
    });
    let model_name = "lyon-custom-negative-loop-model";
    let mut model = Model::configure(&base, None, model_name, true, Api::Chat).unwrap();
    model.effort = crate::Effort::XHigh;
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let first = model
        .complete_with_usage(
            &[json!({"role": "user", "content": "first"})],
            &[],
            &tx,
        )
        .await;
    model.effort = crate::Effort::High;
    let second = model
        .complete_with_usage(
            &[json!({"role": "user", "content": "second"})],
            &[],
            &tx,
        )
        .await;
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    handle.join().unwrap();
    let seen: Vec<Value> = requests.try_iter().collect();
    assert_eq!(seen.len(), 3, "expected xhigh, high, high; saw {seen:?}");
    assert_eq!(seen[0].get("reasoning_effort"), Some(&json!("xhigh")));
    assert_eq!(seen[1].get("reasoning_effort"), Some(&json!("high")));
    assert_eq!(
        seen[2].get("reasoning_effort"),
        Some(&json!("high")),
        "a rejected value must not disable effort on later turns"
    );
    let origin = base.strip_suffix("/v1").unwrap();
    assert_ne!(
        detect_effort_spec(Api::Chat, model_name, Some(origin), &model.account_scope()).source,
        "learned"
    );
    assert_eq!(first.unwrap().0["content"], "effort recovered");
    assert_eq!(second.unwrap().0["content"], "effort recovered");
}

#[tokio::test]
async fn lyon_effort_phrase_low_medium_high_control_still_succeeds() {
    for (requested, wire) in [
        (crate::Effort::Low, "low"),
        (crate::Effort::Medium, "medium"),
        (crate::Effort::High, "high"),
    ] {
        let ok = lyon_effort_phrase_chat_ok();
        let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
            if body.get("reasoning_effort").is_some() {
                (
                    "400 Bad Request",
                    json!({"error": {"message": "reasoning_effort is a not-supported parameter"}})
                        .to_string(),
                )
            } else {
                ("200 OK", ok.clone())
            }
        });
        let mut model = Model::configure(
            &base,
            None,
            "lyon-custom-phrase-model",
            true,
            Api::Chat,
        )
        .unwrap();
        model.effort = requested;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let result = model
            .complete_with_usage(
                &[json!({"role": "user", "content": "hi"})],
                &[],
                &tx,
            )
            .await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        handle.join().unwrap();
        let seen: Vec<Value> = requests.try_iter().collect();
        assert_eq!(seen.len(), 2, "{wire}: expected exactly one retry, saw {seen:?}");
        assert_eq!(seen[0].get("reasoning_effort"), Some(&json!(wire)), "{wire}");
        assert!(
            seen[1].get("reasoning_effort").is_none(),
            "{wire}: retry still carried an effort field: {}",
            seen[1]
        );
        let (message, _) = result.unwrap_or_else(|error| panic!("{wire}: {error}"));
        assert_eq!(message["content"], "effort recovered", "{wire}");
    }
}

#[test]
fn lyon_effort_phrase_25_exact_value_message_is_not_learned_or_cached() {
    let origin = "http://lyon-effort-phrase-25-value.invalid";
    let model = "lyon-custom-phrase-25-model";
    let text = "value 'xhigh' for reasoning_effort is a not-supported parameter value";
    assert!(
        capabilities::learn_effort_from_400(Api::Chat, origin, model, text).is_none(),
        "an exact value rejection must not be learned as a rejected parameter"
    );
    let spec = detect_effort_spec(Api::Chat, model, Some(origin), "");
    assert_ne!(spec.source, "learned", "{text}");
    assert_ne!(spec.mode, EffortMode::Unsupported, "{text}");
    assert_eq!(spec.openai_wire(crate::Effort::High), Some("high"), "{text}");
}

#[tokio::test]
async fn lyon_effort_phrase_25_exact_value_rejection_keeps_next_turn_high() {
    let ok = lyon_effort_phrase_chat_ok();
    let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
        if body.get("reasoning_effort") == Some(&json!("xhigh")) {
            (
                "400 Bad Request",
                json!({"error": {"message": "value 'xhigh' for reasoning_effort is a not-supported parameter value"}})
                    .to_string(),
            )
        } else {
            ("200 OK", ok.clone())
        }
    });
    let model_name = "lyon-custom-phrase-25-loop-model";
    let mut model = Model::configure(&base, None, model_name, true, Api::Chat).unwrap();
    model.effort = crate::Effort::XHigh;
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let first = model
        .complete_with_usage(
            &[json!({"role": "user", "content": "first"})],
            &[],
            &tx,
        )
        .await;
    model.effort = crate::Effort::High;
    let second = model
        .complete_with_usage(
            &[json!({"role": "user", "content": "second"})],
            &[],
            &tx,
        )
        .await;
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    handle.join().unwrap();
    let seen: Vec<Value> = requests.try_iter().collect();
    assert_eq!(seen.len(), 3, "expected xhigh, high, high; saw {seen:?}");
    assert_eq!(seen[0].get("reasoning_effort"), Some(&json!("xhigh")));
    assert_eq!(seen[1].get("reasoning_effort"), Some(&json!("high")));
    assert_eq!(
        seen[2].get("reasoning_effort"),
        Some(&json!("high")),
        "an exact value rejection must not disable effort on later turns"
    );
    let origin = base.strip_suffix("/v1").unwrap();
    let spec = detect_effort_spec(Api::Chat, model_name, Some(origin), &model.account_scope());
    assert_ne!(spec.source, "learned");
    assert_ne!(spec.mode, EffortMode::Unsupported);
    assert_eq!(first.unwrap().0["content"], "effort recovered");
    assert_eq!(second.unwrap().0["content"], "effort recovered");
}

#[tokio::test]
async fn lyon_effort_phrase_25_real_field_rejection_retries_once_without_field() {
    for (requested, wire) in [
        (crate::Effort::XHigh, "xhigh"),
        (crate::Effort::Max, "max"),
    ] {
        let ok = lyon_effort_phrase_chat_ok();
        let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
            if body.get("reasoning_effort").is_some() {
                (
                    "400 Bad Request",
                    json!({"error": {"message": "reasoning_effort is a not-supported parameter"}})
                        .to_string(),
                )
            } else {
                ("200 OK", ok.clone())
            }
        });
        let model_name = format!("lyon-custom-phrase-25-field-{wire}-model");
        let mut model =
            Model::configure(&base, None, &model_name, true, Api::Chat).unwrap();
        model.effort = requested;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let result = model
            .complete_with_usage(
                &[json!({"role": "user", "content": "hi"})],
                &[],
                &tx,
            )
            .await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        handle.join().unwrap();
        let seen: Vec<Value> = requests.try_iter().collect();
        assert_eq!(seen.len(), 2, "{wire}: expected exactly one retry, saw {seen:?}");
        assert_eq!(seen[0].get("reasoning_effort"), Some(&json!(wire)), "{wire}");
        assert!(
            seen[1].get("reasoning_effort").is_none(),
            "{wire}: retry still carried an effort field: {}",
            seen[1]
        );
        let (message, _) = result.unwrap_or_else(|error| panic!("{wire}: {error}"));
        assert_eq!(message["content"], "effort recovered", "{wire}");
    }
}
