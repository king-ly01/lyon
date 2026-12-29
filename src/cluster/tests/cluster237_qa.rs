use super::*;
use axum::response::IntoResponse;
use std::sync::atomic::{AtomicUsize, Ordering};

const QA237_ALICE: &str = "alice-qa237-token-0000000000000000";
const QA237_W1: &str = "worker-qa237-token-000000000000000";

fn qa237_broker(lease: u64, timeout: u64) -> Arc<Broker> {
    Broker::new(
        &json!({"alice": QA237_ALICE}).to_string(),
        &json!({"w1": QA237_W1}).to_string(),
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

async fn qa237_serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, task)
}

fn qa237_model(base: &str) -> Model {
    Model::without_proxy(&format!("{base}/v1"), None, "mock").unwrap()
}

fn qa237_authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {QA237_W1}"))
}

async fn qa237_request(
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

async fn qa237_post(base: &str, path: &str, token: &str, body: Value) -> reqwest::Response {
    qa237_request(base, reqwest::Method::POST, path, token, body).await
}

fn qa237_json_answer(content: &str) -> Json<Value> {
    Json(json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": content}
        }]
    }))
}

#[tokio::test]
async fn cluster237_real_broker_lease_expires_after_3s() {
    let b = qa237_broker(3, 30);
    let (base, broker_task) = qa237_serve(router(b)).await;
    let model_started = Arc::new(tokio::sync::Notify::new());
    let release_model = Arc::new(tokio::sync::Notify::new());
    let started = model_started.clone();
    let release = release_model.clone();
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let started = started.clone();
            let release = release.clone();
            async move {
                started.notify_one();
                release.notified().await;
                qa237_json_answer("too late")
            }
        }),
    );
    let (model_base, model_task) = qa237_serve(model_router).await;
    assert!(
        qa237_post(&base, "/jobs", QA237_ALICE, json!({"prompt": "expiry"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA237_W1.into(), qa237_model(&model_base)).unwrap();
    let mut job = worker.post("worker/pull", &json!({})).await.unwrap();
    job["heartbeat_seconds"] = json!(100);
    job["timeout_seconds"] = json!(10);
    let execution = tokio::spawn(async move { worker.execute(&job).await });
    tokio::time::timeout(Duration::from_secs(2), model_started.notified())
        .await
        .unwrap();
    let running: Value =
        qa237_request(&base, reqwest::Method::GET, "/jobs/1", QA237_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(running["status"], "running");
    tokio::time::sleep(Duration::from_millis(3200)).await;
    let expired: Value =
        qa237_request(&base, reqwest::Method::GET, "/jobs/1", QA237_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(expired["status"], "timed_out");
    assert!(expired["text"].is_null());
    release_model.notify_one();
    let executed = tokio::time::timeout(Duration::from_secs(3), execution)
        .await
        .unwrap()
        .unwrap();
    executed.unwrap();
    let after: Value =
        qa237_request(&base, reqwest::Method::GET, "/jobs/1", QA237_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(after["status"], "timed_out");
    assert!(after["text"].is_null());
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster237_real_broker_recovers_after_three_503s() {
    let b = qa237_broker(3, 20);
    let calls = Arc::new(AtomicUsize::new(0));
    let result_calls = calls.clone();
    let broker_router = Router::new()
        .route("/jobs", post(submit))
        .route("/jobs/{id}", get(inspect).delete(remove))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/worker/pull", post(pull))
        .route("/worker/jobs/{id}/heartbeat", post(heartbeat))
        .route(
            "/worker/jobs/{id}/result",
            post(
                move |State(b): State<Arc<Broker>>,
                      h: HeaderMap,
                      Path(id): Path<u64>,
                      body: Bytes| {
                    let result_calls = result_calls.clone();
                    async move {
                        if authenticate(&h, &b.workers).is_err() {
                            return Err(StatusCode::UNAUTHORIZED);
                        }
                        let n = result_calls.fetch_add(1, Ordering::SeqCst);
                        if n < 3 {
                            return Err(StatusCode::SERVICE_UNAVAILABLE);
                        }
                        complete(State(b), h, Path(id), body).await
                    }
                },
            ),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(b.clone());
    let (base, broker_task) = qa237_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { qa237_json_answer("recovered after 503s") }),
    );
    let (model_base, model_task) = qa237_serve(model_router).await;
    assert!(
        qa237_post(&base, "/jobs", QA237_ALICE, json!({"prompt": "recover"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA237_W1.into(), qa237_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    assert_eq!(job["heartbeat_seconds"], json!(1));
    let started = Instant::now();
    worker.execute(&job).await.unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(6500), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(12), "{elapsed:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let result: Value =
        qa237_request(&base, reqwest::Method::GET, "/jobs/1", QA237_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["text"], "recovered after 503s");
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster237_cancel_during_result_backoff_stops_before_next_retry() {
    let b = qa237_broker(3, 30);
    let calls = Arc::new(AtomicUsize::new(0));
    let second_result = Arc::new(tokio::sync::Notify::new());
    let result_calls = calls.clone();
    let second = second_result.clone();
    let broker_router = Router::new()
        .route("/jobs", post(submit))
        .route("/jobs/{id}", get(inspect).delete(remove))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/worker/pull", post(pull))
        .route("/worker/jobs/{id}/heartbeat", post(heartbeat))
        .route(
            "/worker/jobs/{id}/result",
            post(
                move |State(b): State<Arc<Broker>>,
                      h: HeaderMap,
                      Path(id): Path<u64>,
                      body: Bytes| {
                    let result_calls = result_calls.clone();
                    let second = second.clone();
                    async move {
                        if authenticate(&h, &b.workers).is_err() {
                            return Err(StatusCode::UNAUTHORIZED);
                        }
                        let n = result_calls.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            if n == 1 {
                                second.notify_one();
                            }
                            return Err(StatusCode::SERVICE_UNAVAILABLE);
                        }
                        complete(State(b), h, Path(id), body).await
                    }
                },
            ),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(b.clone());
    let (base, broker_task) = qa237_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { qa237_json_answer("cancel backoff") }),
    );
    let (model_base, model_task) = qa237_serve(model_router).await;
    assert!(
        qa237_post(&base, "/jobs", QA237_ALICE, json!({"prompt": "cancel backoff"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA237_W1.into(), qa237_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    assert_eq!(job["heartbeat_seconds"], json!(1));
    let execution = tokio::spawn(async move { worker.execute(&job).await });
    tokio::time::timeout(Duration::from_secs(4), second_result.notified())
        .await
        .unwrap();
    assert!(
        qa237_post(&base, "/jobs/1/cancel", QA237_ALICE, json!({}))
            .await
            .status()
            .is_success()
    );
    let executed = tokio::time::timeout(Duration::from_secs(5), execution)
        .await
        .unwrap()
        .unwrap();
    executed.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let result: Value =
        qa237_request(&base, reqwest::Method::GET, "/jobs/1", QA237_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "cancelled");
    assert!(result["text"].is_null());
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster237_cancel_during_stalled_delivery_stops_promptly() {
    let b = qa237_broker(3, 20);
    let calls = Arc::new(AtomicUsize::new(0));
    let result_started = Arc::new(tokio::sync::Notify::new());
    let result_calls = calls.clone();
    let started = result_started.clone();
    let broker_router = Router::new()
        .route("/jobs", post(submit))
        .route("/jobs/{id}", get(inspect).delete(remove))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/worker/pull", post(pull))
        .route("/worker/jobs/{id}/heartbeat", post(heartbeat))
        .route(
            "/worker/jobs/{id}/result",
            post(move |State(b): State<Arc<Broker>>, h: HeaderMap| {
                let result_calls = result_calls.clone();
                let started = started.clone();
                async move {
                    if authenticate(&h, &b.workers).is_err() {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    result_calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    std::future::pending::<ApiResult>().await
                }
            }),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(b.clone());
    let (base, broker_task) = qa237_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { qa237_json_answer("stalled answer") }),
    );
    let (model_base, model_task) = qa237_serve(model_router).await;
    assert!(
        qa237_post(&base, "/jobs", QA237_ALICE, json!({"prompt": "stalled delivery"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA237_W1.into(), qa237_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    assert_eq!(job["heartbeat_seconds"], json!(1));
    let mut execution = tokio::spawn(async move { worker.execute(&job).await });
    tokio::time::timeout(Duration::from_secs(3), result_started.notified())
        .await
        .unwrap();
    assert!(
        qa237_post(&base, "/jobs/1/cancel", QA237_ALICE, json!({}))
            .await
            .status()
            .is_success()
    );
    let outcome = tokio::time::timeout(Duration::from_secs(4), &mut execution).await;
    if outcome.is_err() {
        execution.abort();
        let _ = execution.await;
    } else {
        let result: Value =
            qa237_request(&base, reqwest::Method::GET, "/jobs/1", QA237_ALICE, json!({}))
                .await
                .json()
                .await
                .unwrap();
        assert_eq!(result["status"], "cancelled");
        assert!(result["text"].is_null());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    broker_task.abort();
    model_task.abort();
    match outcome {
        Ok(joined) => joined.unwrap().unwrap(),
        Err(_) => panic!("stalled result delivery was not cancelled promptly"),
    }
}

#[tokio::test]
async fn cluster237_strict_deadline_no_late_result_retry() {
    let started = Instant::now();
    let calls = Arc::new(AtomicUsize::new(0));
    let times = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let result_calls = calls.clone();
    let result_times = times.clone();
    let broker_router = Router::new()
        .route(
            "/worker/jobs/1/heartbeat",
            post(|| async { Json(json!({"active": true})) }),
        )
        .route(
            "/worker/jobs/1/result",
            post(move |headers: HeaderMap| {
                let result_calls = result_calls.clone();
                let result_times = result_times.clone();
                async move {
                    if !qa237_authorized(&headers) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    let n = result_calls.fetch_add(1, Ordering::SeqCst);
                    result_times.lock().await.push(started.elapsed());
                    if n == 0 {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    Ok(Json(json!({"accepted": true})))
                }
            }),
        );
    let (broker_base, broker_task) = qa237_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { qa237_json_answer("late retry answer") }),
    );
    let (model_base, model_task) = qa237_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA237_W1.into(), qa237_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "deadline-retry",
        "heartbeat_seconds": 100,
        "timeout_seconds": 1
    });
    let outcome = worker.execute(&job).await;
    let elapsed = started.elapsed();
    let error = outcome.unwrap_err().to_string();
    assert_eq!(error, "broker result failed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let times = times.lock().await.clone();
    assert_eq!(times.len(), 1);
    assert!(times.iter().all(|t| *t < Duration::from_secs(1)), "{times:?}");
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster237_strict_deadline_drops_stalled_result_send() {
    let calls = Arc::new(AtomicUsize::new(0));
    let result_calls = calls.clone();
    let broker_router = Router::new()
        .route(
            "/worker/jobs/1/heartbeat",
            post(|| async { Json(json!({"active": true})) }),
        )
        .route(
            "/worker/jobs/1/result",
            post(move |headers: HeaderMap| {
                let result_calls = result_calls.clone();
                async move {
                    if !qa237_authorized(&headers) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    result_calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(2000)).await;
                    Ok(Json(json!({"accepted": true})))
                }
            }),
        );
    let (broker_base, broker_task) = qa237_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { qa237_json_answer("stalled deadline answer") }),
    );
    let (model_base, model_task) = qa237_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA237_W1.into(), qa237_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "deadline-stalled",
        "heartbeat_seconds": 100,
        "timeout_seconds": 1
    });
    let started = Instant::now();
    let outcome = worker.execute(&job).await;
    let elapsed = started.elapsed();
    let error = outcome.unwrap_err().to_string();
    assert_eq!(error, "broker result failed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(1700), "{elapsed:?}");
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster237_nonstream_ok_with_256k_nul_sanitized_before_cap() {
    let payload = format!("ok{}", "\0".repeat(256 * 1024));
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let payload = payload.clone();
            async move {
                Json(json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": payload}
                    }]
                }))
            }
        }),
    );
    let (model_base, model_task) = qa237_serve(model_router).await;
    let (base, broker_task) = qa237_serve(router(qa237_broker(3, 60))).await;
    assert!(
        qa237_post(
            &base,
            "/jobs",
            QA237_ALICE,
            json!({"prompt": "nonstream nul cap"})
        )
        .await
        .status()
        .is_success()
    );
    let worker = Worker::new(&base, QA237_W1.into(), qa237_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    worker.execute(&job).await.unwrap();
    let result: Value =
        qa237_request(&base, reqwest::Method::GET, "/jobs/1", QA237_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["text"], "ok");
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster237_retry_after_503_ok_with_256k_nul_sanitized_before_cap() {
    let payload = Arc::new(format!("ok{}", "\0".repeat(256 * 1024)));
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let payload_seen = payload.clone();
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let seen = seen.clone();
            let payload = payload_seen.clone();
            async move {
                let attempt = seen.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": {"message": "busy"}})),
                    )
                        .into_response();
                }
                Json(json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": payload.as_str()}
                    }]
                }))
                .into_response()
            }
        }),
    );
    let (model_base, model_task) = qa237_serve(model_router).await;
    let (base, broker_task) = qa237_serve(router(qa237_broker(3, 60))).await;
    assert!(
        qa237_post(
            &base,
            "/jobs",
            QA237_ALICE,
            json!({"prompt": "retry nul cap"})
        )
        .await
        .status()
        .is_success()
    );
    let worker = Worker::new(&base, QA237_W1.into(), qa237_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    worker.execute(&job).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let result: Value =
        qa237_request(&base, reqwest::Method::GET, "/jobs/1", QA237_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["text"], "ok");
    broker_task.abort();
    model_task.abort();
}
