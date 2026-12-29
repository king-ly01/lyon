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
/// Time allowed for the single `failed` report sent once the job deadline has
/// already passed. It gets one attempt: no retry and no renewed lease.
const FAILURE_REPORT_ALLOWANCE: Duration = Duration::from_secs(3);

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
        /// Do not install the built-in offline voice model (sensevoice-small + sherpa-onnx v2.0.4)
        #[arg(long)]
        skip_voice: bool,
    },
    /// Apex v2 环境检查：4-OS 沙箱、隐私门、契约、边车、迁移与特性
    Doctor {
        /// 只运行 Apex v2 检查项
        #[arg(long)]
        apex: bool,
        /// 输出机器可解析 JSON（core 检查全部通过时退出码 0）
        #[arg(long)]
        json: bool,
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
            let terminate = crate::platform::terminate()?;
            tokio::select! {
                result = worker.run() => result,
                _ = tokio::signal::ctrl_c() => Ok(()),
                _ = terminate => Ok(()),
            }
        }
        Cluster::Install { .. } => Err("lyon install runs before the broker starts".into()),
        Cluster::Doctor { .. } => Err("lyon doctor runs before the broker starts".into()),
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

pub(crate) struct Job {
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

// Client errors that retrying cannot fix. Timeouts, rate limits, conflicts,
// server errors and network failures are transient and worth another attempt.
fn rejected(status: StatusCode) -> bool {
    status.is_client_error()
        && !matches!(
            status,
            StatusCode::CONFLICT | StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
        )
}

#[derive(Clone)]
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
                        .is_some_and(rejected)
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
        // Every request and every sleep below ends at this one deadline.
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let mut beats = Heartbeat::start(self, id, Duration::from_secs(heartbeat), deadline);
        // `None` means the broker refused the lease during model work.
        let result = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
            let completion = model_text(&self.model, prompt);
            tokio::pin!(completion);
            tokio::select! {
                biased;
                // The broker refused the lease (cancelled, expired or deleted):
                // stop polling the model. Nothing is reported for the job.
                _ = beats.cancelled() => None,
                result = &mut completion => Some(result),
            }
        })
        .await;
        // A refusal is final in every phase: the broker already closed the job,
        // so no result is posted for it, not even one the model just finished.
        if beats.refused() {
            return Ok(());
        }
        let (value, until, retry) = match result {
            Ok(Some(Ok(text))) => (json!({"status":"succeeded","text":text}), deadline, true),
            Ok(Some(Err(_))) => (json!({"status":"failed"}), deadline, true),
            Ok(None) => return Ok(()),
            // The deadline passed during model execution. Nothing renews the
            // lease any more, so report `failed` once within a short allowance
            // instead of retrying; the broker may already answer NOT_FOUND.
            Err(_) => (
                json!({"status":"failed"}),
                Instant::now() + FAILURE_REPORT_ALLOWANCE,
                false,
            ),
        };
        self.deliver(id, &value, until, &mut beats, retry).await
    }

    // A transient failure must not drop a finished result: retry, with the lease
    // kept renewed, until the job deadline. NOT_FOUND means the broker already
    // closed the job (cancelled, expired or deleted), which ends delivery like
    // acceptance does; so does a refusal observed in any phase, before the next
    // request goes out. `retry` is false for the single `failed` report sent
    // after the deadline; it gets exactly one attempt.
    async fn deliver(
        &self,
        id: &str,
        value: &Value,
        deadline: Instant,
        beats: &mut Heartbeat,
        retry: bool,
    ) -> Result<()> {
        let url = self.base.join(&format!("worker/jobs/{id}/result"))?;
        let mut delay = Duration::from_secs(1);
        loop {
            if beats.refused() {
                return Ok(());
            }
            // The body is serialized while the request is built, before the
            // clock is consulted, so that cost cannot land between the
            // deadline check below and the first poll of the send.
            let request = self
                .client
                .post(url.clone())
                .bearer_auth(&self.token)
                .json(value)
                .build()?;
            // No request starts at or after the deadline. Refusal and the clock
            // are checked again after serialization, immediately before the
            // send is first polled. The send is bounded by that absolute
            // timestamp, so one still in flight is dropped there rather than
            // answered late.
            if beats.refused() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("broker result failed".into());
            }
            let sent = tokio::select! {
                biased;
                _ = beats.cancelled() => return Ok(()),
                sent = tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    self.client.execute(request),
                ) => sent,
            };
            // The request is polled before the timer, so a response that is
            // ready at the deadline can outlast it. The clock decides again
            // before any answer is accepted; a late one counts as none.
            let status = match sent {
                Ok(Ok(response)) if Instant::now() < deadline => Some(response.status()),
                _ => None,
            };
            match status {
                Some(status) if status.is_success() || status == StatusCode::NOT_FOUND => {
                    return Ok(())
                }
                Some(status) if rejected(status) => return Err("broker rejected result".into()),
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err("broker result failed".into());
            }
            if !retry {
                return Err("broker result failed".into());
            }
            tokio::select! {
                _ = tokio::time::sleep_until(
                    tokio::time::Instant::from_std(deadline)
                        .min(tokio::time::Instant::now() + delay),
                ) => {}
                _ = beats.cancelled() => return Ok(()),
            }
            delay = (delay * 2).min(Duration::from_secs(5));
        }
    }
}

/// Renews a job lease from its own task, so it continues during model execution,
/// result backoff and an in-flight result send without waiting on any of them.
/// One dropped heartbeat is not a lost lease: the broker keeps the job for
/// three intervals. Only a definitive refusal (cancelled, expired or deleted)
/// ends the job early, and once observed it stays in force for every later
/// phase: nothing more is sent for the job.
struct Heartbeat {
    cancelled: tokio::sync::watch::Receiver<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Heartbeat {
    fn start(worker: &Worker, id: &str, every: Duration, deadline: Instant) -> Self {
        let (refuse, cancelled) = tokio::sync::watch::channel(false);
        let worker = worker.clone();
        let id = id.to_owned();
        let task = tokio::spawn(async move {
            let mut beats = tokio::time::interval(every);
            beats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            while tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), beats.tick())
                .await
                .is_ok()
            {
                let path = format!("worker/jobs/{id}/heartbeat");
                let body = json!({});
                // A heartbeat still in flight at the deadline is dropped there.
                match tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    worker.post(&path, &body),
                )
                .await
                {
                    Ok(Err(error))
                        if error
                            .downcast_ref::<reqwest::Error>()
                            .and_then(reqwest::Error::status)
                            .is_some_and(rejected) =>
                    {
                        let _ = refuse.send(true);
                        break;
                    }
                    Ok(Err(_)) => eprintln!("Worker 心跳失败，任务继续执行"),
                    _ => {}
                }
            }
        });
        Self { cancelled, task }
    }

    /// Whether the broker definitively refused the lease in this or an earlier
    /// phase. The refusal stays visible to every later wait, so a job closed
    /// during model work is never delivered afterwards.
    fn refused(&self) -> bool {
        *self.cancelled.borrow()
    }

    /// Resolves once the broker definitively refused the lease, including a
    /// refusal an earlier phase already observed. Never resolves when the task
    /// ended without a refusal (the deadline passed).
    async fn cancelled(&mut self) {
        if self.refused() {
            return;
        }
        if self.cancelled.changed().await.is_err() && !self.refused() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn model_text(model: &Model, prompt: &str) -> Result<String> {
    let messages = [json!({"role":"user","content":prompt})];
    let (tx, mut rx) = mpsc::channel(8);
    let completion = model.complete(&messages, &[], &tx);
    tokio::pin!(completion);
    let mut text = String::new();
    let mut overflow = false;
    loop {
        tokio::select! {
            result = &mut completion => {
                let message = result?;
                if message.get("tool_calls").is_some_and(|calls| calls.as_array().is_none_or(|v| !v.is_empty())) {
                    return Err("cluster workers do not execute tools".into());
                }
                // Progress still queued belongs to this reply: keep it for the
                // fallback in `final_text`, bounded the same way.
                while let Ok(event) = rx.try_recv() {
                    overflow |= !append(&mut text, event);
                }
                return final_text(&message, &text, overflow);
            }
            Some(event) = rx.recv() => overflow |= !append(&mut text, event),
        }
    }
}

// The final message is the authoritative reply: the model layer assembles it
// in content order, while progress deltas arrive in stream order (Bedrock
// sends blocks by index, not in order). So the message wins whenever it
// carries text, whatever the deltas hold, and the deltas cannot fail it. It is
// sanitized before the size check, so control characters never count against
// the cap. Only a message without string content falls back to the deltas.
fn final_text(message: &Value, deltas: &str, overflow: bool) -> Result<String> {
    if let Some(content) = message["content"].as_str() {
        let safe: String = content
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        return if safe.len() > RESULT_LIMIT {
            Err("cluster result too large".into())
        } else {
            Ok(safe)
        };
    }
    if overflow {
        return Err("cluster result too large".into());
    }
    Ok(deltas.to_owned())
}

// Deltas arrive already sanitized; this only bounds the accumulated reply. A
// delta that would cross the bound is dropped and reported rather than being
// an error: the final message decides whether the reply is too large.
fn append(text: &mut String, event: crate::progress::Event) -> bool {
    let crate::progress::Event::Delta(chunk) = event else {
        return true;
    };
    if text.len() + chunk.len() > RESULT_LIMIT {
        return false;
    }
    text.push_str(&chunk);
    true
}
#[cfg(test)]
#[path = "cluster/tests/mod.rs"]
mod tests;
#[cfg(test)]
#[path = "cluster/tests/cluster235_qa.rs"]
mod cluster235_qa;
#[cfg(test)]
#[path = "cluster/tests/cluster237_qa.rs"]
mod cluster237_qa;
#[cfg(test)]
#[path = "cluster/tests/cluster247_qa.rs"]
mod cluster247_qa;
#[cfg(test)]
#[path = "cluster/tests/cluster248_boundary.rs"]
mod cluster248_boundary;
#[cfg(test)]
#[path = "cluster/tests/cluster253_qa.rs"]
mod cluster253_qa;
