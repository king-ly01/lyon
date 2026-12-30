//! Event-driven Hidden Bots (background personal agents).
//!
//! A hidden bot is a `RoutineSpec` with an `hb_*` id, so every bot run inherits the routine
//! engine's bounded concurrency, per-run timeout, `lyon-sandbox` risk policy and 2-pass shutdown,
//! while adding hidden-bot storage plus persisted dispatch receipts (`{ws}.hidden_bots.json`,
//! `{ws}.hidden_bot_runs.json`) so `/hidden-bot runs` shows real execution history.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lyon_memory::{ensure_path_outside_workspace_before_create, workspace_id_for_root};
use serde::{Deserialize, Serialize};

use crate::routines::{
    atomic_write_private, validate_routine_spec, LocalRoutineEngine, RoutineCallback,
    RoutineRunReceipt, RoutineSpec, RoutineTrigger,
};

pub const MAX_HIDDEN_BOTS_PER_WORKSPACE: usize = 32;
pub const MAX_BOT_RUNS_RETAINED: usize = 64;
pub const MAX_BOT_OUTPUT_BYTES: usize = 16 * 1024;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HiddenBotTrigger {
    Schedule { interval_secs: u64 },
    FileWatch { rel_paths: Vec<String> },
    Webhook { token: String },
}

impl HiddenBotTrigger {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Schedule { .. } => "schedule",
            Self::FileWatch { .. } => "file_watch",
            Self::Webhook { .. } => "webhook",
        }
    }

    pub fn to_routine_trigger(&self) -> RoutineTrigger {
        match self {
            Self::Schedule { interval_secs } => RoutineTrigger::Interval {
                interval_secs: *interval_secs,
            },
            Self::FileWatch { rel_paths } => RoutineTrigger::FileWatch {
                rel_paths: rel_paths.clone(),
            },
            Self::Webhook { token } => RoutineTrigger::Webhook {
                token: token.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HiddenBotSpec {
    pub id: String,
    pub name: String,
    pub trigger: HiddenBotTrigger,
    pub prompt: String,
    pub enabled: bool,
    #[serde(default)]
    pub requires_write: bool,
    pub timeout_ms: u64,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub last_run_ms: Option<u64>,
    #[serde(default)]
    pub run_count: u64,
}

impl HiddenBotSpec {
    pub fn to_routine_spec(&self) -> RoutineSpec {
        RoutineSpec {
            id: self.id.clone(),
            name: self.name.clone(),
            trigger: self.trigger.to_routine_trigger(),
            prompt: self.prompt.clone(),
            enabled: self.enabled,
            requires_write: self.requires_write,
            timeout_ms: self.timeout_ms,
            created_at_ms: self.created_at_ms,
            last_run_ms: self.last_run_ms,
            run_count: self.run_count,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HiddenBotRun {
    pub bot_id: String,
    pub ok: bool,
    pub output: String,
    pub error: Option<String>,
    pub elapsed_ms: u64,
    pub at_ms: u64,
}

pub fn validate_hidden_bot_id(id: &str) -> io::Result<()> {
    let valid_rest = id
        .strip_prefix("hb_")
        .map(|rest| (2..=45).contains(&rest.len()))
        .unwrap_or(false);
    let chars_ok = id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid_rest || !chars_ok || !(5..=48).contains(&id.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid hidden bot id `{id}` (must match hb_[a-z0-9_]{{2,45}})"),
        ));
    }
    Ok(())
}

pub fn validate_hidden_bot_spec(spec: &HiddenBotSpec) -> io::Result<()> {
    validate_hidden_bot_id(&spec.id)?;
    validate_routine_spec(&spec.to_routine_spec())
}

/// Workspace-isolated hidden-bot store living strictly OUTSIDE `workspace_root`.
#[derive(Debug, Clone)]
pub struct LocalHiddenBotStore {
    root: PathBuf,
    workspace_id: String,
}

impl LocalHiddenBotStore {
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

    fn data_path(&self) -> PathBuf {
        self.root.join(format!("{}.hidden_bots.json", self.workspace_id))
    }

    fn runs_path(&self) -> PathBuf {
        self.root.join(format!("{}.hidden_bot_runs.json", self.workspace_id))
    }

    fn lock(&self) -> io::Result<File> {
        let lock_path = self
            .root
            .join("locks")
            .join(format!("{}.bots.lock", self.workspace_id));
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

    fn load_bots(path: &Path) -> io::Result<Vec<HiddenBotSpec>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read(path)?;
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn save_bots(&self, bots: &[HiddenBotSpec]) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(bots)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_private(&self.root, &self.data_path(), &self.workspace_id, &bytes)
    }

    pub fn list_read_only(
        store_root: &Path,
        workspace_root: &Path,
    ) -> io::Result<Vec<HiddenBotSpec>> {
        let canon_ws = ensure_path_outside_workspace_before_create(store_root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        Self::load_bots(&store_root.join(format!("{ws_id}.hidden_bots.json")))
    }

    pub fn list_runs_read_only(
        store_root: &Path,
        workspace_root: &Path,
    ) -> io::Result<Vec<HiddenBotRun>> {
        let canon_ws = ensure_path_outside_workspace_before_create(store_root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        let path = store_root.join(format!("{ws_id}.hidden_bot_runs.json"));
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read(&path)?;
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn list(&self) -> io::Result<Vec<HiddenBotSpec>> {
        let _guard = self.lock()?;
        Self::load_bots(&self.data_path())
    }

    pub fn upsert(&self, spec: HiddenBotSpec) -> io::Result<HiddenBotSpec> {
        validate_hidden_bot_spec(&spec)?;
        let _guard = self.lock()?;
        let mut bots = Self::load_bots(&self.data_path())?;
        match bots.iter_mut().find(|b| b.id == spec.id) {
            Some(existing) => *existing = spec.clone(),
            None => {
                if bots.len() >= MAX_HIDDEN_BOTS_PER_WORKSPACE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("hidden bot limit reached ({MAX_HIDDEN_BOTS_PER_WORKSPACE})"),
                    ));
                }
                bots.push(spec.clone());
            }
        }
        self.save_bots(&bots)?;
        Ok(spec)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> io::Result<HiddenBotSpec> {
        let _guard = self.lock()?;
        let mut bots = Self::load_bots(&self.data_path())?;
        let bot = bots
            .iter_mut()
            .find(|b| b.id == id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("unknown bot `{id}`")))?;
        bot.enabled = enabled;
        let out = bot.clone();
        self.save_bots(&bots)?;
        Ok(out)
    }

    pub fn remove(&self, id: &str) -> io::Result<bool> {
        let _guard = self.lock()?;
        let mut bots = Self::load_bots(&self.data_path())?;
        let before = bots.len();
        bots.retain(|b| b.id != id);
        if bots.len() == before {
            return Ok(false);
        }
        self.save_bots(&bots)?;
        Ok(true)
    }

    /// Records a real dispatch result: bumps the bot's run counters and appends a bounded receipt.
    pub fn record_run(&self, id: &str, ok: bool, output: &str, elapsed_ms: u64) -> io::Result<()> {
        let _guard = self.lock()?;
        let at_ms = now_ms();
        let mut bots = Self::load_bots(&self.data_path())?;
        if let Some(bot) = bots.iter_mut().find(|b| b.id == id) {
            bot.last_run_ms = Some(at_ms);
            bot.run_count = bot.run_count.saturating_add(1);
            self.save_bots(&bots)?;
        }
        let mut runs = Self::load_runs(&self.runs_path())?;
        let clipped = clip_output(output);
        runs.push(HiddenBotRun {
            bot_id: id.to_owned(),
            ok,
            output: if ok { clipped.clone() } else { String::new() },
            error: if ok { None } else { Some(clipped) },
            elapsed_ms,
            at_ms,
        });
        if runs.len() > MAX_BOT_RUNS_RETAINED {
            let drop_n = runs.len() - MAX_BOT_RUNS_RETAINED;
            runs.drain(0..drop_n);
        }
        let bytes = serde_json::to_vec_pretty(&runs)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_private(
            &self.root,
            &self.runs_path(),
            &format!("{}-runs", self.workspace_id),
            &bytes,
        )
    }

    fn load_runs(path: &Path) -> io::Result<Vec<HiddenBotRun>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read(path)?;
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn runs(&self) -> io::Result<Vec<HiddenBotRun>> {
        let _guard = self.lock()?;
        Self::load_runs(&self.runs_path())
    }

    pub fn last_run(&self, id: &str) -> io::Result<Option<HiddenBotRun>> {
        Ok(self.runs()?.into_iter().rev().find(|r| r.bot_id == id))
    }
}

fn clip_output(output: &str) -> String {
    if output.len() <= MAX_BOT_OUTPUT_BYTES {
        return output.to_owned();
    }
    let mut end = MAX_BOT_OUTPUT_BYTES;
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = output[..end].to_owned();
    out.push_str("\n…(truncated)");
    out
}

/// Hidden-bot dispatcher: reuses `LocalRoutineEngine` while persisting every run receipt.
pub struct LocalHiddenBotEngine {
    routine: Arc<LocalRoutineEngine>,
    store: LocalHiddenBotStore,
    workspace_root: PathBuf,
}

impl LocalHiddenBotEngine {
    pub fn new(
        workspace_root: PathBuf,
        store: LocalHiddenBotStore,
        max_concurrency: usize,
        allow_write: bool,
    ) -> Self {
        Self {
            routine: Arc::new(LocalRoutineEngine::new(
                workspace_root.clone(),
                max_concurrency,
                allow_write,
            )),
            store,
            workspace_root,
        }
    }

    pub fn routine_engine(&self) -> &Arc<LocalRoutineEngine> {
        &self.routine
    }

    pub fn store(&self) -> &LocalHiddenBotStore {
        &self.store
    }

    fn persist_wrapping(store: LocalHiddenBotStore, on_fire: RoutineCallback) -> RoutineCallback {
        Arc::new(move |spec: RoutineSpec| {
            let on_fire = Arc::clone(&on_fire);
            let store = store.clone();
            Box::pin(async move {
                let started = std::time::Instant::now();
                let result = on_fire(spec.clone()).await;
                let elapsed_ms = started.elapsed().as_millis() as u64;
                match &result {
                    Ok(out) => {
                        let _ = store.record_run(&spec.id, true, out, elapsed_ms);
                    }
                    Err(e) => {
                        let _ = store.record_run(&spec.id, false, &e.to_string(), elapsed_ms);
                    }
                }
                result
            })
        })
    }

    /// Starts the real background trigger loop for an enabled bot (schedule / file-watch / webhook).
    pub async fn schedule_bot(
        self: &Arc<Self>,
        spec: HiddenBotSpec,
        on_fire: RoutineCallback,
    ) -> io::Result<()> {
        validate_hidden_bot_spec(&spec)?;
        let wrapped = Self::persist_wrapping(self.store.clone(), on_fire);
        self.routine
            .schedule_routine(spec.to_routine_spec(), wrapped)
            .await
    }

    /// Runs one dispatch immediately (used by `/hidden-bot run`) and persists the receipt.
    pub async fn run_now(
        &self,
        spec: &HiddenBotSpec,
        on_fire: RoutineCallback,
    ) -> io::Result<RoutineRunReceipt> {
        validate_hidden_bot_spec(spec)?;
        let started = std::time::Instant::now();
        let inner = Arc::clone(&on_fire);
        let receipt = self
            .routine
            .run_once(
                &spec.to_routine_spec(),
                self.routine_workspace(),
                self.routine.allow_write(),
                move |routine_spec| async move { inner(routine_spec).await },
            )
            .await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let payload = receipt.output.clone();
        let ok = receipt.ok;
        self.store.record_run(&spec.id, ok, &payload, elapsed_ms)?;
        Ok(receipt)
    }

    fn routine_workspace(&self) -> &Path {
        &self.workspace_root
    }

    pub fn dispatch_webhook(&self, token: &str) -> usize {
        self.routine.dispatch_webhook_event(token)
    }

    pub async fn active_bot_count(&self) -> usize {
        self.routine.active_task_count().await
    }

    pub async fn cancel_bot(&self, id: &str) -> bool {
        self.routine.cancel_routine(id).await
    }

    pub async fn shutdown(&self) {
        self.routine.shutdown().await;
    }
}

/// Aggregated per-bot counters for `/hidden-bot list`.
pub fn summarize_bots(bots: &[HiddenBotSpec]) -> BTreeMap<String, (bool, u64, &'static str)> {
    bots.iter()
        .map(|b| {
            (
                b.id.clone(),
                (b.enabled, b.run_count, b.trigger.kind()),
            )
        })
        .collect()
}
