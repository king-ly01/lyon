use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const B_ALICE: &str = "alice-boundary-token-0000000000000000";
const B_W1: &str = "worker-boundary-token-000000000000000";

fn b_broker() -> Arc<Broker> {
    Broker::new(
        &json!({"alice": B_ALICE}).to_string(),
        &json!({"w1": B_W1}).to_string(),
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

async fn b_serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, task)
}

fn b_model(base: &str) -> Model {
    Model::without_proxy(&format!("{base}/v1"), None, "mock").unwrap()
}

fn b_authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {B_W1}"))
}

async fn b_request(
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

async fn b_post(base: &str, path: &str, token: &str, body: Value) -> reqwest::Response {
    b_request(base, reqwest::Method::POST, path, token, body).await
}

fn b_json_answer(content: &str) -> Json<Value> {
    Json(json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": content}
        }]
    }))
}

#[tokio::test]
async fn boundary_worker_accepts_exact_256k_result() {
    let payload = "x".repeat(RESULT_LIMIT);
    let served = payload.clone();
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let served = served.clone();
            async move { b_json_answer(&served) }
        }),
    );
    let (model_base, model_task) = b_serve(model_router).await;
    let (base, broker_task) = b_serve(router(b_broker())).await;
    assert!(
        b_post(&base, "/jobs", B_ALICE, json!({"prompt": "boundary max"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, B_W1.into(), b_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    let started = Instant::now();
    worker.execute(&job).await.unwrap();
    let elapsed = started.elapsed();
    let result: Value =
        b_request(&base, reqwest::Method::GET, "/jobs/1", B_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    broker_task.abort();
    model_task.abort();
    assert_eq!(result["status"], "succeeded");
    let text = result["text"].as_str().expect("result text");
    assert_eq!(text.len(), RESULT_LIMIT);
    assert_eq!(text, payload.as_str());
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

#[tokio::test]
async fn boundary_worker_over_256k_result_reports_failed() {
    let payload = "y".repeat(RESULT_LIMIT + 1);
    let served = payload.clone();
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let served = served.clone();
            async move { b_json_answer(&served) }
        }),
    );
    let (model_base, model_task) = b_serve(model_router).await;
    let (base, broker_task) = b_serve(router(b_broker())).await;
    assert!(
        b_post(&base, "/jobs", B_ALICE, json!({"prompt": "boundary over"}))
            .await
            .status()
            .is_success()
    );
    let worker = Worker::new(&base, B_W1.into(), b_model(&model_base)).unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    worker.execute(&job).await.unwrap();
    let result: Value =
        b_request(&base, reqwest::Method::GET, "/jobs/1", B_ALICE, json!({}))
            .await
            .json()
            .await
            .unwrap();
    broker_task.abort();
    model_task.abort();
    assert_eq!(result["status"], "failed");
    assert!(result["text"].is_null());
}

#[tokio::test]
async fn boundary_worker_max_256k_late_result_response_rejected_at_deadline() {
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
                    if !b_authorized(&headers) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    result_calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(2000)).await;
                    Ok(Json(json!({"accepted": true})))
                }
            }),
        );
    let (broker_base, broker_task) = b_serve(broker_router).await;
    let payload = "z".repeat(RESULT_LIMIT);
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let payload = payload.clone();
            async move { b_json_answer(&payload) }
        }),
    );
    let (model_base, model_task) = b_serve(model_router).await;
    let worker = Worker::new(&broker_base, B_W1.into(), b_model(&model_base)).unwrap();
    let job = json!({
        "id": "1",
        "prompt": "boundary max deadline",
        "heartbeat_seconds": 100,
        "timeout_seconds": 1
    });
    let started = Instant::now();
    let outcome = worker.execute(&job).await;
    let elapsed = started.elapsed();
    broker_task.abort();
    model_task.abort();
    let error = outcome.unwrap_err().to_string();
    assert_eq!(error, "broker result failed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(1700), "{elapsed:?}");
}

#[tokio::test]
async fn boundary_deliver_256k_absolute_deadline_rejects_late_200() {
    let calls = Arc::new(AtomicUsize::new(0));
    let result_calls = calls.clone();
    let broker_router = Router::new().route(
        "/worker/jobs/1/result",
        post(move |headers: HeaderMap| {
            let result_calls = result_calls.clone();
            async move {
                if !b_authorized(&headers) {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                result_calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(400)).await;
                Ok(Json(json!({"accepted": true})))
            }
        }),
    );
    let (broker_base, broker_task) = b_serve(broker_router).await;
    let worker =
        Worker::new(&broker_base, B_W1.into(), b_model("http://127.0.0.1:9")).unwrap();
    let (_refuse, cancelled) = tokio::sync::watch::channel(false);
    let mut beats = Heartbeat {
        cancelled,
        task: tokio::spawn(std::future::pending::<()>()),
    };
    let value = json!({"status":"succeeded","text":"w".repeat(RESULT_LIMIT)});
    let deadline = Instant::now() + Duration::from_millis(300);
    let started = Instant::now();
    let outcome = worker.deliver("1", &value, deadline, &mut beats, true).await;
    let elapsed = started.elapsed();
    let calls = calls.load(Ordering::SeqCst);
    broker_task.abort();
    beats.task.abort();
    assert!(outcome.is_err(), "late 200 accepted at production 256KiB size");
    assert_eq!(calls, 1);
    assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(390), "{elapsed:?}");
}
