use super::*;

const ALICE: &str = "alice-test-token-00000000000000000";
const BOB: &str = "bob-test-token-0000000000000000000";
const W1: &str = "worker-one-token-0000000000000000";
const W2: &str = "worker-two-token-0000000000000000";

fn broker() -> Arc<Broker> {
    Broker::new(
        &json!({"alice":ALICE,"bob":BOB}).to_string(),
        &json!({"w1":W1,"w2":W2}).to_string(),
        Limits {
            jobs: 4,
            pending: 2,
            per_user: 2,
            lease: Duration::from_secs(3),
            timeout: Duration::from_secs(60),
        },
    )
    .unwrap()
}

async fn serve(b: Arc<Broker>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router(b)).await.unwrap();
    });
    (base, task)
}

async fn request(
    base: &str,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Value,
) -> reqwest::Response {
    Client::new()
        .request(method, format!("{base}{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn post(base: &str, path: &str, token: &str, body: Value) -> reqwest::Response {
    request(base, reqwest::Method::POST, path, token, body).await
}

#[tokio::test]
async fn http_role_owner_and_worker_isolation() {
    let (base, task) = serve(broker()).await;
    for token in ["wrong", W1] {
        assert_eq!(
            post(&base, "/jobs", token, json!({"prompt":"secret"}))
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        post(&base, "/worker/pull", ALICE, json!({})).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let job: Value = post(&base, "/jobs", ALICE, json!({"prompt":"alice secret"}))
        .await
        .json()
        .await
        .unwrap();
    let path = format!("/jobs/{}", job["id"].as_str().unwrap());
    for (method, suffix) in [
        (reqwest::Method::GET, ""),
        (reqwest::Method::DELETE, ""),
        (reqwest::Method::POST, "/cancel"),
    ] {
        assert_eq!(
            request(&base, method, &format!("{path}{suffix}"), BOB, json!({}))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let pulled: Value = post(&base, "/worker/pull", W1, json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(pulled["prompt"], "alice secret");
    assert!(pulled.get("owner").is_none());
    assert_eq!(
        post(&base, "/worker/pull", W1, json!({})).await.status(),
        StatusCode::CONFLICT
    );
    let result_path = format!("/worker{path}/result");
    let heartbeat_path = format!("/worker{path}/heartbeat");
    for p in [&result_path, &heartbeat_path] {
        assert_eq!(
            post(&base, p, W2, json!({"status":"succeeded","text":"stolen"}))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    assert!(
        post(&base, &heartbeat_path, W1, json!({}))
            .await
            .status()
            .is_success()
    );
    assert!(
        post(
            &base,
            &result_path,
            W1,
            json!({"status":"succeeded","text":"answer\u{1b}\n"})
        )
        .await
        .status()
        .is_success()
    );
    let result: Value = request(&base, reqwest::Method::GET, &path, ALICE, json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(result["text"], "answer\n");
    assert_eq!(result["status"], "succeeded");
    assert_eq!(
        request(&base, reqwest::Method::GET, &path, BOB, json!({}))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(
            &base,
            &result_path,
            W1,
            json!({"status":"succeeded","text":"overwrite"})
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    task.abort();
}

#[tokio::test]
async fn quotas_bodies_cancellation_and_capacity_release() {
    let (base, task) = serve(broker()).await;
    assert_eq!(
        post(&base, "/jobs", ALICE, json!({"prompt":" "}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(
            &base,
            "/jobs",
            ALICE,
            json!({"prompt":"x".repeat(PROMPT_LIMIT + 1)})
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(
            &base,
            "/jobs",
            ALICE,
            json!({"prompt":"x".repeat(BODY_LIMIT)})
        )
        .await
        .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    for _ in 0..2 {
        assert!(
            post(&base, "/jobs", ALICE, json!({"prompt":"a"}))
                .await
                .status()
                .is_success()
        );
    }
    assert_eq!(
        post(&base, "/jobs", BOB, json!({"prompt":"b"}))
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    post(&base, "/worker/pull", W1, json!({})).await;
    assert_eq!(
        post(&base, "/jobs", ALICE, json!({"prompt":"a"}))
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert!(
        post(&base, "/jobs", BOB, json!({"prompt":"b"}))
            .await
            .status()
            .is_success()
    );
    let cancelled: Value = post(&base, "/jobs/1/cancel", ALICE, json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(
        post(&base, "/worker/jobs/1/heartbeat", W1, json!({}))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(
            &base,
            "/worker/jobs/1/result",
            W1,
            json!({"status":"succeeded","text":"late"})
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert!(
        request(&base, reqwest::Method::DELETE, "/jobs/1", ALICE, json!({}))
            .await
            .status()
            .is_success()
    );
    post(&base, "/worker/pull", W1, json!({})).await;
    assert!(
        post(&base, "/jobs", ALICE, json!({"prompt":"new"}))
            .await
            .status()
            .is_success()
    );
    task.abort();
}

#[tokio::test]
async fn expired_leases_and_absolute_deadlines_are_terminal() {
    let b = broker();
    let now = Instant::now();
    let mut q = b.queue.lock().await;
    for id in 1..=3 {
        q.jobs.insert(
            id,
            Job {
                owner: "alice".into(),
                prompt: "secret".into(),
                created: now - if id == 1 { b.limits.timeout } else { b.limits.lease },
                state: if id == 3 {
                    JobState::Pending
                } else {
                    JobState::Running {
                        worker: "w1".into(),
                        heartbeat: if id == 2 { now - b.limits.lease } else { now },
                    }
                },
            },
        );
    }
    let tick = Duration::from_millis(1);
    b.sweep(&mut q, now - tick);
    for id in [1, 2] {
        assert_eq!(q.jobs[&id].view(id)["status"], "running");
    }
    b.sweep(&mut q, now);
    for id in [1, 2] {
        assert_eq!(q.jobs[&id].view(id)["status"], "timed_out");
        assert!(q.jobs[&id].prompt.is_empty());
    }
    assert_eq!(q.jobs[&3].view(3)["status"], "pending");
    b.sweep(&mut q, now + b.limits.timeout - tick);
    assert_eq!(q.jobs.len(), 3);
    b.sweep(&mut q, now + b.limits.timeout);
    assert_eq!(q.jobs.len(), 1);
    assert_eq!(q.jobs[&3].view(3)["status"], "timed_out");
}

#[tokio::test]
async fn heartbeat_expires_only_its_target_and_cannot_revive_it() {
    let b = broker();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", format!("Bearer {W1}").parse().unwrap());
    let beat = |id| heartbeat(State(b.clone()), headers.clone(), Path(id));
    let mut q = b.queue.lock().await;
    let now = Instant::now();
    q.jobs.insert(
        1,
        Job {
            owner: "alice".into(),
            prompt: "secret".into(),
            created: now,
            state: JobState::Running {
                worker: "w1".into(),
                heartbeat: now,
            },
        },
    );
    q.jobs.insert(
        2,
        Job {
            owner: "bob".into(),
            prompt: "waiting".into(),
            created: now - b.limits.timeout,
            state: JobState::Pending,
        },
    );
    drop(q);

    assert_eq!(beat(1).await.unwrap().0["active"], true);
    let mut q = b.queue.lock().await;
    assert!(matches!(q.jobs[&2].state, JobState::Pending));
    q.jobs.get_mut(&1).unwrap().created = now - b.limits.timeout;
    drop(q);

    assert_eq!(beat(1).await.unwrap_err(), StatusCode::NOT_FOUND);
    let mut q = b.queue.lock().await;
    let job = q.jobs.get_mut(&1).unwrap();
    assert!(job.prompt.is_empty());
    let JobState::Finished { status, at, .. } = &mut job.state else {
        panic!("heartbeat renewed an expired job");
    };
    assert_eq!(*status, "timed_out");
    *at = now - b.limits.timeout;
    drop(q);

    assert_eq!(beat(1).await.unwrap_err(), StatusCode::NOT_FOUND);
    let q = b.queue.lock().await;
    assert!(!q.jobs.contains_key(&1));
    assert!(matches!(q.jobs[&2].state, JobState::Pending));
    drop(q);

    assert!(pull(State(b.clone()), headers).await.unwrap().0.is_null());
    assert_eq!(b.queue.lock().await.jobs[&2].view(2)["status"], "timed_out");
}

#[tokio::test]
async fn concurrent_submissions_cannot_overrun_global_bound() {
    let b = broker();
    let (base, task) = serve(b).await;
    let submissions = (0..20).map(|n| {
        let base = base.clone();
        async move {
            post(
                &base,
                "/jobs",
                if n % 2 == 0 { ALICE } else { BOB },
                json!({"prompt":"bounded"}),
            )
            .await
            .status()
        }
    });
    let statuses = futures_util::future::join_all(submissions).await;
    assert_eq!(statuses.iter().filter(|s| s.is_success()).count(), 2);
    assert!(
        statuses
            .iter()
            .all(|s| s.is_success() || *s == StatusCode::TOO_MANY_REQUESTS)
    );
    task.abort();
}

#[tokio::test]
async fn worker_uses_mock_model_without_tools_and_returns_isolated_result() {
    let model_router = Router::new().route("/v1/chat/completions", axum::routing::post(|body: Bytes| async move {
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert!(body.get("tools").is_none());
        assert_eq!(body["messages"], json!([{"role":"user","content":"mock prompt"}]));
        Json(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"mock answer"}}]}))
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let model_task = tokio::spawn(async move {
        axum::serve(listener, model_router).await.unwrap();
    });
    let (base, task) = serve(broker()).await;
    post(&base, "/jobs", ALICE, json!({"prompt":"mock prompt"})).await;
    let worker = Worker::new(
        &base,
        W1.into(),
        Model::new(&model_url, None, "mock").unwrap(),
    )
    .unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    worker.execute(&job).await.unwrap();
    let result: Value = request(&base, reqwest::Method::GET, "/jobs/1", ALICE, json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["text"], "mock answer");
    assert_eq!(
        request(&base, reqwest::Method::GET, "/jobs/1", BOB, json!({}))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    task.abort();
    model_task.abort();
}

#[test]
fn rejects_shared_tokens_and_non_loopback_worker_endpoints() {
    let b = broker();
    assert!(
        Broker::new(
            &json!({"alice":ALICE}).to_string(),
            &json!({"w":ALICE}).to_string(),
            b.limits
        )
        .is_err()
    );
    assert!(tokens("{\"a\":\"short\"}").is_err());
    let model = Model::new("http://127.0.0.1:1/v1", None, "mock").unwrap();
    for url in [
        "http://example.org",
        "http://localhost",
        "http://127.0.0.1/path",
        "http://127.0.0.1?token=secret",
    ] {
        assert!(Worker::new(url, W1.into(), model.clone()).is_err());
    }
}

#[tokio::test]
async fn cancelling_running_worker_stops_pending_completion() {
    let started = Arc::new(tokio::sync::Notify::new());
    let notify = started.clone();
    let model_router = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            let notify = notify.clone();
            async move {
                notify.notify_one();
                std::future::pending::<Json<Value>>().await
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let model_task = tokio::spawn(async move {
        axum::serve(listener, model_router).await.unwrap();
    });
    let (base, task) = serve(broker()).await;
    post(&base, "/jobs", ALICE, json!({"prompt":"wait"})).await;
    let worker = Worker::new(
        &base,
        W1.into(),
        Model::new(&model_url, None, "mock").unwrap(),
    )
    .unwrap();
    let job = worker.post("worker/pull", &json!({})).await.unwrap();
    let execution = tokio::spawn(async move { worker.execute(&job).await });
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    post(&base, "/jobs/1/cancel", ALICE, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), execution)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let result: Value = request(&base, reqwest::Method::GET, "/jobs/1", ALICE, json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(result["status"], "cancelled");
    assert!(result["text"].is_null());
    task.abort();
    model_task.abort();
}
