use super::*;
use crate::model::{
    Api,
    wire::{AuthMode, Options},
};
use axum::response::IntoResponse;
use std::sync::atomic::{AtomicUsize, Ordering};

const QA247_ALICE: &str = "alice-qa247-token-0000000000000000";
const QA247_W1: &str = "worker-qa247-token-000000000000000";

fn qa247_broker(lease: u64, timeout: u64) -> Arc<Broker> {
    Broker::new(
        &json!({"alice": QA247_ALICE}).to_string(),
        &json!({"w1": QA247_W1}).to_string(),
        Limits {
            jobs: 8,
            pending: 4,
            per_user: 4,
            lease: Duration::from_secs(lease),
            timeout: Duration::from_secs(timeout),
        },
    )
    .unwrap()
}

async fn qa247_serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, task)
}

fn qa247_model(base: &str) -> Model {
    Model::without_proxy(&format!("{base}/v1"), None, "mock").unwrap()
}

fn qa247_authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {QA247_W1}"))
}

async fn qa247_request(
    base: &str,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Value,
) -> reqwest::Response {
    Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .request(method, format!("{base}{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn qa247_post(base: &str, path: &str, token: &str, body: Value) -> reqwest::Response {
    qa247_request(base, reqwest::Method::POST, path, token, body).await
}

fn qa247_crc32(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

fn qa247_aws_header(name: &str, value: &str) -> Vec<u8> {
    let mut out = vec![name.len() as u8];
    out.extend_from_slice(name.as_bytes());
    out.push(7);
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    out
}

fn qa247_aws_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let headers: Vec<u8> =
        headers.iter().flat_map(|(name, value)| qa247_aws_header(name, value)).collect();
    let mut out = Vec::with_capacity(16 + headers.len() + payload.len());
    out.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    out.extend_from_slice(&qa247_crc32(&out).to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(payload);
    out.extend_from_slice(&qa247_crc32(&out).to_be_bytes());
    out
}

fn qa247_aws_event(event: &str, payload: &Value) -> Vec<u8> {
    qa247_aws_frame(
        &[
            (":message-type", "event"),
            (":event-type", event),
            (":content-type", "application/json"),
        ],
        payload.to_string().as_bytes(),
    )
}

/// R-DEEP-P1-15: cancellation first observed while the model request is
/// still in flight must stop without posting any result, even when the
/// result endpoint is stalled forever.
#[tokio::test]
async fn cluster247_model_inflight_heartbeat_refusal_no_result_post() {
    let b = qa247_broker(3, 30);
    let result_posts = Arc::new(AtomicUsize::new(0));
    let posts = result_posts.clone();
    let broker_router = Router::new()
        .route("/jobs", post(submit))
        .route("/jobs/{id}", get(inspect).delete(remove))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/worker/pull", post(pull))
        .route("/worker/jobs/{id}/heartbeat", post(heartbeat))
        .route(
            "/worker/jobs/{id}/result",
            post(move |headers: HeaderMap| {
                let posts = posts.clone();
                async move {
                    if !qa247_authorized(&headers) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    posts.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<ApiResult>().await
                }
            }),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(b);
    let (base, broker_task) = qa247_serve(broker_router).await;
    let model_started = Arc::new(tokio::sync::Notify::new());
    let started = model_started.clone();
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let started = started.clone();
            async move {
                started.notify_one();
                std::future::pending::<Json<Value>>().await
            }
        }),
    );
    let (model_base, model_task) = qa247_serve(model_router).await;
    assert!(
        qa247_post(&base, "/jobs", QA247_ALICE, json!({"prompt": "cancel inflight"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA247_W1.into(), qa247_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    assert_eq!(job["heartbeat_seconds"], json!(1));
    let mut execution = tokio::spawn(async move { worker.execute(&job).await });
    tokio::time::timeout(Duration::from_secs(3), model_started.notified())
        .await
        .expect("model request did not start");
    assert!(
        qa247_post(&base, "/jobs/1/cancel", QA247_ALICE, json!({}))
            .await
            .status()
            .is_success()
    );
    let finished = match tokio::time::timeout(
        Duration::from_millis(2500),
        &mut execution,
    )
    .await
    {
        Ok(joined) => {
            joined.unwrap().unwrap();
            true
        }
        Err(_) => {
            execution.abort();
            let _ = execution.await;
            false
        }
    };
    let posts = result_posts.load(Ordering::SeqCst);
    broker_task.abort();
    model_task.abort();
    assert_eq!(posts, 0, "worker posted a result after heartbeat refusal");
    assert!(
        finished,
        "worker did not exit promptly after heartbeat refusal with a stalled result endpoint"
    );
}

/// R-DEEP-P1-15: Bedrock assembles final content by block index. Deltas
/// arrive as index 1 "B" then index 0 "A"; the worker must deliver the
/// decoder's authoritative final text "AB", not the progress order "BA".
#[tokio::test]
async fn cluster247_bedrock_final_content_order_authoritative() {
    let mut body = qa247_aws_event("messageStart", &json!({"message":{"role":"assistant"}}));
    body.extend(qa247_aws_event(
        "contentBlockDelta",
        &json!({"contentBlockIndex": 1, "delta": {"text": "B"}}),
    ));
    body.extend(qa247_aws_event(
        "contentBlockStop",
        &json!({"contentBlockIndex": 1}),
    ));
    body.extend(qa247_aws_event(
        "contentBlockDelta",
        &json!({"contentBlockIndex": 0, "delta": {"text": "A"}}),
    ));
    body.extend(qa247_aws_event(
        "contentBlockStop",
        &json!({"contentBlockIndex": 0}),
    ));
    body.extend(qa247_aws_event("messageStop", &json!({"stopReason":"end_turn"})));
    body.extend(qa247_aws_event(
        "metadata",
        &json!({"usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}}),
    ));
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let model_router = Router::new().route(
        "/model/{id}/converse-stream",
        post(move || {
            let body = body.clone();
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                (
                    [("content-type", "application/vnd.amazon.eventstream")],
                    axum::body::Body::from(body),
                )
                    .into_response()
            }
        }),
    );
    let (model_base, model_task) = qa247_serve(model_router).await;
    let model = Model::configure_with(
        &model_base,
        Some("bedrock-fixture-key-000000000000".into()),
        "anthropic.claude-3-5-sonnet-20240620-v1:0",
        true,
        Api::Bedrock,
        Options {
            region: Some("us-east-1".into()),
            auth: Some(AuthMode::Bearer),
            ..Default::default()
        },
    )
    .unwrap();
    let (base, broker_task) = qa247_serve(router(qa247_broker(3, 60))).await;
    assert!(
        qa247_post(&base, "/jobs", QA247_ALICE, json!({"prompt": "bedrock order"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA247_W1.into(), model).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    worker.execute(&job).await.unwrap();
    let result: Value =
        qa247_request(&base, reqwest::Method::GET, "/jobs/1", QA247_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    broker_task.abort();
    model_task.abort();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["text"], "AB");
}

/// R-DEEP-P1-15: deliver must use the absolute deadline and recheck it
/// before accepting a response. A large payload serialized after the
/// relative timeout is computed makes a real loopback 200 response arrive
/// after the deadline; the old code extends the timeout and accepts it.
#[tokio::test]
async fn cluster247_strict_deadline_rejects_late_result_acceptance() {
    let calls = Arc::new(AtomicUsize::new(0));
    let result_calls = calls.clone();
    let broker_router = Router::new().route(
        "/worker/jobs/1/result",
        post(move |headers: HeaderMap| {
            let result_calls = result_calls.clone();
            async move {
                if !qa247_authorized(&headers) {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                result_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Json(json!({"accepted": true})))
            }
        }),
    );
    let (broker_base, broker_task) = qa247_serve(broker_router).await;
    let worker =
        Worker::new(&broker_base, QA247_W1.into(), qa247_model("http://127.0.0.1:9")).unwrap();
    let (_refuse, cancelled) = tokio::sync::watch::channel(false);
    let mut beats = Heartbeat {
        cancelled,
        task: tokio::spawn(std::future::pending::<()>()),
    };
    let value = json!({"status":"succeeded","text":"x".repeat(64 * 1024 * 1024)});
    let deadline = Instant::now() + Duration::from_millis(300);
    let started = Instant::now();
    let outcome = worker.deliver("1", &value, deadline, &mut beats, true).await;
    let elapsed = started.elapsed();
    let calls = calls.load(Ordering::SeqCst);
    broker_task.abort();
    assert!(
        outcome.is_err(),
        "late result response was accepted after the absolute deadline (elapsed {elapsed:?})"
    );
    assert!(calls <= 1, "unexpected result attempts: {calls}");
}

/// R-DEEP-P1-15: after a model timeout the single `failed` report is
/// bounded by the 3 s allowance even if the result endpoint stalls, and
/// makes exactly one attempt.
#[tokio::test]
async fn cluster247_model_timeout_single_bounded_failure_report() {
    let calls = Arc::new(AtomicUsize::new(0));
    let result_calls = calls.clone();
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = bodies.clone();
    let broker_router = Router::new()
        .route(
            "/worker/jobs/1/heartbeat",
            post(|| async { Json(json!({"active": true})) }),
        )
        .route(
            "/worker/jobs/1/result",
            post(move |headers: HeaderMap, body: Bytes| {
                let result_calls = result_calls.clone();
                let recorded = recorded.clone();
                async move {
                    if !qa247_authorized(&headers) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    result_calls.fetch_add(1, Ordering::SeqCst);
                    let value: Value = serde_json::from_slice(&body).unwrap();
                    recorded.lock().await.push(value);
                    std::future::pending::<ApiResult>().await
                }
            }),
        );
    let (broker_base, broker_task) = qa247_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { std::future::pending::<Json<Value>>().await }),
    );
    let (model_base, model_task) = qa247_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA247_W1.into(), qa247_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "timeout stalled report",
        "heartbeat_seconds": 100,
        "timeout_seconds": 1
    });
    let started = Instant::now();
    let error = worker.execute(&job).await.unwrap_err().to_string();
    let elapsed = started.elapsed();
    broker_task.abort();
    model_task.abort();
    assert_eq!(error, "broker result failed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let bodies = bodies.lock().await.clone();
    assert_eq!(bodies, vec![json!({"status": "failed"})]);
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(5200), "{elapsed:?}");
}

/// R-DEEP-P1-15: a rejected single failure report after model timeout is
/// not retried.
#[tokio::test]
async fn cluster247_model_timeout_rejected_failure_report_single_attempt() {
    let calls = Arc::new(AtomicUsize::new(0));
    let result_calls = calls.clone();
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = bodies.clone();
    let broker_router = Router::new()
        .route(
            "/worker/jobs/1/heartbeat",
            post(|| async { Json(json!({"active": true})) }),
        )
        .route(
            "/worker/jobs/1/result",
            post(move |headers: HeaderMap, body: Bytes| {
                let result_calls = result_calls.clone();
                let recorded = recorded.clone();
                async move {
                    if !qa247_authorized(&headers) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    result_calls.fetch_add(1, Ordering::SeqCst);
                    let value: Value = serde_json::from_slice(&body).unwrap();
                    recorded.lock().await.push(value);
                    Err::<Json<Value>, StatusCode>(StatusCode::SERVICE_UNAVAILABLE)
                }
            }),
        );
    let (broker_base, broker_task) = qa247_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { std::future::pending::<Json<Value>>().await }),
    );
    let (model_base, model_task) = qa247_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA247_W1.into(), qa247_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "timeout rejected report",
        "heartbeat_seconds": 100,
        "timeout_seconds": 1
    });
    let started = Instant::now();
    let error = worker.execute(&job).await.unwrap_err().to_string();
    let elapsed = started.elapsed();
    broker_task.abort();
    model_task.abort();
    assert_eq!(error, "broker result failed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let bodies = bodies.lock().await.clone();
    assert_eq!(bodies, vec![json!({"status": "failed"})]);
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}
