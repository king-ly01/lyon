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
#[cfg(test)]
mod cluster235_qa {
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
}
#[cfg(test)]
mod cluster237_qa {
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
}
#[cfg(test)]
mod cluster247_qa {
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
}

#[cfg(test)]
mod cluster248_boundary {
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
}
#[cfg(test)]
mod cluster253_qa {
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
}
