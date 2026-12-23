//! In-memory loopback broker. All requests require `Authorization: Bearer TOKEN`.
//! User API: POST /jobs {"prompt":"..."}, GET /jobs/ID,
//! POST /jobs/ID/cancel {}, DELETE /jobs/ID. IDs are JSON strings.
//! Worker API: POST /worker/pull {} returns null or {id,prompt,heartbeat_seconds,
//! timeout_seconds}; POST /worker/jobs/ID/heartbeat {}; POST /worker/jobs/ID/result
//! {"status":"succeeded","text":"..."} or {"status":"failed"}.
//! Each configured worker identity leases at most one job. Jobs are never retried.
//! Results expire after timeout_seconds from completion; all state is lost on restart.
//! A worker is trusted with assigned prompts but cannot fetch user results or select jobs.
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use reqwest::{Client, Url, redirect::Policy};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, mpsc};

use crate::{Result, model::Model};

const BODY_LIMIT: usize = 1024 * 1024;
const PROMPT_LIMIT: usize = 64 * 1024;
const RESULT_LIMIT: usize = 256 * 1024;

#[derive(clap::Subcommand)]
pub enum Cluster {
    /// Loopback-only, in-memory broker. Tunnel remote access over SSH.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
        /// Includes retained completed jobs. DELETE jobs to release capacity.
        #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u16).range(1..=4096))]
        max_jobs: u16,
        #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u16).range(1..=4096))]
        max_pending: u16,
        #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(1..=4096))]
        per_user: u16,
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(3..=300))]
        lease_seconds: u64,
        /// Absolute deadline, including time waiting for a worker.
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(3..=3600))]
        timeout_seconds: u64,
    },
    /// Pull one model-only job at a time. Never execute tools or code.
    Worker {
        #[arg(long, default_value = "http://127.0.0.1:8787")]
        broker: String,
    },
    /// Copy this executable into a bin directory (default: ~/.local/bin) and report the result
    Install {
        /// Target directory (LYON_INSTALL_DIR overrides the default)
        #[arg(long, value_name = "DIR")]
        dir: Option<std::path::PathBuf>,
    },
}

pub async fn run(cmd: Cluster, model: Option<Model>) -> Result<()> {
    match cmd {
        Cluster::Serve {
            bind,
            max_jobs,
            max_pending,
            per_user,
            lease_seconds,
            timeout_seconds,
        } => {
            if !bind.ip().is_loopback() {
                return Err("cluster broker must bind a loopback IP; use an SSH tunnel".into());
            }
            let broker = Broker::new(
                &std::env::var("LYON_CLUSTER_USERS").map_err(|_| "missing LYON_CLUSTER_USERS")?,
                &std::env::var("LYON_CLUSTER_WORKERS")
                    .map_err(|_| "missing LYON_CLUSTER_WORKERS")?,
                Limits {
                    jobs: usize::from(max_jobs),
                    pending: usize::from(max_pending),
                    per_user: usize::from(per_user),
                    lease: Duration::from_secs(lease_seconds),
                    timeout: Duration::from_secs(timeout_seconds),
                },
            )?;
            broker.queue.lock().await.next = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_micros() as u64;
            let listener = tokio::net::TcpListener::bind(bind).await?;
            let terminate = crate::platform::terminate()?;
            axum::serve(listener, router(broker))
                .with_graceful_shutdown(async move {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {},
                        _ = terminate => {},
                    }
                })
                .await?;
            Ok(())
        }
        Cluster::Worker { broker } => {
            let token = std::env::var("LYON_CLUSTER_WORKER_TOKEN")
                .map_err(|_| "missing LYON_CLUSTER_WORKER_TOKEN")?;
            let worker = Worker::new(&broker, token, model.ok_or("worker requires a model")?)?;
            tokio::select! {
                result = worker.run() => result,
                _ = tokio::signal::ctrl_c() => Ok(()),
            }
        }
        Cluster::Install { .. } => Err("lyon install runs before the broker starts".into()),
    }
}

#[derive(Clone, Copy)]
struct Limits {
    jobs: usize,
    pending: usize,
    per_user: usize,
    lease: Duration,
    timeout: Duration,
}

struct Broker {
    users: BTreeMap<String, String>,
    workers: BTreeMap<String, String>,
    limits: Limits,
    queue: Mutex<Queue>,
}

#[derive(Default)]
struct Queue {
    next: u64,
    jobs: BTreeMap<u64, Job>,
}

struct Job {
    owner: String,
    prompt: String,
    created: Instant,
    state: JobState,
}

enum JobState {
    Pending,
    Running {
        worker: String,
        heartbeat: Instant,
    },
    Finished {
        status: &'static str,
        text: Option<String>,
        at: Instant,
    },
}

impl Job {
    fn finish(&mut self, status: &'static str, text: Option<String>, now: Instant) {
        self.prompt.clear();
        self.state = JobState::Finished {
            status,
            text,
            at: now,
        };
    }

    fn view(&self, id: u64) -> Value {
        match &self.state {
            JobState::Pending => json!({"id":id.to_string(),"status":"pending"}),
            JobState::Running { .. } => json!({"id":id.to_string(),"status":"running"}),
            JobState::Finished { status, text, .. } => {
                json!({"id":id.to_string(),"status":status,"text":text})
            }
        }
    }
}

fn tokens(input: &str) -> Result<BTreeMap<String, String>> {
    let map: BTreeMap<String, String> = serde_json::from_str(input)
        .map_err(|_| "cluster tokens must be a JSON object of names and tokens")?;
    if map.is_empty()
        || map.len() > 4096
        || map.iter().any(|(name, token)| {
            name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                || !valid_token(token)
        })
    {
        return Err(
            "invalid cluster identity or token (use 32-256 printable non-space ASCII bytes)".into(),
        );
    }
    Ok(map)
}

fn valid_token(token: &str) -> bool {
    (32..=256).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic())
}

impl Broker {
    fn new(users: &str, workers: &str, limits: Limits) -> Result<Arc<Self>> {
        let users = tokens(users)?;
        let workers = tokens(workers)?;
        let mut seen = HashSet::new();
        if users
            .values()
            .chain(workers.values())
            .any(|token| !seen.insert(token))
        {
            return Err("cluster tokens must be unique across users and workers".into());
        }
        if limits.jobs == 0
            || limits.jobs > 4096
            || limits.pending == 0
            || limits.pending > limits.jobs
            || limits.per_user == 0
            || limits.per_user > limits.jobs
            || limits.lease < Duration::from_secs(3)
            || limits.lease > Duration::from_secs(300)
            || limits.timeout < limits.lease
            || limits.timeout > Duration::from_secs(3600)
        {
            return Err("invalid cluster quotas or deadlines".into());
        }
        Ok(Arc::new(Self {
            users,
            workers,
            limits,
            queue: Mutex::new(Queue::default()),
        }))
    }

    // Return false only when the finished job's retention period has elapsed.
    fn sweep_job(&self, job: &mut Job, now: Instant) -> bool {
        let lease_expired = match job.state {
            JobState::Finished { at, .. } => return now.duration_since(at) < self.limits.timeout,
            JobState::Running { heartbeat, .. } => now.duration_since(heartbeat) >= self.limits.lease,
            JobState::Pending => false,
        };
        if now.duration_since(job.created) >= self.limits.timeout || lease_expired {
            job.finish("timed_out", None, now);
        }
        true
    }

    fn sweep(&self, queue: &mut Queue, now: Instant) {
        queue.jobs.retain(|_, job| self.sweep_job(job, now));
    }
}

type ApiResult = std::result::Result<Json<Value>, StatusCode>;

fn authenticate<'a>(
    headers: &HeaderMap,
    identities: &'a BTreeMap<String, String>,
) -> std::result::Result<&'a str, StatusCode> {
    let token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    identities
        .iter()
        .find_map(|(name, secret)| {
            bool::from(secret.as_bytes().ct_eq(token.as_bytes())).then_some(name.as_str())
        })
        .ok_or(StatusCode::UNAUTHORIZED)
}

fn parse(body: &[u8]) -> std::result::Result<Value, StatusCode> {
    let value: Value = serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !value.is_object() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(value)
}

fn router(broker: Arc<Broker>) -> Router {
    Router::new()
        .route("/jobs", post(submit))
        .route("/jobs/{id}", get(inspect).delete(remove))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/worker/pull", post(pull))
        .route("/worker/jobs/{id}/heartbeat", post(heartbeat))
        .route("/worker/jobs/{id}/result", post(complete))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(broker)
}

async fn submit(State(b): State<Arc<Broker>>, h: HeaderMap, body: Bytes) -> ApiResult {
    let owner = authenticate(&h, &b.users)?;
    let value = parse(&body)?;
    let prompt = value["prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= PROMPT_LIMIT)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let mut q = b.queue.lock().await;
    let now = Instant::now();
    b.sweep(&mut q, now);
    if q.jobs.len() >= b.limits.jobs
        || q.jobs.values().filter(|j| j.owner == owner).count() >= b.limits.per_user
        || q.jobs
            .values()
            .filter(|j| matches!(j.state, JobState::Pending))
            .count()
            >= b.limits.pending
    {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    q.next = q
        .next
        .checked_add(1)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let id = q.next;
    let job = Job {
        owner: owner.to_owned(),
        prompt: prompt.to_owned(),
        created: now,
        state: JobState::Pending,
    };
    let view = job.view(id);
    q.jobs.insert(id, job);
    Ok(Json(view))
}

async fn inspect(State(b): State<Arc<Broker>>, h: HeaderMap, Path(id): Path<u64>) -> ApiResult {
    let owner = authenticate(&h, &b.users)?;
    let mut q = b.queue.lock().await;
    b.sweep(&mut q, Instant::now());
    let job = q
        .jobs
        .get(&id)
        .filter(|j| j.owner == owner)
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(job.view(id)))
}

async fn cancel(State(b): State<Arc<Broker>>, h: HeaderMap, Path(id): Path<u64>) -> ApiResult {
    let owner = authenticate(&h, &b.users)?;
    let mut q = b.queue.lock().await;
    let now = Instant::now();
    b.sweep(&mut q, now);
    let job = q
        .jobs
        .get_mut(&id)
        .filter(|j| j.owner == owner)
        .ok_or(StatusCode::NOT_FOUND)?;
    if !matches!(job.state, JobState::Finished { .. }) {
        job.finish("cancelled", None, now);
    }
    Ok(Json(job.view(id)))
}

async fn remove(State(b): State<Arc<Broker>>, h: HeaderMap, Path(id): Path<u64>) -> ApiResult {
    let owner = authenticate(&h, &b.users)?;
    let mut q = b.queue.lock().await;
    if q.jobs.get(&id).is_none_or(|j| j.owner != owner) {
        return Err(StatusCode::NOT_FOUND);
    }
    q.jobs.remove(&id);
    Ok(Json(json!({"deleted":true})))
}

async fn pull(State(b): State<Arc<Broker>>, h: HeaderMap) -> ApiResult {
    let worker = authenticate(&h, &b.workers)?;
    let mut q = b.queue.lock().await;
    let now = Instant::now();
    b.sweep(&mut q, now);
    if q.jobs
        .values()
        .any(|j| matches!(&j.state, JobState::Running { worker: w, .. } if w == worker))
    {
        return Err(StatusCode::CONFLICT);
    }
    let Some((id, job)) = q
        .jobs
        .iter_mut()
        .find(|(_, j)| matches!(j.state, JobState::Pending))
    else {
        return Ok(Json(Value::Null));
    };
    job.state = JobState::Running {
        worker: worker.to_owned(),
        heartbeat: now,
    };
    Ok(Json(json!({"id":id.to_string(), "prompt":job.prompt,
        "heartbeat_seconds": (b.limits.lease.as_secs() / 3).max(1),
        "timeout_seconds": (b.limits.timeout - now.duration_since(job.created)).as_secs().max(1)})))
}

async fn heartbeat(State(b): State<Arc<Broker>>, h: HeaderMap, Path(id): Path<u64>) -> ApiResult {
    let worker = authenticate(&h, &b.workers)?;
    let mut q = b.queue.lock().await;
    let now = Instant::now();
    let job = q.jobs.get_mut(&id).ok_or(StatusCode::NOT_FOUND)?;
    if !b.sweep_job(job, now) {
        q.jobs.remove(&id);
        return Err(StatusCode::NOT_FOUND);
    }
    match &mut job.state {
        JobState::Running {
            worker: w,
            heartbeat,
        } if w == worker => {
            *heartbeat = now;
            Ok(Json(json!({"active":true})))
        }
        _ => Err(StatusCode::NOT_FOUND),
    }
}

async fn complete(
    State(b): State<Arc<Broker>>,
    h: HeaderMap,
    Path(id): Path<u64>,
    body: Bytes,
) -> ApiResult {
    let worker = authenticate(&h, &b.workers)?;
    let value = parse(&body)?;
    let (status, text) = match value["status"].as_str() {
        Some("succeeded") => {
            let text = value["text"]
                .as_str()
                .filter(|s| s.len() <= RESULT_LIMIT)
                .ok_or(StatusCode::BAD_REQUEST)?;
            (
                "succeeded",
                Some(
                    text.chars()
                        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                        .collect(),
                ),
            )
        }
        Some("failed") => ("failed", None),
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let mut q = b.queue.lock().await;
    let now = Instant::now();
    b.sweep(&mut q, now);
    let job = q.jobs.get_mut(&id).ok_or(StatusCode::NOT_FOUND)?;
    if !matches!(&job.state, JobState::Running { worker: w, .. } if w == worker) {
        return Err(StatusCode::NOT_FOUND);
    }
    job.finish(status, text, now);
    Ok(Json(json!({"accepted":true})))
}

struct Worker {
    client: Client,
    base: Url,
    token: String,
    model: Model,
}

impl Worker {
    fn new(base: &str, token: String, model: Model) -> Result<Self> {
        let base = Url::parse(base).map_err(|_| "invalid broker URL")?;
        if base.scheme() != "http"
            || base.host_str().is_none_or(|h| {
                !h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            })
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || base.path() != "/"
            || !valid_token(&token)
        {
            return Err(
                "broker requires a loopback HTTP URL and a valid worker token; use an SSH tunnel"
                    .into(),
            );
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            client,
            base,
            token,
            model,
        })
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let response = self
            .client
            .post(self.base.join(path)?)
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .map_err(|_| "broker request failed")?;
        let response = response
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err("unexpected broker response".into());
        }
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "broker response interrupted")?
        {
            if bytes.len() + chunk.len() > BODY_LIMIT {
                return Err("broker response too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| "invalid broker response".into())
    }

    async fn run(&self) -> Result<()> {
        let mut delay = 1;
        loop {
            let job = match self.post("worker/pull", &json!({})).await {
                Ok(job) => {
                    delay = 1;
                    job
                }
                Err(error) => {
                    if error
                        .downcast_ref::<reqwest::Error>()
                        .and_then(reqwest::Error::status)
                        .is_some_and(|s| {
                            s.is_client_error()
                                && !matches!(
                                    s,
                                    StatusCode::CONFLICT
                                        | StatusCode::TOO_MANY_REQUESTS
                                        | StatusCode::REQUEST_TIMEOUT
                                )
                        })
                    {
                        return Err(error);
                    }
                    eprintln!("Worker 暂时无法领取任务，{delay} 秒后重试");
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                    delay = (delay * 2).min(15);
                    continue;
                }
            };
            if job.is_null() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            if let Err(e) = self.execute(&job).await {
                eprintln!("Worker: {e}，继续领取新任务");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }

    async fn execute(&self, job: &Value) -> Result<()> {
        let id = job["id"]
            .as_str()
            .filter(|id| id.parse::<u64>().is_ok())
            .ok_or("invalid broker job ID")?;
        let prompt = job["prompt"]
            .as_str()
            .filter(|s| s.len() <= PROMPT_LIMIT)
            .ok_or("invalid broker prompt")?;
        let heartbeat = job["heartbeat_seconds"]
            .as_u64()
            .filter(|s| (1..=100).contains(s))
            .ok_or("invalid heartbeat")?;
        let timeout = job["timeout_seconds"]
            .as_u64()
            .filter(|s| (1..=3600).contains(s))
            .ok_or("invalid deadline")?;
        let mut beats = tokio::time::interval(Duration::from_secs(heartbeat));
        beats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let result = async {
            let completion = model_text(&self.model, prompt);
            tokio::pin!(completion);
            loop {
                tokio::select! {
                    result = &mut completion => break result,
                    _ = beats.tick() => {
                        self.post(&format!("worker/jobs/{id}/heartbeat"), &json!({})).await?;
                    }
                }
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(timeout), result).await;
        let value = match result {
            Ok(Ok(text)) => json!({"status":"succeeded","text":text}),
            _ => json!({"status":"failed"}),
        };
        self.deliver(id, value).await
    }

    async fn deliver(&self, id: &str, value: Value) -> Result<()> {
        let response = self
            .client
            .post(self.base.join(&format!("worker/jobs/{id}/result"))?)
            .bearer_auth(&self.token)
            .json(&value)
            .send()
            .await
            .map_err(|_| "broker result failed")?;
        let job_gone = response.status() == StatusCode::NOT_FOUND;
        if !response.status().is_success() && !job_gone {
            return Err("broker rejected result".into());
        }
        Ok(())
    }
}

async fn model_text(model: &Model, prompt: &str) -> Result<String> {
    let messages = [json!({"role":"user","content":prompt})];
    let (tx, mut rx) = mpsc::channel(8);
    let completion = model.complete(&messages, &[], &tx);
    tokio::pin!(completion);
    let mut text = String::new();
    let mut append = |event| -> Result<()> {
        let crate::progress::Event::Delta(chunk) = event else {
            return Ok(());
        };
        if text.len() + chunk.len() > RESULT_LIMIT {
            return Err("cluster result too large".into());
        }
        text.push_str(&chunk);
        Ok(())
    };
    loop {
        tokio::select! {
            result = &mut completion => {
                let message = result?;
                if message.get("tool_calls").is_some_and(|calls| calls.as_array().is_none_or(|v| !v.is_empty())) {
                    return Err("cluster workers do not execute tools".into());
                }
                while let Ok(event) = rx.try_recv() {
                    append(event)?;
                }
                return Ok(text);
            }
            Some(event) = rx.recv() => append(event)?,
        }
    }
}

#[cfg(test)]
mod tests {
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
}
