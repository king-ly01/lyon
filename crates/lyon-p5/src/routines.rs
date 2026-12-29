//! Lightweight Local Personal Routines (Zero-Bloat Triggers).
//!
//! - Trigger types: `Interval` (cron/interval seconds), `FileWatch` (workspace-confined SHA-256
//!   change detection via `read_confined_file_bytes`), `DesktopEvent` (M2/M6 surface text match).
//!   `Webhook` (local token event, used by event-driven Hidden Bots).
//! - **Zero background CPU/RAM when no routines are active**: no scheduler task is spawned until
//!   at least one enabled routine is explicitly started.
//! - Pre-create workspace boundary validation (`ensure_path_outside_workspace_before_create`),
//!   per-workspace exclusive `File::lock()`, atomic temp-write + parent-dir `fsync`.
//! - Bounded concurrency (`Semaphore`), per-run timeout, `lyon-sandbox` risk policy gating,
//!   and 2-pass abort-all + shared `watch` shutdown-completion barrier.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lyon_codeintel::read_confined_file_bytes;
use lyon_memory::{ensure_path_outside_workspace_before_create, sha256_hex, workspace_id_for_root};
use lyon_sandbox::{Operation, RiskPolicy, RiskPolicyEngine, RiskTier};
use serde::{Deserialize, Serialize};
use std::sync::Mutex as StdMutex;
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;

pub const MAX_ROUTINES_PER_WORKSPACE: usize = 64;
pub const MAX_PROMPT_BYTES: usize = 8192;
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
static ROUTINE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoutineTrigger {
    Interval { interval_secs: u64 },
    FileWatch { rel_paths: Vec<String> },
    DesktopEvent { surface: String, contains_text: String },
    Webhook { token: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutineSpec {
    pub id: String,
    pub name: String,
    pub trigger: RoutineTrigger,
    pub prompt: String,
    pub enabled: bool,
    pub requires_write: bool,
    pub timeout_ms: u64,
    pub created_at_ms: u64,
    #[serde(default)]
    pub last_run_ms: Option<u64>,
    #[serde(default)]
    pub run_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutineRunReceipt {
    pub routine_id: String,
    pub ok: bool,
    pub output: String,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

pub fn validate_routine_id(id: &str) -> io::Result<()> {
    if !(id.starts_with("rt_") || id.starts_with("hb_"))
        || id.len() < 5
        || id.len() > 48
        || !id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid routine id `{id}` (must match (rt_|hb_)[a-z0-9_]{{2,45}})"),
        ));
    }
    Ok(())
}

/// Webhook tokens are local-only capability strings: 8..=64 chars, URL-safe alphabet.
pub fn validate_webhook_token(token: &str) -> io::Result<()> {
    if !(8..=64).contains(&token.len())
        || !token
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "webhook token must be 8..=64 chars of [A-Za-z0-9_-]",
        ));
    }
    Ok(())
}

fn validate_watch_rel_path(rel: &str) -> io::Result<()> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("invalid routine watch path: {rel:?}"),
        ));
    }
    let mut count = 0usize;
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(s) => {
                let st = s.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 watch path")
                })?;
                if st.is_empty() || st == "." || st == ".." || st == ".git" || st.contains(':') {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("forbidden watch path segment: {st:?}"),
                    ));
                }
                count += 1;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("traversal/root forbidden in routine watch path: {rel:?}"),
                ));
            }
        }
    }
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty watch path",
        ));
    }
    Ok(())
}

pub fn validate_routine_spec(spec: &RoutineSpec) -> io::Result<()> {
    validate_routine_id(&spec.id)?;
    if spec.name.trim().is_empty() || spec.name.len() > 120 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "routine name must be 1..=120 chars",
        ));
    }
    if spec.prompt.trim().is_empty() || spec.prompt.len() > MAX_PROMPT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("routine prompt must be 1..={MAX_PROMPT_BYTES} bytes"),
        ));
    }
    if spec.timeout_ms == 0 || spec.timeout_ms > 300_000 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "routine timeout_ms must be 1..=300000",
        ));
    }
    match &spec.trigger {
        RoutineTrigger::Interval { interval_secs } => {
            if *interval_secs == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "interval_secs must be >= 1",
                ));
            }
        }
        RoutineTrigger::FileWatch { rel_paths } => {
            if rel_paths.is_empty() || rel_paths.len() > 64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "file_watch requires 1..=64 workspace-relative paths",
                ));
            }
            for p in rel_paths {
                validate_watch_rel_path(p)?;
            }
        }
        RoutineTrigger::DesktopEvent {
            surface,
            contains_text,
        } => {
            if surface.trim().is_empty() || contains_text.trim().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "desktop_event trigger requires non-empty surface and contains_text",
                ));
            }
        }
        RoutineTrigger::Webhook { token } => validate_webhook_token(token)?,
    }
    Ok(())
}

/// Workspace-isolated personal routine store living strictly OUTSIDE `workspace_root`.
#[derive(Debug, Clone)]
pub struct LocalRoutineStore {
    root: PathBuf,
    workspace_id: String,
}

impl LocalRoutineStore {
    /// Opens a routine store AFTER validating `store_root` lies strictly OUTSIDE `workspace_root`
    /// (zero directories created inside workspace on rejection!).
    pub fn open_for_workspace(
        store_root: impl Into<PathBuf>,
        workspace_root: &Path,
    ) -> io::Result<Self> {
        let root = store_root.into();
        let canon_ws = ensure_path_outside_workspace_before_create(&root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        std::fs::create_dir_all(root.join("locks"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            root: std::fs::canonicalize(&root)?,
            workspace_id: ws_id,
        })
    }

    /// Pure read-only listing that NEVER creates directories or files on disk.
    pub fn list_read_only(store_root: &Path, workspace_root: &Path) -> io::Result<Vec<RoutineSpec>> {
        let canon_ws = ensure_path_outside_workspace_before_create(store_root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        let file_path = store_root.join(format!("{ws_id}.routines.json"));
        if !file_path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read(&file_path)?;
        let list: Vec<RoutineSpec> = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(list)
    }

    fn data_path(&self) -> PathBuf {
        self.root.join(format!("{}.routines.json", self.workspace_id))
    }

    fn lock(&self) -> io::Result<File> {
        let lock_path = self.root.join("locks").join(format!("{}.lock", self.workspace_id));
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let f = opts.open(&lock_path)?;
        f.lock()?;
        Ok(f)
    }

    fn load_locked(&self) -> io::Result<Vec<RoutineSpec>> {
        let p = self.data_path();
        if !p.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read(&p)?;
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn save_locked(&self, routines: &[RoutineSpec]) -> io::Result<()> {
        use std::io::Write;
        let dest = self.data_path();
        let bytes = serde_json::to_vec_pretty(routines)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let seq = ROUTINE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self.root.join(format!(
            ".{}.{}.{}.tmp",
            self.workspace_id,
            std::process::id(),
            seq
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        if let Err(e) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
            drop(f);
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        drop(f);
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        sync_dir(&self.root)?;
        Ok(())
    }

    pub fn list(&self) -> io::Result<Vec<RoutineSpec>> {
        let _lock = self.lock()?;
        self.load_locked()
    }

    pub fn upsert(&self, spec: RoutineSpec) -> io::Result<RoutineSpec> {
        validate_routine_spec(&spec)?;
        let _lock = self.lock()?;
        let mut list = self.load_locked()?;
        if let Some(existing) = list.iter_mut().find(|r| r.id == spec.id) {
            *existing = spec.clone();
        } else {
            if list.len() >= MAX_ROUTINES_PER_WORKSPACE {
                return Err(io::Error::other(
                    format!("routine cap ({MAX_ROUTINES_PER_WORKSPACE}) reached"),
                ));
            }
            list.push(spec.clone());
        }
        self.save_locked(&list)?;
        Ok(spec)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> io::Result<RoutineSpec> {
        validate_routine_id(id)?;
        let _lock = self.lock()?;
        let mut list = self.load_locked()?;
        let item = list
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("routine `{id}` not found")))?;
        item.enabled = enabled;
        let cloned = item.clone();
        self.save_locked(&list)?;
        Ok(cloned)
    }

    pub fn remove(&self, id: &str) -> io::Result<bool> {
        validate_routine_id(id)?;
        let _lock = self.lock()?;
        let mut list = self.load_locked()?;
        let before = list.len();
        list.retain(|r| r.id != id);
        let removed = list.len() != before;
        if removed {
            self.save_locked(&list)?;
        }
        Ok(removed)
    }

    pub fn record_run(&self, id: &str) -> io::Result<()> {
        validate_routine_id(id)?;
        let _lock = self.lock()?;
        let mut list = self.load_locked()?;
        if let Some(item) = list.iter_mut().find(|r| r.id == id) {
            item.last_run_ms = Some(now_ms());
            item.run_count = item.run_count.saturating_add(1);
            self.save_locked(&list)?;
        }
        Ok(())
    }

    fn results_path(&self) -> PathBuf {
        self.root.join(format!("{}.routine_results.json", self.workspace_id))
    }

    fn load_results_locked(&self) -> io::Result<BTreeMap<String, RoutineRunReceipt>> {
        let p = self.results_path();
        if !p.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = std::fs::read(&p)?;
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Persists the latest dispatch result for a routine/hidden bot (bounded, atomic, locked).
    pub fn save_last_result(&self, receipt: &RoutineRunReceipt) -> io::Result<()> {
        validate_routine_id(&receipt.routine_id)?;
        let _lock = self.lock()?;
        let mut map = self.load_results_locked()?;
        map.insert(receipt.routine_id.clone(), receipt.clone());
        while map.len() > MAX_ROUTINES_PER_WORKSPACE {
            let Some(victim) = map.keys().next().cloned() else { break };
            map.remove(&victim);
        }
        let bytes = serde_json::to_vec_pretty(&map)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_private(&self.root, &self.results_path(), &self.workspace_id, &bytes)
    }

    /// Reads the last persisted dispatch result for a single routine/hidden bot.
    pub fn last_result(&self, id: &str) -> io::Result<Option<RoutineRunReceipt>> {
        validate_routine_id(id)?;
        let _lock = self.lock()?;
        Ok(self.load_results_locked()?.remove(id))
    }

    /// Lists every persisted dispatch result (read-only: creates zero files).
    pub fn list_results_read_only(store_root: &Path, workspace_root: &Path) -> io::Result<Vec<RoutineRunReceipt>> {
        let canon_ws = ensure_path_outside_workspace_before_create(store_root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        let p = store_root.join(format!("{ws_id}.routine_results.json"));
        if !p.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read(&p)?;
        let map: BTreeMap<String, RoutineRunReceipt> =
            serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(map.into_values().collect())
    }
}

/// Atomic 0600 temp-write + fsync + rename + parent-dir fsync (shared by store files).
pub(crate) fn atomic_write_private(
    root: &Path,
    dest: &Path,
    prefix: &str,
    bytes: &[u8],
) -> io::Result<()> {
    use std::io::Write;
    let seq = ROUTINE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = root.join(format!(".{prefix}.{}.{seq}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(root)
}

/// Evaluates whether any watched file in `workspace_root` changed since `prev_hashes` using
/// strictly confined `read_confined_file_bytes` (zero symlink/traversal escape!).
pub fn poll_file_watch_trigger(
    workspace_root: &Path,
    rel_paths: &[String],
    prev_hashes: &mut BTreeMap<String, String>,
) -> io::Result<Vec<String>> {
    let mut changed = Vec::new();
    for rel in rel_paths {
        validate_watch_rel_path(rel)?;
        let hash = match read_confined_file_bytes(workspace_root, rel, 2 * 1024 * 1024) {
            Ok((bytes, _)) => sha256_hex(&bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => "MISSING".into(),
            Err(e) => return Err(e),
        };
        let is_diff = match prev_hashes.get(rel) {
            Some(old) => old != &hash,
            None => false, // Initial baseline establishes fingerprint without false-firing
        };
        prev_hashes.insert(rel.clone(), hash);
        if is_diff {
            changed.push(rel.clone());
        }
    }
    Ok(changed)
}

/// Evaluates whether an incoming desktop surface event matches a `DesktopEvent` trigger.
pub fn matches_desktop_event(
    trigger: &RoutineTrigger,
    surface: &str,
    observed_text: &str,
) -> bool {
    match trigger {
        RoutineTrigger::DesktopEvent {
            surface: want_surface,
            contains_text,
        } => {
            (want_surface == "*" || want_surface.eq_ignore_ascii_case(surface))
                && observed_text.contains(contains_text.as_str())
        }
        _ => false,
    }
}

pub type RoutineCallback = Arc<
    dyn Fn(RoutineSpec) -> std::pin::Pin<Box<dyn Future<Output = io::Result<String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Default)]
struct EngineState {
    closed: bool,
    tasks: HashMap<String, JoinHandle<()>>,
    draining: Vec<JoinHandle<()>>,
    in_flight_drains: usize,
}

/// Drop guard tracking `in_flight_drains` and ensuring that if a `shutdown()` caller is
/// cancelled/timed-out while awaiting a drained task handle, the handle is placed back into
/// `draining` and any waiting `shutdown()` callers are woken immediately!
struct RequeueOnDrop {
    state: Arc<StdMutex<EngineState>>,
    wakeup: Arc<tokio::sync::Notify>,
    handle: Option<JoinHandle<()>>,
    accounted: bool,
}

impl Drop for RequeueOnDrop {
    fn drop(&mut self) {
        if self.accounted {
            self.accounted = false;
            // std::sync::Mutex is NEVER held across `.await`, so locking here is always deterministic!
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.in_flight_drains = st.in_flight_drains.saturating_sub(1);
            if let Some(h) = self.handle.take() {
                st.draining.push(h);
            }
            drop(st);
            self.wakeup.notify_waiters();
        }
    }
}

/// Bounded, zero-idle-overhead personal routine runner with fail-closed `lyon-sandbox` risk gating,
/// real on-demand `Interval`/`FileWatch`/`DesktopEvent` trigger scheduling, and cancellation-safe
/// shutdown barrier.
pub struct LocalRoutineEngine {
    workspace_root: PathBuf,
    allow_write: bool,
    max_concurrency: usize,
    slots: Arc<Semaphore>,
    state: Arc<StdMutex<EngineState>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    drain_wakeup: Arc<tokio::sync::Notify>,
    desktop_tx: tokio::sync::broadcast::Sender<(String, String)>,
    webhook_tx: tokio::sync::broadcast::Sender<String>,
    policy: RiskPolicyEngine,
}

impl LocalRoutineEngine {
    pub fn new(workspace_root: PathBuf, max_concurrency: usize, allow_write: bool) -> Self {
        let cap = max_concurrency.max(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (desktop_tx, _) = tokio::sync::broadcast::channel(64);
        let (webhook_tx, _) = tokio::sync::broadcast::channel(64);
        let rp = RiskPolicy {
            readable_roots: vec![workspace_root.clone()],
            writable_roots: if allow_write {
                vec![workspace_root.clone()]
            } else {
                Vec::new()
            },
            max_tier: if allow_write {
                RiskTier::ReversibleWrite
            } else {
                RiskTier::ReadOnly
            },
            ..RiskPolicy::default()
        };
        let policy = RiskPolicyEngine::new(rp);
        Self {
            workspace_root,
            allow_write,
            max_concurrency: cap,
            slots: Arc::new(Semaphore::new(cap)),
            state: Arc::new(StdMutex::new(EngineState::default())),
            shutdown_tx,
            shutdown_rx,
            drain_wakeup: Arc::new(tokio::sync::Notify::new()),
            desktop_tx,
            webhook_tx,
            policy,
        }
    }

    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    pub fn allow_write(&self) -> bool {
        self.allow_write
    }

    /// Returns number of active background routine tasks (strictly `0` when idle!).
    pub async fn active_task_count(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).tasks.len()
    }

    /// Broadcasts a desktop surface observation to any active `DesktopEvent` routine triggers.
    pub fn dispatch_desktop_event(&self, surface: &str, observed_text: &str) -> usize {
        self.desktop_tx
            .send((surface.to_owned(), observed_text.to_owned()))
            .unwrap_or(0)
    }

    /// Broadcasts a local webhook token event to any active `Webhook` trigger (Hidden Bots).
    pub fn dispatch_webhook_event(&self, token: &str) -> usize {
        self.webhook_tx.send(token.to_owned()).unwrap_or(0)
    }

    fn enforce_policy(&self, spec: &RoutineSpec, workspace_root: &Path, allow_write: bool) -> io::Result<()> {
        if spec.requires_write {
            if !allow_write || !self.allow_write {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("routine `{}` requires write permission (denied in read-only mode)", spec.id),
                ));
            }
            let check = self.policy.decide(&Operation::WriteFile {
                path: workspace_root.join(".routine_check"),
            });
            if !check.allowed {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("sandbox policy denied routine `{}`: {}", spec.id, check.reason),
                ));
            }
        }
        Ok(())
    }

    /// Executes a single routine run under bounded concurrency semaphore, `RiskPolicyEngine` check,
    /// and strict per-run timeout deadline.
    pub async fn run_once<F, Fut>(
        &self,
        spec: &RoutineSpec,
        workspace_root: &Path,
        allow_write: bool,
        runner: F,
    ) -> io::Result<RoutineRunReceipt>
    where
        F: FnOnce(RoutineSpec) -> Fut,
        Fut: Future<Output = io::Result<String>>,
    {
        validate_routine_spec(spec)?;
        if self.state.lock().unwrap_or_else(|e| e.into_inner()).closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "routine engine is shut down",
            ));
        }
        self.enforce_policy(spec, workspace_root, allow_write)?;

        let _permit = self.slots.acquire().await.map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "routine engine semaphore closed")
        })?;
        let started = Instant::now();
        let timeout = Duration::from_millis(spec.timeout_ms);
        match tokio::time::timeout(timeout, runner(spec.clone())).await {
            Ok(Ok(mut out)) => {
                if out.len() > MAX_OUTPUT_BYTES {
                    out.truncate(MAX_OUTPUT_BYTES);
                }
                Ok(RoutineRunReceipt {
                    routine_id: spec.id.clone(),
                    ok: true,
                    output: out,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    error: None,
                })
            }
            Ok(Err(e)) => Ok(RoutineRunReceipt {
                routine_id: spec.id.clone(),
                ok: false,
                output: String::new(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(e.to_string()),
            }),
            Err(_) => Ok(RoutineRunReceipt {
                routine_id: spec.id.clone(),
                ok: false,
                output: String::new(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(format!(
                    "routine `{}` timed out after {}ms",
                    spec.id, spec.timeout_ms
                )),
            }),
        }
    }

    /// Spawns a guarded background task ONLY for an enabled routine, enforcing `RiskPolicyEngine`,
    /// `allow_write`, concurrency semaphore, AND per-run timeout on EVERY execution!
    pub async fn spawn_background<F, Fut>(
        self: &Arc<Self>,
        spec: RoutineSpec,
        task_fn: F,
    ) -> io::Result<()>
    where
        F: FnOnce(RoutineSpec) -> Fut + Send + 'static,
        Fut: Future<Output = io::Result<String>> + Send + 'static,
    {
        validate_routine_spec(&spec)?;
        if !spec.enabled {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to spawn disabled routine",
            ));
        }
        // #12: Enforce RiskPolicyEngine & allow_write BEFORE spawning!
        self.enforce_policy(&spec, &self.workspace_root, self.allow_write)?;

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "routine engine is shut down",
            ));
        }
        if st.tasks.contains_key(&spec.id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("routine `{}` is already running", spec.id),
            ));
        }
        let id = spec.id.clone();
        let eng = Arc::clone(self);
        let ws = self.workspace_root.clone();
        let aw = self.allow_write;
        let handle = tokio::spawn(async move {
            let _ = eng.run_once(&spec, &ws, aw, task_fn).await;
        });
        st.tasks.insert(id, handle);
        Ok(())
    }

    /// Schedules a real on-demand trigger loop (`Interval`, `FileWatch`, or `DesktopEvent`) for an
    /// enabled routine, routing EVERY trigger fire through the guarded `run_once` path!
    pub async fn schedule_routine(
        self: &Arc<Self>,
        spec: RoutineSpec,
        on_fire: RoutineCallback,
    ) -> io::Result<()> {
        validate_routine_spec(&spec)?;
        if !spec.enabled {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to schedule disabled routine",
            ));
        }
        self.enforce_policy(&spec, &self.workspace_root, self.allow_write)?;

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "routine engine is shut down",
            ));
        }
        // Cancel any prior schedule for the same ID cleanly before replacing.
        if let Some(prev) = st.tasks.remove(&spec.id) {
            prev.abort();
            st.draining.push(prev);
        }

        let id = spec.id.clone();
        let eng = Arc::clone(self);
        let ws = self.workspace_root.clone();
        let aw = self.allow_write;
        let mut desktop_rx = self.desktop_tx.subscribe();
        let mut webhook_rx = self.webhook_tx.subscribe();

        let handle = tokio::spawn(async move {
            match spec.trigger.clone() {
                RoutineTrigger::Interval { interval_secs } => {
                    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs.max(1)));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // Skip immediate tick 0 so interval fires after `interval_secs`
                    ticker.tick().await;
                    loop {
                        ticker.tick().await;
                        let cb = Arc::clone(&on_fire);
                        let _ = eng.run_once(&spec, &ws, aw, move |s| cb(s)).await;
                    }
                }
                RoutineTrigger::FileWatch { rel_paths } => {
                    let mut prev_hashes = BTreeMap::new();
                    let _ = poll_file_watch_trigger(&ws, &rel_paths, &mut prev_hashes);
                    let mut ticker = tokio::time::interval(Duration::from_millis(500));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        ticker.tick().await;
                        if let Ok(changed) = poll_file_watch_trigger(&ws, &rel_paths, &mut prev_hashes)
                            && !changed.is_empty() {
                                let cb = Arc::clone(&on_fire);
                                let _ = eng.run_once(&spec, &ws, aw, move |s| cb(s)).await;
                            }
                    }
                }
                RoutineTrigger::DesktopEvent { .. } => {
                    loop {
                        match desktop_rx.recv().await {
                            Ok((surface, text)) => {
                                if matches_desktop_event(&spec.trigger, &surface, &text) {
                                    let cb = Arc::clone(&on_fire);
                                    let _ = eng.run_once(&spec, &ws, aw, move |s| cb(s)).await;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
                RoutineTrigger::Webhook { token } => loop {
                    match webhook_rx.recv().await {
                        Ok(fired) => {
                            if fired.eq_ignore_ascii_case(&token) {
                                let cb = Arc::clone(&on_fire);
                                let _ = eng.run_once(&spec, &ws, aw, move |s| cb(s)).await;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                },
            }
        });
        st.tasks.insert(id, handle);
        Ok(())
    }

    /// Cancels and awaits a single scheduled routine, releasing background resources back to 0
    /// when the last enabled routine stops.
    pub async fn cancel_routine(&self, id: &str) -> bool {
        let handle = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.tasks.remove(id)
        };
        if let Some(h) = handle {
            h.abort();
            let _ = h.await;
            true
        } else {
            false
        }
    }

    /// Cancellation-safe 2-pass abort-all + shared `watch` barrier shutdown (#13):
    /// - Marks closed & moves ALL live tasks into `draining`, calling `abort()` on every handle.
    /// - Drains handles one-by-one using a `RequeueOnDrop` guard: if THIS caller is cancelled by
    ///   an outer timeout while awaiting a handle, the handle is automatically returned to `draining`
    ///   so any concurrent or retry `shutdown()` caller finishes the drain and publishes `true`!
    pub async fn shutdown(&self) {
        self.slots.close();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            let drained: Vec<JoinHandle<()>> = st.tasks.drain().map(|(_, h)| h).collect();
            for h in drained {
                h.abort();
                st.draining.push(h);
            }
            for h in &st.draining {
                h.abort();
            }
        }

        loop {
            let notified = self.drain_wakeup.notified();
            let next = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(h) = st.draining.pop() {
                    st.in_flight_drains += 1;
                    Some(h)
                } else if st.tasks.is_empty() && st.in_flight_drains == 0 {
                    let _ = self.shutdown_tx.send(true);
                    self.drain_wakeup.notify_waiters();
                    return;
                } else {
                    None
                }
            };
            if let Some(h) = next {
                let mut guard = RequeueOnDrop {
                    state: Arc::clone(&self.state),
                    wakeup: Arc::clone(&self.drain_wakeup),
                    handle: Some(h),
                    accounted: true,
                };
                if let Some(handle_ref) = guard.handle.as_mut() {
                    let _ = handle_ref.await;
                    guard.handle = None;
                }
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.in_flight_drains = st.in_flight_drains.saturating_sub(1);
                    guard.accounted = false;
                    if st.tasks.is_empty() && st.draining.is_empty() && st.in_flight_drains == 0 {
                        let _ = self.shutdown_tx.send(true);
                    }
                }
                self.drain_wakeup.notify_waiters();
            } else {
                // Another caller is currently awaiting a handle: wait for either full completion
                // or a wakeup if that caller is cancelled and requeues its handle!
                let mut rx = self.shutdown_rx.clone();
                if *rx.borrow() {
                    return;
                }
                tokio::select! {
                    _ = rx.wait_for(|done| *done) => return,
                    _ = notified => {}
                }
            }
        }
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let f = File::open(dir)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
