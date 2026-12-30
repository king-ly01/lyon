use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const QA253_W1: &str = "worker-qa253-token-000000000000000";

pub(super) fn qa253_authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {QA253_W1}"))
}

pub(super) async fn qa253_serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, task)
}

pub(super) fn qa253_worker(base: &str) -> Worker {
    let model = Model::without_proxy("http://127.0.0.1:9/v1", None, "mock").unwrap();
    Worker::new(base, QA253_W1.into(), model).unwrap()
}

pub(super) fn qa253_beats() -> (tokio::sync::watch::Sender<bool>, Heartbeat) {
    let (refuse, cancelled) = tokio::sync::watch::channel(false);
    let beats = Heartbeat {
        cancelled,
        task: tokio::spawn(std::future::pending::<()>()),
    };
    (refuse, beats)
}

/// Exact legal result payload: RESULT_LIMIT bytes of printable text. Every
/// quote expands to `\"` during serde_json serialization, maximizing the
/// serialized size of a legal 256 KiB result without using illegal text.
pub(super) fn qa253_payload() -> Value {
    let text = "\"".repeat(RESULT_LIMIT);
    assert_eq!(text.len(), RESULT_LIMIT);
    assert!(text.bytes().all(|b| b.is_ascii_graphic()));
    json!({"status": "succeeded", "text": text})
}

/// Calibrate a deadline that passes the pre-serialization clock check but
/// is exhausted by the synchronous `.json(value)` serialization that
/// follows it in Worker::deliver. The deadline sits halfway through a
/// measured serialization of the same legal 256 KiB Value.
pub(super) fn qa253_deadline_crossed_by_serialization(
    value: &Value,
) -> (Instant, Duration, Duration) {
    let encoded = serde_json::to_vec(value).unwrap();
    assert!(encoded.len() > RESULT_LIMIT);
    let mut samples = Vec::with_capacity(3);
    for _ in 0..3 {
        let started = Instant::now();
        let encoded = serde_json::to_vec(value).unwrap();
        samples.push(started.elapsed());
        assert!(encoded.len() > RESULT_LIMIT);
    }
    samples.sort();
    let measured = samples[1];
    let margin = measured / 2;
    assert!(
        margin >= Duration::from_micros(100),
        "serialization of legal 256 KiB payload too fast to calibrate: {measured:?}"
    );
    (Instant::now() + margin, margin, measured)
}

/// Ordinary loopback can observe only HTTP server receipt, not the first
/// poll of the reqwest send future. At this deadline the candidate still
/// starts polling the send after serialization, but the timer is already
/// expired in the same select poll, so the dropped request may never
/// reach the server. This test records receipt; the instrumented copy is
/// the authoritative first-send-poll check.
#[tokio::test]
async fn cluster253_loopback_256k_serialization_expired_no_http_receipt() {
    let calls = Arc::new(AtomicUsize::new(0));
    let receipt = calls.clone();
    let broker_router = Router::new().route(
        "/worker/jobs/1/result",
        post(move |headers: HeaderMap| {
            let receipt = receipt.clone();
            async move {
                if !qa253_authorized(&headers) {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                receipt.fetch_add(1, Ordering::SeqCst);
                Ok(Json(json!({"accepted": true})))
            }
        }),
    );
    let (base, broker_task) = qa253_serve(broker_router).await;
    let worker = qa253_worker(&base);
    let value = qa253_payload();
    let (_refuse, mut beats) = qa253_beats();
    let (deadline, margin, measured) = qa253_deadline_crossed_by_serialization(&value);
    let started = Instant::now();
    let outcome = worker
        .deliver("1", &value, deadline, &mut beats, true)
        .await;
    let elapsed = started.elapsed();
    let received = calls.load(Ordering::SeqCst);
    broker_task.abort();
    beats.task.abort();
    let error = outcome
        .expect_err("deliver must fail once serialization exhausts the deadline")
        .to_string();
    assert_eq!(error, "broker result failed");
    assert_eq!(
        received, 0,
        "loopback server received result POST after serialization exhausted deadline \
         (elapsed {elapsed:?}, margin {margin:?}, measured {measured:?})"
    );
}

#[test]
fn cluster253_final_text_authoritative_content_wins_and_sanitizes_before_cap() {
    // Final string content is authoritative over progress-order deltas,
    // even when the delta buffer overflowed.
    assert_eq!(
        final_text(&json!({"content": "AB"}), "BA", true).unwrap(),
        "AB"
    );
    assert_eq!(
        final_text(&json!({"content": "A\u{1b}B\n\t"}), "ignored", false).unwrap(),
        "AB\n\t"
    );
    // Control characters are removed before checking the 256 KiB cap.
    let raw_over = format!("{}\u{1b}", "x".repeat(RESULT_LIMIT));
    assert!(raw_over.len() > RESULT_LIMIT);
    let clean = final_text(&json!({"content": raw_over}), "", false).unwrap();
    assert_eq!(clean.len(), RESULT_LIMIT);
    assert_eq!(clean, "x".repeat(RESULT_LIMIT));
    let too_large = "x".repeat(RESULT_LIMIT + 1);
    assert_eq!(
        final_text(&json!({"content": too_large}), "", false)
            .unwrap_err()
            .to_string(),
        "cluster result too large"
    );
}

#[test]
fn cluster253_final_text_absent_or_nonstring_falls_back_to_deltas() {
    // Only absent or non-string content falls back to the bounded delta
    // buffer; a present empty string is still authoritative.
    for message in [
        json!({}),
        json!({"content": null}),
        json!({"content": 123}),
        json!({"content": ["A", "B"]}),
    ] {
        assert_eq!(final_text(&message, "BA", false).unwrap(), "BA");
    }
    assert_eq!(final_text(&json!({"content": ""}), "BA", false).unwrap(), "");
    assert_eq!(
        final_text(&json!({}), "BA", true)
            .unwrap_err()
            .to_string(),
        "cluster result too large"
    );
}

#[test]
fn cluster253_delta_overflow_rejects_fallback_without_truncation() {
    let mut text = String::new();
    assert!(append(
        &mut text,
        crate::progress::Event::Delta("x".repeat(RESULT_LIMIT))
    ));
    assert_eq!(text.len(), RESULT_LIMIT);
    let exact = text.clone();
    assert!(!append(
        &mut text,
        crate::progress::Event::Delta("y".into())
    ));
    assert_eq!(text, exact);
    assert_eq!(text.len(), RESULT_LIMIT);

    // The authoritative final string still wins despite delta overflow.
    assert_eq!(
        final_text(&json!({"content": "AB"}), &text, true).unwrap(),
        "AB"
    );
    // Without authoritative string content, overflow rejects rather than
    // returning the truncated 256 KiB delta buffer.
    assert_eq!(
        final_text(&json!({}), &text, true)
            .unwrap_err()
            .to_string(),
        "cluster result too large"
    );
    assert_eq!(
        final_text(&json!({"content": null}), &text, true)
            .unwrap_err()
            .to_string(),
        "cluster result too large"
    );
}
