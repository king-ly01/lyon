use super::*;
use axum::response::IntoResponse;
use std::sync::atomic::{AtomicUsize, Ordering};

const QA_ALICE: &str = "alice-qa-token-000000000000000000";
const QA_W1: &str = "worker-qa-token-00000000000000000";

fn qa_broker() -> Arc<Broker> {
    Broker::new(
        &json!({"alice": QA_ALICE}).to_string(),
        &json!({"w1": QA_W1}).to_string(),
        Limits {
            jobs: 8,
            pending: 4,
            per_user: 4,
            lease: Duration::from_secs(3),
            timeout: Duration::from_secs(60),
        },
    )
    .unwrap()
}

async fn qa_serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, task)
}

fn qa_model(base: &str) -> Model {
    Model::without_proxy(&format!("{base}/v1"), None, "mock").unwrap()
}

fn qa_authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {QA_W1}"))
}

async fn qa_request(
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

async fn qa_post(base: &str, path: &str, token: &str, body: Value) -> reqwest::Response {
    qa_request(base, reqwest::Method::POST, path, token, body).await
}

fn json_answer(content: &'static str) -> impl IntoResponse {
    Json(json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": content}
        }]
    }))
}

#[tokio::test]
async fn cluster235_non_streamed_json_content() {
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { json_answer("non-streamed answer") }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let (base, task) = qa_serve(router(qa_broker())).await;
    assert!(
        qa_post(&base, "/jobs", QA_ALICE, json!({"prompt": "non-streamed"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    worker.execute(&job).await.unwrap();
    let result: Value =
        qa_request(&base, reqwest::Method::GET, "/jobs/1", QA_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["text"], "non-streamed answer");
    task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_retried_model_returns_clean_final_text() {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let seen = seen.clone();
            async move {
                let attempt = seen.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": {"message": "busy"}})),
                    )
                        .into_response();
                }
                let stream = concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"clean \"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"final\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                ([("content-type", "text/event-stream")], stream).into_response()
            }
        }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let (base, task) = qa_serve(router(qa_broker())).await;
    assert!(
        qa_post(&base, "/jobs", QA_ALICE, json!({"prompt": "retry"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    worker.execute(&job).await.unwrap();
    let result: Value =
        qa_request(&base, reqwest::Method::GET, "/jobs/1", QA_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["text"], "clean final");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_partial_delta_cut_is_not_retried() {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                let stream = concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"partial \"},\"finish_reason\":null}]}\n\n",
                    "data: {broken\n\n"
                );
                ([("content-type", "text/event-stream")], stream).into_response()
            }
        }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let (base, task) = qa_serve(router(qa_broker())).await;
    assert!(
        qa_post(&base, "/jobs", QA_ALICE, json!({"prompt": "partial"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    worker.execute(&job).await.unwrap();
    let result: Value =
        qa_request(&base, reqwest::Method::GET, "/jobs/1", QA_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "failed");
    assert!(result["text"].is_null());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_transient_heartbeat_then_success() {
    let beats = Arc::new(AtomicUsize::new(0));
    let beat_seen = beats.clone();
    let result_body = Arc::new(Mutex::new(None::<Value>));
    let recorded = result_body.clone();
    let broker_router = Router::new()
        .route(
            "/worker/jobs/1/heartbeat",
            post(move |headers: HeaderMap| {
                let beat_seen = beat_seen.clone();
                async move {
                    if !qa_authorized(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let n = beat_seen.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": "busy"})),
                        )
                            .into_response();
                    }
                    Json(json!({"active": true})).into_response()
                }
            }),
        )
        .route(
            "/worker/jobs/1/result",
            post(move |headers: HeaderMap, body: Bytes| {
                let recorded = recorded.clone();
                async move {
                    if !qa_authorized(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let value: Value = serde_json::from_slice(&body).unwrap();
                    *recorded.lock().await = Some(value);
                    Json(json!({"accepted": true})).into_response()
                }
            }),
        );
    let (broker_base, broker_task) = qa_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(1300)).await;
            json_answer("after transient heartbeat")
        }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "heartbeat",
        "heartbeat_seconds": 1,
        "timeout_seconds": 10
    });
    let started = Instant::now();
    worker.execute(&job).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let value = result_body.lock().await.clone().expect("result submitted");
    assert_eq!(value, json!({"status": "succeeded", "text": "after transient heartbeat"}));
    assert!(beats.load(Ordering::SeqCst) >= 2);
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_definitive_heartbeat_404_on_cancellation() {
    let (base, task) = qa_serve(router(qa_broker())).await;
    assert!(
        qa_post(&base, "/jobs", QA_ALICE, json!({"prompt": "cancel"}))
            .await
            .status()
            .is_success()
    );
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { std::future::pending::<Json<Value>>().await }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let worker = Worker::new(&base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    assert!(
        qa_post(&base, "/jobs/1/cancel", QA_ALICE, json!({}))
            .await
            .status()
            .is_success()
    );
    let started = Instant::now();
    worker.execute(&job).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    let result: Value =
        qa_request(&base, reqwest::Method::GET, "/jobs/1", QA_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "cancelled");
    assert!(result["text"].is_null());
    task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_transient_result_then_accept_same_body() {
    let calls = Arc::new(AtomicUsize::new(0));
    let result_calls = calls.clone();
    let bodies = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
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
                    if !qa_authorized(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let n = result_calls.fetch_add(1, Ordering::SeqCst);
                    recorded.lock().await.push(body.to_vec());
                    if n == 0 {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": "busy"})),
                        )
                            .into_response();
                    }
                    Json(json!({"accepted": true})).into_response()
                }
            }),
        );
    let (broker_base, broker_task) = qa_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { json_answer("final answer") }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "result",
        "heartbeat_seconds": 100,
        "timeout_seconds": 5
    });
    let started = Instant::now();
    worker.execute(&job).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(900));
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1]);
    let value: Value = serde_json::from_slice(&bodies[0]).unwrap();
    assert_eq!(value, json!({"status": "succeeded", "text": "final answer"}));
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_fatal_result_response_is_not_retried() {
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
                    if !qa_authorized(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    result_calls.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": "invalid result"})),
                    )
                        .into_response()
                }
            }),
        );
    let (broker_base, broker_task) = qa_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { json_answer("fatal result") }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "fatal",
        "heartbeat_seconds": 100,
        "timeout_seconds": 5
    });
    let started = Instant::now();
    let error = worker.execute(&job).await.unwrap_err().to_string();
    assert_eq!(error, "broker rejected result");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_job_deadline_submits_failed_status() {
    let result_body = Arc::new(Mutex::new(None::<Value>));
    let recorded = result_body.clone();
    let broker_router = Router::new()
        .route(
            "/worker/jobs/1/heartbeat",
            post(|| async { Json(json!({"active": true})) }),
        )
        .route(
            "/worker/jobs/1/result",
            post(move |headers: HeaderMap, body: Bytes| {
                let recorded = recorded.clone();
                async move {
                    if !qa_authorized(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let value: Value = serde_json::from_slice(&body).unwrap();
                    *recorded.lock().await = Some(value);
                    Json(json!({"accepted": true})).into_response()
                }
            }),
        );
    let (broker_base, broker_task) = qa_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { std::future::pending::<Json<Value>>().await }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "deadline",
        "heartbeat_seconds": 100,
        "timeout_seconds": 1
    });
    let started = Instant::now();
    worker.execute(&job).await.unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(800));
    assert!(elapsed < Duration::from_secs(4));
    assert_eq!(
        result_body.lock().await.clone().expect("failed result submitted"),
        json!({"status": "failed"})
    );
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_result_retry_stops_at_deadline() {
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
                    if !qa_authorized(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    result_calls.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": "busy"})),
                    )
                        .into_response()
                }
            }),
        );
    let (broker_base, broker_task) = qa_serve(broker_router).await;
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { json_answer("late answer") }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let worker = Worker::new(&broker_base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "deadline-result",
        "heartbeat_seconds": 100,
        "timeout_seconds": 1
    });
    let started = Instant::now();
    let error = worker.execute(&job).await.unwrap_err().to_string();
    let elapsed = started.elapsed();
    assert_eq!(error, "broker result failed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(elapsed >= Duration::from_millis(900));
    assert!(elapsed < Duration::from_secs(4));
    broker_task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_expired_lease_rejects_heartbeat() {
    let b = qa_broker();
    let (base, task) = qa_serve(router(b.clone())).await;
    assert!(
        qa_post(&base, "/jobs", QA_ALICE, json!({"prompt": "expired-heartbeat"}))
            .await
            .status()
            .is_success()
    );
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async { std::future::pending::<Json<Value>>().await }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let worker = Worker::new(&base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    {
        let mut q = b.queue.lock().await;
        let stored = q.jobs.get_mut(&1).unwrap();
        let JobState::Running { heartbeat, .. } = &mut stored.state else {
            panic!("job should be running");
        };
        *heartbeat = Instant::now() - Duration::from_secs(4);
    }
    let started = Instant::now();
    worker.execute(&job).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    let result: Value =
        qa_request(&base, reqwest::Method::GET, "/jobs/1", QA_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "timed_out");
    assert!(result["text"].is_null());
    task.abort();
    model_task.abort();
}

#[tokio::test]
async fn cluster235_expired_lease_late_result_is_terminal() {
    let b = qa_broker();
    let (base, task) = qa_serve(router(b.clone())).await;
    assert!(
        qa_post(&base, "/jobs", QA_ALICE, json!({"prompt": "expired-result"}))
            .await
            .status()
            .is_success()
    );
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(3400)).await;
            json_answer("too late")
        }),
    );
    let (model_base, model_task) = qa_serve(model_router).await;
    let worker = Worker::new(&base, QA_W1.into(), qa_model(&model_base)).unwrap();
    let mut job = worker.post("worker/pull", &json!({})).await.unwrap();
    job["heartbeat_seconds"] = json!(100);
    job["timeout_seconds"] = json!(10);
    let started = Instant::now();
    worker.execute(&job).await.unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(3300));
    assert!(elapsed < Duration::from_secs(7));
    let result: Value =
        qa_request(&base, reqwest::Method::GET, "/jobs/1", QA_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(result["status"], "timed_out");
    assert!(result["text"].is_null());
    task.abort();
    model_task.abort();
}

#[tokio::test]
#[ignore]
async fn cluster235_sigterm_child_helper() {
    let broker = std::env::var("LYON_CLUSTER_QA_BROKER").unwrap();
    let model_url = std::env::var("LYON_CLUSTER_QA_MODEL").unwrap();
    let model = Model::without_proxy(&model_url, None, "mock").unwrap();
    run(Cluster::Worker { broker }, Some(model)).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn cluster235_sigterm_exits_worker_child_cleanly() {
    use std::process::{Command, Stdio};
    let pulled = Arc::new(tokio::sync::Notify::new());
    let notify = pulled.clone();
    let broker_router = Router::new().route(
        "/worker/pull",
        post(move |headers: HeaderMap| {
            let notify = notify.clone();
            async move {
                if !qa_authorized(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                notify.notify_one();
                Json(Value::Null).into_response()
            }
        }),
    );
    let (base, task) = qa_serve(broker_router).await;
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(&exe)
        .args(["--ignored", "--nocapture", "cluster235_sigterm_child_helper"])
        .env("LYON_CLUSTER_WORKER_TOKEN", QA_W1)
        .env("LYON_CLUSTER_QA_BROKER", &base)
        .env("LYON_CLUSTER_QA_MODEL", "http://127.0.0.1:9/v1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), pulled.notified())
        .await
        .expect("child did not poll broker");
    let started = Instant::now();
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("SIGTERM did not stop worker child");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        status.success(),
        "worker should exit cleanly on SIGTERM, got {status:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    task.abort();
}
