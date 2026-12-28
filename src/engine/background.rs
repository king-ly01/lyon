//! Session-scoped background tasks: start, list, status, bounded wait and kill.
//!
//! A task belongs to one session and to the Lyon process that started it. What is
//! known about it once that process is gone is its record — id, status, exit code and
//! times, kept by [`record`] below the store directory when [`Tasks::persisting`] made
//! the registry — and nothing more: the command, the output and every PID stay out of
//! it. A record still `running` when read back was lost with its process and is reported
//! `interrupted`. It is never replayed, and nothing is ever signalled by a remembered
//! PID, which the OS may have handed to another program since.
//!
//! How a task really ended goes once to the store's execution audit (`execution-audit/`
//! beside the session store) when the registry was made by [`Tasks::persisting`]: the
//! end the task's monitor observed, a session cleared while the task ran, and a task a
//! previous run lost and this one reports `interrupted`. The line names the session by
//! hash and the task by id, with the exit code the process gave or `null` when none is
//! known; the command, the output and every PID stay out of it. Observed ends are
//! audited before saving. Recovery saves `interrupted` first to avoid duplicate audits
//! on retry. Failed audits remain payable at next ownership, never by restarting the task.

use crate::{Result, store::Store, tools::Tools};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, Weak},
};
use std::time::{Duration, Instant};
use tokio::{io::{AsyncRead, AsyncReadExt}, sync::watch};

mod record;

#[cfg(not(target_os = "linux"))]
type Tree = crate::platform::Group;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux::Tree;

#[cfg(target_os = "linux")]
const SESSION_HINT: &str = "EPERM 本身不能说明文件系统只读。请核查后台进程组（setsid / setpgid）、沙箱策略及已有副作用，再决定是否重试。";

const OUTPUT: usize = 32 * 1024;
const MAX_RUNNING: usize = 16;
const MAX_FINISHED: usize = 32;
/// How long `action: "wait"` holds a call when `timeout_secs` is not given.
const DEFAULT_WAIT: Duration = Duration::from_secs(30);
/// The longest `action: "wait"` holds a call, whatever `timeout_secs` asks for; the task
/// itself keeps running and a later call sees how it ended.
const MAX_WAIT: Duration = Duration::from_secs(600);
/// Why a record from a previous run has no exit status.
const INTERRUPTED: &str = "The original Lyon host did not record a final status. Execution \
    and side effects are unknown; verify the process and artifacts before retrying. \
    The command was not run again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Running,
    Exited,
    Failed,
    Killed,
    /// Read back from a record that still said `running`: the task was lost with its
    /// process. There is no tree behind it, so there is nothing to signal or replay.
    Interrupted,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Failed => "failed",
            Self::Killed => "killed",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "running" => Self::Running,
            "exited" => Self::Exited,
            "failed" => Self::Failed,
            "killed" => Self::Killed,
            "interrupted" => Self::Interrupted,
            _ => return None,
        })
    }
}

type Slot = Arc<Mutex<Option<Session>>>;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) struct Tasks {
    // Never wait for a slot or perform disk I/O while holding the directory lock.
    sessions: Mutex<HashMap<String, Slot>>,
    /// The directory of per-session record files; `None` keeps every record in memory only.
    dir: Option<PathBuf>,
    /// The store whose execution audit takes every final state; `None` audits nothing.
    /// A clone of the engine's own, held for the registry's life and pointing at
    /// nothing that points back: the monitors keep only a `Weak` to the registry.
    store: Option<Store>,
}

impl Default for Tasks {
    fn default() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            dir: None,
            store: None,
        }
    }
}

struct Session {
    tasks: Vec<Task>,
    notices: VecDeque<String>,
    _owner: Option<record::Owner>,
    /// The next task number of this session, saved with its records so that no number
    /// ever names two tasks, whatever happens to the process between them.
    next: u64,
}

impl Session {
    /// Tasks are numbered from `task-1`, as they always were; a record that names
    /// less still never makes a number come back.
    fn new(next: u64) -> Self {
        Self {
            tasks: Vec::new(),
            notices: VecDeque::new(),
            _owner: None,
            next: next.max(1),
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new(1)
    }
}

/// Not `Clone`: a `Task` owns its tree and ends it on drop, so only its `state` is shared.
struct Task {
    id: String,
    state: Arc<Mutex<State>>,
    audit_written: Option<bool>,
    /// The monitor's terminal audit is being written: the record keeps `Running`
    /// until it has been decided, so a concurrent save never publishes a terminal
    /// state that a later audit failure would contradict (FS-P1-037).
    auditing: bool,
}

struct State {
    tree: Option<Tree>,
    status: Status,
    code: Option<i32>,
    started_at: u64,
    finished_at: Option<u64>,
    output: VecDeque<u8>,
    truncated: bool,
    /// Read back from a record: nothing of the process is here, so no output either.
    restored: bool,
    /// The monitor is done: the exit code is recorded and the status final. A wait is
    /// told through `settled_tx`, whose value is this flag.
    settled: bool,
    settled_tx: watch::Sender<bool>,
}

impl Drop for Task {
    fn drop(&mut self) {
        // The monitor also owns the state. Don't wait for it to run before killing.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tree
            .take();
    }
}

impl Tasks {
    /// A registry whose records survive a restart: one file per session in
    /// `background` below the store's own directory, and every final state of a task
    /// in the store's execution audit. A session id that is not a plain name (a
    /// detached subagent has none) keeps its tasks in memory only; how they ended is
    /// audited all the same, by hash.
    pub(super) fn persisting(store: &Store) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            dir: Some(store.directory().join("background")),
            store: Some(store.clone()),
        }
    }

    pub(super) fn clear(&self, session: &str) -> Vec<String> {
        let Some(slot) = self.existing(session) else { return Vec::new() };
        let mut guard = lock(&slot);
        let Some(mut tasks) = guard.take() else {
            return Vec::new();
        };
        let mut warnings = Vec::new();
        for task in &mut tasks.tasks {
            task.kill();
            if task.audit_written.is_none() {
                let entry = task.entry();
                let origin = if entry.status == Status::Killed { "clear" } else { "monitor" };
                let written = self.audit(session, &entry, origin);
                task.audit_written = Some(written);
                if !written {
                    warnings.push(format!("后台进程 {} · 审计未写入", task.id));
                }
            }
        }
        self.save(session, &tasks);
        drop(tasks); // Release the record owner before allowing a new claim.
        self.remove_empty(session, &slot);
        warnings
    }

    pub(super) async fn drain_session(&self, session: &str) -> Vec<Value> {
        let pending: Vec<_> = {
            let Some(slot) = self.existing(session) else { return Vec::new() };
            let guard = lock(&slot);
            let Some(tasks) = guard.as_ref() else { return Vec::new() };
            tasks.tasks.iter().filter_map(|task| {
                let state = lock(&task.state);
                (!state.restored && !state.settled).then(|| state.settled_tx.subscribe())
            }).collect()
        };
        for mut done in pending {
            let _ = done.wait_for(|done| *done).await;
        }
        let Some(slot) = self.existing(session) else { return Vec::new() };
        let guard = lock(&slot);
        let Some(tasks) = guard.as_ref() else { return Vec::new() };
        tasks.tasks.iter().filter_map(|task| {
            let state = lock(&task.state);
            if state.restored { return None; }
            let mut value = snapshot(&task.id, &state, false);
            value["audit_written"] = json!(task.audit_written);
            Some(value)
        }).collect()
    }

    pub(super) async fn call(
        self: &Arc<Self>,
        session: &str,
        tools: &Tools,
        name: &str,
        args: &str,
    ) -> Result<String> {
        let args: serde_json::Map<String, Value> = serde_json::from_str(args)?;
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        };
        if name == "background_run" {
            if args.len() != 1 {
                return Err("invalid background tool arguments".into());
            }
            return self.start(session, tools, text("command").ok_or("missing command")?);
        }
        if name != "manage_task"
            || args
                .keys()
                .any(|key| !matches!(key.as_str(), "action" | "task_id" | "timeout_secs"))
        {
            return Err("invalid background tool arguments".into());
        }
        match text("action") {
            Some("list") => self.list(session),
            Some(action @ ("status" | "kill")) => self.status(
                session,
                action == "kill",
                text("task_id").ok_or("missing task_id")?,
            ),
            Some("wait") => match text("task_id") {
                Some("all") => self.wait_group(session, args.get("timeout_secs"), true).await,
                None | Some("" | "any" | "*") => self.wait_group(session, args.get("timeout_secs"), false).await,
                Some(id) => self.wait(session, id, args.get("timeout_secs")).await,
            },
            _ => Err("action must be list, status, wait or kill".into()),
        }
    }

    fn start(self: &Arc<Self>, session: &str, tools: &Tools, command: &str) -> Result<String> {
        let slot = self.slot(session);
        let mut guard = lock(&slot);
        let tasks = self.session(session, &slot, &mut guard)?;
        prune_finished(&mut tasks.tasks);
        if tasks.tasks.iter().filter(|task| task.is_running()).count() >= MAX_RUNNING {
            return Err(
                crate::t!("后台任务已达上限（{}），请先停止部分任务。", MAX_RUNNING).into(),
            );
        }
        // Reserve space for every live task's terminal status and debt marker.
        if tasks.tasks.len() >= 256 { return Err("background audit backlog full; recover pending audits first".into()); }
        let number = tasks.next;
        let next = number.checked_add(1).ok_or("background task IDs exhausted")?;
        if let Some(dir) = &self.dir && tasks._owner.is_some() {
            let mut entries: Vec<_> = tasks.tasks.iter().map(Task::record_entry).collect();
            entries.push(record::Entry {
                audit_pending: false, id: format!("task-{number}"), status: Status::Running, code: None,
                started_at: crate::log::now_ms(), finished_at: None,
            });
            record::save(dir, session, &record::Record { next, tasks: entries })?;
        }
        tasks.next = next;
        let task = match Task::start(number, tools, command, Arc::downgrade(self), session) {
            Ok(task) => task,
            Err(error) => {
                self.save(session, tasks);
                return Err(error);
            }
        };
        let id = task.id.clone();
        tasks.tasks.push(task);
        Ok(json!({"task_id":id,"status":"running"}).to_string())
    }

    fn list(&self, session: &str) -> Result<String> {
        let slot = self.slot(session);
        let mut guard = lock(&slot);
        let tasks = self.session(session, &slot, &mut guard)?;
        let before = tasks.tasks.len();
        prune_finished(&mut tasks.tasks);
        if tasks.tasks.len() != before {
            self.save(session, tasks);
        }
        let items: Vec<_> = tasks.tasks.iter().map(|task| task.snapshot(false)).collect();
        Ok(json!({"tasks":items}).to_string())
    }

    fn status(&self, session: &str, kill: bool, id: &str) -> Result<String> {
        let slot = self.slot(session);
        let mut guard = lock(&slot);
        let tasks = self.session(session, &slot, &mut guard)?;
        let task = tasks
            .tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or("unknown task_id")?;
        let killed = kill && task.kill();
        let mut out = task.snapshot(true);
        if kill {
            if killed {
                let entry = task.entry();
                task.audit_written = Some(self.notify_final(session, &mut tasks.notices, &entry, "kill"));
            }
            if task.audit_written == Some(false) {
                out["audit_written"] = json!(false);
            }
            prune_finished(&mut tasks.tasks);
            self.save(session, tasks);
        }
        Ok(out.to_string())
    }

    /// Holds the call until the task settles — exit code recorded, status final — or
    /// `timeout_secs` pass, whichever comes first; the task itself is left running.
    async fn wait(&self, session: &str, id: &str, timeout: Option<&Value>) -> Result<String> {
        let bound = wait_bound(timeout)?;
        // Only the shared state comes along: a `Task` owns its tree, and dropping one
        // here would end the very task the call waits for.
        let (id, state) = {
            let slot = self.slot(session);
            let mut guard = lock(&slot);
            let tasks = self.session(session, &slot, &mut guard)?;
            let task = tasks
                .tasks
                .iter()
                .find(|t| t.id == id)
                .ok_or("unknown task_id")?;
            (task.id.clone(), task.state.clone())
        };
        let started = Instant::now();
        let mut settled = lock(&state).settled_tx.subscribe();
        if !*settled.borrow() {
            // Dropping this future (a cancelled turn) leaves the task alone.
            let _ = tokio::time::timeout(bound, settled.changed()).await;
        }
        let state = lock(&state);
        let mut value = snapshot(&id, &state, true);
        value["waited_ms"] = json!(started.elapsed().as_millis() as u64);
        value["timed_out"] = json!(!state.settled);
        Ok(value.to_string())
    }

    // Freeze membership at call time. Watch retains the last value even when
    // a task settles between the snapshot and the first poll of the receiver.
    async fn wait_group(&self, session: &str, timeout: Option<&Value>, all: bool) -> Result<String> {
        use futures_util::{stream::FuturesUnordered, StreamExt};
        let bound = wait_bound(timeout)?;
        let running: Vec<_> = {
            let slot = self.slot(session);
            let mut guard = lock(&slot);
            self.session(session, &slot, &mut guard)?.tasks.iter().filter_map(|task| {
                let state = lock(&task.state);
                (!state.settled).then(|| (task.id.clone(), task.state.clone(), state.settled_tx.subscribe()))
            }).collect()
        };
        if running.is_empty() {
            let mut idle: Value = serde_json::from_str(&self.list(session)?)?;
            idle["timed_out"] = json!(false);
            idle["still_running"] = json!([]);
            idle["status"] = json!("idle");
            return Ok(idle.to_string());
        }
        let started = Instant::now();
        let mut waits: FuturesUnordered<_> = running.iter().map(|(_, _, rx)| {
            let mut rx = rx.clone();
            async move { let _ = rx.wait_for(|done| *done).await; }
        }).collect();
        let _ = tokio::time::timeout(bound, async {
            while waits.next().await.is_some() {
                if !all { break; }
            }
        }).await;
        let mut pending = Vec::new();
        let mut finished = Vec::new();
        for (id, state, _) in &running {
            let state = lock(&state);
            if !state.settled {
                pending.push(id);
            } else if all || finished.is_empty() {
                finished.push(snapshot(id, &state, !all));
            }
        }
        let timed_out = if all { !pending.is_empty() } else { finished.is_empty() };
        let mut result = if all { json!({"tasks":finished}) } else { finished.pop().unwrap_or_else(|| json!({})) };
        result["timed_out"] = json!(timed_out);
        result["waited_ms"] = json!(started.elapsed().as_millis() as u64);
        result["still_running"] = json!(pending);
        Ok(result.to_string())
    }

    fn existing(&self, key: &str) -> Option<Slot> {
        lock(&self.sessions).get(key).cloned()
    }

    fn slot(&self, key: &str) -> Slot {
        lock(&self.sessions).entry(key.to_owned()).or_default().clone()
    }

    // Called with an empty slot locked. A queued caller must reuse that same slot.
    fn remove_empty(&self, key: &str, slot: &Slot) {
        let mut sessions = lock(&self.sessions);
        if Arc::strong_count(slot) == 2 {
            sessions.remove(key);
        }
    }

    fn session<'a>(&self, key: &str, slot: &Slot, current: &'a mut Option<Session>) -> Result<&'a mut Session> {
        if let Some(tasks) = current { return Ok(tasks); }
        match self.open(key) {
            Ok(tasks) => Ok(current.insert(tasks)),
            Err(error) => {
                self.remove_empty(key, slot);
                Err(error)
            }
        }
    }

    /// The session as a previous run left it: tasks it lost read `interrupted` — each
    /// audited once, as the loss it is — and the next number never names one of them
    /// again.
    fn open(&self, key: &str) -> Result<Session> {
        let Some(dir) = self.dir.as_ref().filter(|dir| record::path(dir, key).is_some()) else {
            return Ok(Session::default());
        };
        let owner = record::claim(dir, key)?;
        let mut notices = VecDeque::new();
        let record = record::load(dir, key, |entry, newly_lost| {
            if newly_lost {
                self.notify_final(key, &mut notices, entry, "recovery")
            } else {
                // A retry is not a new task completion: no duplicate user notice.
                self.audit(key, entry, "recovery")
            }
        })
        .map_err(|error| format!(
            "Cannot recover background/{key}.json: {error}. Task history was not reset; verify existing work before retrying."
        ))?;
        let mut tasks: Vec<_> = record.tasks.into_iter().map(Task::restored).collect();
        prune_finished(&mut tasks);
        Ok(Session {
            tasks,
            notices,
            _owner: Some(owner),
            next: record.next.max(1),
        })
    }

    /// Writes the session's record; a failure leaves the tasks in memory and is logged.
    fn save(&self, key: &str, tasks: &Session) {
        let Some(dir) = &self.dir else {
            return;
        };
        if record::path(dir, key).is_none() {
            return;
        }
        Self::persist(dir, key, &Self::record_of(tasks));
    }

    /// The session's state as the record keeps it, taken without the session lock so
    /// the write can run with the lock released.
    fn record_of(tasks: &Session) -> record::Record {
        record::Record {
            next: tasks.next,
            tasks: tasks.tasks.iter().map(Task::record_entry).collect(),
        }
    }

    fn persist(dir: &Path, key: &str, saved: &record::Record) {
        if let Err(error) = record::save(dir, key, saved) {
            crate::log::record(
                "warn",
                "background.record_save_failed",
                json!({"session": key, "error": error.to_string()}),
            );
        }
    }

    pub(super) fn take_notice(&self, key: &str) -> Option<String> {
        let slot = self.existing(key)?;
        match slot.try_lock() {
            Ok(mut guard) => guard.as_mut()?.notices.pop_front(),
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().as_mut()?.notices.pop_front(),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// The monitor's final audit: the append fsyncs, so it runs off the reactor
    /// (FS-P1-037), after the record's state is settled and before the waiters wake.
    async fn settled(&self, key: &str, state: &Arc<Mutex<State>>) {
        let Some(slot) = self.existing(key) else { return };
        let pending = {
            let mut guard = lock(&slot);
            guard.as_mut().and_then(|tasks| {
                let task = tasks.tasks.iter_mut().find(|task| Arc::ptr_eq(&task.state, state))?;
                (task.audit_written.is_none() && !task.auditing).then(|| {
                    let entry = task.entry();
                    let event = self.final_event(key, &entry, "monitor");
                    task.auditing = true;
                    (event, entry)
                })
            })
        };
        let Some((event, entry)) = pending else { return };
        // The mutex is released and the record still reads `Running` while the audit,
        // an fsyncing append, runs off the reactor; it is set before the waiters wake.
        let audited = match event {
            None => true,
            Some(event) => self.audit_event_async(event).await,
        };
        let key = key.to_owned();
        let mut saved = None;
        {
            let mut guard = lock(&slot);
            let Some(tasks) = guard.as_mut() else { return };
            let Some(task) = tasks.tasks.iter_mut().find(|task| Arc::ptr_eq(&task.state, state)) else { return };
            task.auditing = false;
            task.audit_written = Some(self.announce(&entry, &mut tasks.notices, audited));
            if let Some(dir) = self.dir.as_ref().filter(|dir| record::path(dir, &key).is_some()) {
                saved = Some((dir.clone(), Self::record_of(tasks)));
            }
        }
        // The record write fsyncs: off the reactor, and with the session lock released
        // so no concurrent caller waits on disk (FS-P1-037).
        if let Some((dir, saved)) = saved {
            let _ = tokio::task::spawn_blocking(move || Self::persist(&dir, &key, &saved)).await;
        }
    }

    fn notify_final(&self, key: &str, notices: &mut VecDeque<String>, entry: &record::Entry, origin: &str) -> bool {
        let audited = match self.final_event(key, entry, origin) {
            None => true,
            Some(event) => self.audit_event(event),
        };
        self.announce(entry, notices, audited)
    }

    /// The user's notice for a finished task; `audited` says whether its audit was written.
    fn announce(&self, entry: &record::Entry, notices: &mut VecDeque<String>, audited: bool) -> bool {
        let code = entry.code.map(|n| format!(" · exit={n}")).unwrap_or_default();
        let audit = if audited { "" } else { " · 审计未写入" };
        if notices.len() == MAX_FINISHED { notices.pop_front(); }
        notices.push_back(format!(
            "后台进程 {} · {}{code}{audit} · 业务结果待核验", entry.id, entry.status.as_str()
        ));
        audited
    }

    /// One final state to the execution audit: the task by id, the session by hash, the
    /// exit code the process gave or `null` — never the command, the output or a PID.
    /// `origin` says how the end is known: `"monitor"` saw the process end, `"kill"`
    /// records an explicit stop, `"clear"` ended it with its session, `"recovery"` found it
    /// lost by a previous run.
    ///
    /// Written once, best effort. `false` when the store refused it, or for a registry
    /// without one (`None`): only the audit is retried on recovery, and
    /// the task's command is never run again on its account. The refusal is logged, by
    /// hash, and the caller lets the task's notice say so.
    fn audit(&self, key: &str, entry: &record::Entry, origin: &str) -> bool {
        match self.final_event(key, entry, origin) {
            None => true,
            Some(event) => self.audit_event(event),
        }
    }

    /// The terminal audit of `entry`, or `None` when the registry audits nothing.
    fn final_event(&self, key: &str, entry: &record::Entry, origin: &str) -> Option<Value> {
        self.store.as_ref()?;
        Some(json!({
            "time_ms": crate::log::now_ms(),
            "tool": "background_run",
            "stage": "background_final",
            "session": crate::engine::short_prefix_hash(key),
            "task_id": entry.id,
            "status": entry.status.as_str(),
            "exit_code": entry.code,
            "started_at": entry.started_at,
            "finished_at": entry.finished_at,
            "origin": origin,
        }))
    }

    fn audit_event(&self, event: Value) -> bool {
        let Some(store) = &self.store else { return true };
        match store.audit(&event) {
            Ok(()) => true,
            Err(error) => {
                Self::audit_failed(&event, &error.to_string());
                false
            }
        }
    }

    async fn audit_event_async(&self, event: Value) -> bool {
        let Some(store) = &self.store else { return true };
        match store.audit_async(event.clone()).await {
            Ok(()) => true,
            Err(error) => {
                Self::audit_failed(&event, &error.to_string());
                false
            }
        }
    }

    fn audit_failed(event: &Value, error: &str) {
        crate::log::record(
            "warn",
            "background.audit_failed",
            json!({
                "session": event["session"],
                "task_id": event["task_id"],
                "status": event["status"],
                "origin": event["origin"],
                "error": error,
            }),
        );
    }
}

/// How long `action: "wait"` may hold: `timeout_secs` whole seconds, [`DEFAULT_WAIT`]
/// when absent, never more than [`MAX_WAIT`].
fn wait_bound(timeout: Option<&Value>) -> Result<Duration> {
    match timeout {
        None | Some(Value::Null) => Ok(DEFAULT_WAIT),
        Some(value) => value
            .as_u64()
            .map(|secs| Duration::from_secs(secs.min(MAX_WAIT.as_secs())))
            .ok_or_else(|| "timeout_secs must be a whole number of seconds".into()),
    }
}

fn prune_finished(tasks: &mut Vec<Task>) {
    let finished = tasks.iter().filter(|task| lock(&task.state).settled).count();
    let mut excess = finished.saturating_sub(MAX_FINISHED);
    if excess == 0 {
        return;
    }
    tasks.retain(|task| {
        if excess > 0 && task.audit_written == Some(true) && lock(&task.state).settled {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

/// What the model sees of a task: enough to tell how it ended and when. `output` is
/// `null` for a record read back from a previous run, which kept none.
fn snapshot(id: &str, state: &State, output: bool) -> Value {
    let mut value = json!({
        "task_id": id,
        "status": state.status.as_str(),
        "exit_code": state.code,
        "started_at": state.started_at,
        "finished_at": state.finished_at,
    });
    if state.status == Status::Interrupted {
        value["reason"] = json!(INTERRUPTED);
    }
    if output {
        if state.restored {
            value["output"] = Value::Null;
        } else {
            let bytes: Vec<u8> = state.output.iter().copied().collect();
            let text = crate::tools::decode_shell_bytes(&bytes);
            #[cfg(target_os = "linux")]
            if state.code.is_some_and(|code| code != 0)
                && (text.contains("Operation not permitted") || text.contains("EPERM"))
            {
                value["hint"] = json!(SESSION_HINT);
            }
            value["output"] = json!(text);
            value["truncated"] = json!(state.truncated);
        }
    }
    value
}

impl Task {
    fn is_running(&self) -> bool {
        lock(&self.state).status == Status::Running
    }

    fn snapshot(&self, output: bool) -> Value {
        snapshot(&self.id, &lock(&self.state), output)
    }

    fn kill(&self) -> bool {
        let mut state = lock(&self.state);
        if state.tree.take().is_none() { return false; }
        state.status = Status::Killed;
        state.finished_at = Some(crate::log::now_ms());
        true
    }

    // A concurrent session save must not publish a terminal record ahead of its audit.
    fn record_entry(&self) -> record::Entry {
        let mut entry = self.entry();
        if self.audit_written.is_none() || self.auditing {
            entry.status = Status::Running;
            entry.code = None;
            entry.finished_at = None;
            entry.audit_pending = false;
        }
        entry
    }

    fn entry(&self) -> record::Entry {
        let state = lock(&self.state);
        record::Entry {
            id: self.id.clone(),
            audit_pending: self.audit_written == Some(false),
            status: state.status,
            code: state.code,
            started_at: state.started_at,
            finished_at: state.finished_at,
        }
    }

    /// A task read back from a record: settled, with no tree and no output behind it.
    fn restored(entry: record::Entry) -> Self {
        Self {
            id: entry.id,
            audit_written: Some(!entry.audit_pending),
            auditing: false,
            state: Arc::new(Mutex::new(State {
                tree: None,
                status: entry.status,
                code: entry.code,
                started_at: entry.started_at,
                finished_at: entry.finished_at,
                output: VecDeque::new(),
                truncated: false,
                restored: true,
                settled: true,
                settled_tx: watch::channel(true).0,
            })),
        }
    }

    fn start(
        number: u64,
        tools: &Tools,
        command: &str,
        owner: Weak<Tasks>,
        session: &str,
    ) -> Result<Self> {
        let mut shell = tools.shell_command(command)?;
        shell
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(not(target_os = "linux"))]
        crate::platform::own_group(shell.kill_on_drop(true));
        #[cfg(target_os = "linux")]
        let tree = Tree::prepare(&mut shell, tools.sandbox())?;
        let mut child = shell.spawn()?;
        #[cfg(not(target_os = "linux"))]
        let tree = Tree::of(&child).ok_or("could not secure background process tree")?;
        let stdout = child.stdout.take().ok_or("missing stdout")?;
        let stderr = child.stderr.take().ok_or("missing stderr")?;
        let (settled_tx, _) = watch::channel(false);
        let state = Arc::new(Mutex::new(State {
            tree: Some(tree),
            status: Status::Running,
            code: None,
            started_at: crate::log::now_ms(),
            finished_at: None,
            output: VecDeque::new(),
            truncated: false,
            restored: false,
            settled: false,
            settled_tx,
        }));
        let task = Self {
            id: format!("task-{number}"),
            audit_written: None,
            auditing: false,
            state: state.clone(),
        };
        let session = session.to_owned();
        tokio::spawn(async move {
            tokio::join!(
                async {
                    let exit = child.wait().await;
                    let mut state = lock(&state);
                    if state.status == Status::Running {
                        state.code = exit.as_ref().ok().and_then(|status| status.code());
                        state.status = if exit.is_ok() { Status::Exited } else { Status::Failed };
                        state.finished_at = Some(crate::log::now_ms());
                    }
                    state.tree.take();
                },
                drain(stdout, &state),
                drain(stderr, &state)
            );
            // The registry may be gone (the session was cleared or Lyon is exiting):
            // then nobody is left to tell, and nothing is written.
            if let Some(tasks) = owner.upgrade() {
                tasks.settled(&session, &state).await;
            }
            let mut state = lock(&state);
            state.settled = true;
            state.settled_tx.send_replace(true);
        });
        Ok(task)
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin, state: &Mutex<State>) {
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = pipe.read(&mut buf).await {
        let mut state = lock(&state);
        let mut discard = (state.output.len() + n).saturating_sub(OUTPUT);
        state.truncated |= discard > 0;
        if discard > 0 {
            // A cut may land inside a UTF-8 sequence; drop its leading continuation
            // bytes too so the kept tail never starts with half a character.
            while discard < state.output.len() && state.output[discard] & 0xC0 == 0x80 {
                discard += 1;
            }
        }
        state.output.drain(..discard);
        state.output.extend(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::time::{sleep, timeout};

    #[cfg(windows)]
    const LONG: &str = "ping -n 31 127.0.0.1 >nul";
    #[cfg(unix)]
    const LONG: &str = "sleep 30";
    #[cfg(target_os = "linux")]
    const PID_COMMAND: &str = "python3 -c 'import os,time\n\
     os.setpgrp()\n\
     f=open(\"pid.tmp\",\"w\")\n\
     f.write(str(os.getpid()))\n\
     f.close()\n\
     os.replace(\"pid.tmp\",\"pid\")\n\
     time.sleep(30)'";
    // Non-Linux unix probes stay in the launcher's process group, as in
    // `kill_clear_and_drop_stop_tree_and_are_session_scoped`.
    #[cfg(all(unix, not(target_os = "linux")))]
    const PID_COMMAND: &str = "python3 -c 'import os,time\n\
     f=open(\"pid.tmp\",\"w\")\n\
     f.write(str(os.getpid()))\n\
     f.close()\n\
     os.replace(\"pid.tmp\",\"pid\")\n\
     time.sleep(30)'";

    #[cfg(unix)]
    async fn ready_pid(path: &Path) -> i32 {
        timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(path)
                    && let Ok(pid) = text.trim().parse::<i32>()
                {
                    return pid;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    fn tools() -> Tools {
        let tools = Tools::new(std::path::Path::new("."), false, true).unwrap();
        #[cfg(windows)]
        let tools = tools.with_sandbox(crate::sandbox::SandboxPolicy::Off);
        tools
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn unavailable_backend_never_launches_a_background_job() {
        let tools = Tools::new(Path::new("."), false, true).unwrap();
        let tasks = memory();
        let error = tasks.start("a", &tools, "echo blocked").unwrap_err();
        assert!(error.to_string().contains("Windows workspace isolation unavailable"));
        assert_eq!(tasks.list("a").unwrap(), r#"{"tasks":[]}"#);
    }

    fn memory() -> Arc<Tasks> {
        Arc::default()
    }

    /// HM-SBX-P0-1: a task started with the sandbox Off keeps the syscall set of the
    /// shell it was given; `setsid` is the one the task filter used to forbid for every
    /// task. Under a sandbox backend the filter stays, so a task cannot leave the
    /// confinement by starting a new session.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hm_sbx_p0_1_rust_bg_no_seccomp() {
        let tasks = memory();
        // The child must not be a group leader (POSIX setsid fails with EPERM then),
        // so the fork is what tells the filter from the ordinary refusal.
        let command = "python3 -c 'import os, sys\nif os.fork() == 0:\n    os.setsid(); print(\"setsid-ok\"); sys.exit(0)\n_, status = os.wait()\nsys.exit(os.waitstatus_to_exitcode(status))'";
        let unconfined = tools().with_sandbox(crate::sandbox::SandboxPolicy::Off);
        let started: Value = serde_json::from_str(&tasks.call("a", &unconfined, "background_run",
            &json!({"command": command}).to_string()).await.unwrap()).unwrap();
        let id = started["task_id"].as_str().unwrap().to_owned();
        let waited = tasks.call("a", &unconfined, "manage_task", &json!({"action":"wait","task_id":id,"timeout_secs":10}).to_string())
            .await.unwrap();
        let task: Value = serde_json::from_str(&waited).unwrap();
        assert_eq!(task["exit_code"], 0, "{task}");
        assert!(task["output"].as_str().unwrap_or_default().trim().ends_with("setsid-ok"), "{task}");
        tasks.clear("a");

        // With a backend the filter is kept: the same call is refused.
        let policy = crate::sandbox::SandboxPolicy::ReadOnly;
        if policy.backend() == "unavailable" {
            eprintln!("no sandbox backend here; confinement half skipped");
            return;
        }
        let confined = tools().with_sandbox(policy);
        let id: String = match tasks.call("b", &confined, "background_run", &json!({"command": command}).to_string()).await {
            Ok(started) => serde_json::from_str::<Value>(&started).unwrap()["task_id"].as_str().unwrap().to_owned(),
            Err(error) => {
                let text = error.to_string();
                assert!(text.contains("unavailable"), "{text}");
                return;
            }
        };
        let waited = tasks.call("b", &confined, "manage_task", &json!({"action":"wait","task_id":id,"timeout_secs":10}).to_string())
            .await.unwrap();
        let task: Value = serde_json::from_str(&waited).unwrap();
        assert_ne!(task["exit_code"], 0, "{task}");
        assert!(!task["output"].as_str().unwrap_or_default().trim().ends_with("setsid-ok"), "{task}");
        tasks.clear("b");
    }

    /// A registry whose records live in a fresh directory below the temporary one,
    /// with a real store beside them so every final state reaches its execution audit.
    fn persisted(tag: &str) -> (Arc<Tasks>, PathBuf, Store) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lyon-background-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let store = Store::open(&dir.join("sessions.db")).unwrap();
        (Arc::new(Tasks::persisting(&store)), dir, store)
    }

    /// Every line of the execution audit below `dir`, in file order.
    fn audited(dir: &Path) -> Vec<Value> {
        let Ok(entries) = std::fs::read_dir(dir.join("execution-audit")) else {
            return Vec::new();
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        paths
            .iter()
            .flat_map(|path| std::fs::read_to_string(path).unwrap().lines().map(str::to_owned).collect::<Vec<_>>())
            .map(|line| serde_json::from_str(&line).unwrap())
            .collect()
    }

    /// The background final-state events of the audit below `dir`, in order.
    fn finals(dir: &Path) -> Vec<Value> {
        audited(dir).into_iter().filter(|event| event["stage"] == "background_final").collect()
    }

    /// The whole text of the audit below `dir`, to search for what must not be there.
    fn audit_text(dir: &Path) -> String {
        let Ok(entries) = std::fs::read_dir(dir.join("execution-audit")) else {
            return String::new();
        };
        entries.flatten().map(|entry| std::fs::read_to_string(entry.path()).unwrap()).collect()
    }

    /// The keys of a final-state event, sorted: nothing but these may be written.
    fn keys(event: &Value) -> Vec<&str> {
        let mut keys: Vec<_> = event.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
    }

    const FINAL_KEYS: [&str; 11] = [
        "exit_code", "finished_at", "host_principal_hash", "origin", "session", "stage",
        "started_at", "status", "task_id", "time_ms", "tool",
    ];

    async fn run(tasks: &Arc<Tasks>, session: &str, command: &str) -> Value {
        serde_json::from_str::<Value>(
            &tasks
                .call(
                    session,
                    &tools(),
                    "background_run",
                    &json!({"command": command}).to_string(),
                )
                .await
                .unwrap(),
        )
        .unwrap()["task_id"]
            .clone()
    }

    async fn manage(
        tasks: &Arc<Tasks>,
        session: &str,
        action: &str,
        id: &Value,
        timeout: Option<Value>,
    ) -> Result<Value> {
        let mut args = json!({"action": action, "task_id": id});
        if let Some(timeout) = timeout {
            args["timeout_secs"] = timeout;
        }
        Ok(serde_json::from_str(
            &tasks
                .call(session, &tools(), "manage_task", &args.to_string())
                .await?,
        )?)
    }

    async fn status(tasks: &Arc<Tasks>, session: &str, id: &Value) -> Value {
        manage(tasks, session, "status", id, None).await.unwrap()
    }

    async fn until(tasks: &Arc<Tasks>, id: &Value, ready: impl Fn(&Value) -> bool) -> Value {
        timeout(Duration::from_secs(5), async {
            loop {
                let result = status(tasks, "a", id).await;
                if ready(&result) {
                    return result;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    fn read(dir: &Path, session: &str) -> Value {
        serde_json::from_str(
            &std::fs::read_to_string(dir.join("background").join(format!("{session}.json")))
                .unwrap(),
        )
        .unwrap()
    }

    /// The record files below `dir`, by name.
    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir.join("background"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_str().unwrap().to_owned())
            .filter(|name| name.ends_with(".json"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn slow_session_does_not_block_siblings57() {
        let tasks = Arc::new(Tasks::default());
        tasks.list("slow").unwrap();
        let slot = tasks.existing("slow").unwrap();
        let held = lock(&slot);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = tasks.clone();
        let handle = std::thread::spawn(move || tx.send(worker.list("fast").is_ok()).unwrap());
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(tasks.take_notice("slow").is_none());
        drop(held);
        handle.join().unwrap();
        let _ = std::thread::spawn(move || {
            let _guard = slot.lock().unwrap();
            panic!("poison slot");
        }).join();
        let worker = tasks.clone();
        let _ = std::thread::spawn(move || {
            let _guard = worker.sessions.lock().unwrap();
            panic!("poison directory");
        }).join();
        assert!(tasks.list("slow").is_ok());
        assert!(tasks.clear("slow").is_empty());
        assert!(tasks.existing("slow").is_none());
        assert!(tasks.list("fast").is_ok());
    }

    /// Whether the task at `index` of session `a` still leads a live tree.
    fn armed(tasks: &Arc<Tasks>, index: usize) -> bool {
        tasks.sessions.lock().unwrap()["a"].lock().unwrap().as_ref().unwrap().tasks[index]
            .state
            .lock()
            .unwrap()
            .tree
            .is_some()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn running_limit_is_per_session_and_kill_releases_capacity() {
        let tasks = memory();
        let mut last = Value::Null;
        for _ in 0..MAX_RUNNING {
            last = run(&tasks, "a", "exec sleep 30").await;
        }
        let args = r#"{"command":"true"}"#;
        assert!(
            tasks
                .call("a", &tools(), "background_run", args)
                .await
                .unwrap_err()
                .to_string()
                .contains("16")
        );
        tasks
            .call("b", &tools(), "background_run", args)
            .await
            .unwrap();
        manage(&tasks, "a", "kill", &last, None).await.unwrap();
        run(&tasks, "a", "true").await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn background_allows_nested_groups_but_not_new_sessions() {
        let tasks = memory();
        let command = "python3 -c 'import os, subprocess
os.setpgid(0, 0)
assert os.getpgrp() == os.getpid()
subprocess.run([\"/bin/sh\", \"-c\", \"exit 0\"], preexec_fn=os.setpgrp, check=True)
pid = os.fork()
if not pid:
 try: os.setsid()
 except PermissionError: os._exit(0)
 os._exit(1)
assert os.waitpid(pid, 0)[1] == 0'";
        let id = run(&tasks, "a", command).await;
        let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(result["exit_code"], 0, "{result}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn host_loss_stops_grandchildren_before_delayed_write() {
        const NAME: &str = "engine::background::tests::host_loss_stops_grandchildren_before_delayed_write";
        if std::env::var_os("LYON_TEST_BACKGROUND_HOST").is_some() {
            let tasks = memory();
            run(&tasks, "a", "python3 -c 'import os,time; os.setpgrp(); open(\"ready\",\"w\"); time.sleep(2); open(\"late\",\"w\")' & wait").await;
            sleep(Duration::from_secs(10)).await;
            return;
        }
        let (_, dir, _) = persisted("host-loss");
        let mut host = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME]).env("LYON_TEST_BACKGROUND_HOST", "1")
            .current_dir(&dir).kill_on_drop(true).spawn().unwrap();
        timeout(Duration::from_secs(5), async {
            while !dir.join("ready").exists() {
                assert!(host.try_wait().unwrap().is_none());
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        host.kill().await.unwrap();
        sleep(Duration::from_millis(2200)).await;
        assert!(!dir.join("late").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn background_respects_read_only_sandbox() {
        use crate::sandbox::SandboxPolicy::ReadOnly;
        if !crate::sandbox::SandboxPolicy::landlock_available() {
            return;
        }
        let tasks = memory();
        let name = format!(
            ".lyon-background-{}-{}",
            std::process::id(),
            crate::platform::serial()
        );
        let tools = tools().with_sandbox(ReadOnly);
        let id = serde_json::from_str::<Value>(
            &tasks
                .call(
                    "a",
                    &tools,
                    "background_run",
                    &json!({"command": format!("mkdir {name} && rmdir {name}")}).to_string()
                )
                .await
                .unwrap(),
        )
        .unwrap()["task_id"]
            .clone();
        let result = until(&tasks, &id, |v| v["status"] == "exited").await;
        assert_ne!(result["exit_code"], 0);
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("Permission denied")
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn session_failure_keeps_stderr_and_explains_background_restriction() {
        let tasks = memory();
        let command = "python3 -c 'import subprocess; subprocess.run([\"true\"], start_new_session=True)'";
        let id = run(&tasks, "a", command).await;
        let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(result["exit_code"], 1);
        assert!(result["output"].as_str().unwrap().contains("Operation not permitted"));
        assert!(result["hint"].as_str().is_some_and(|s| s.contains("setsid")));
        let id = run(&tasks, "a", "echo 'Operation not permitted'").await;
        let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert!(result.get("hint").is_none());
    }

    #[tokio::test]
    async fn exit_drains_both_streams_and_clear_removes_history() {
        let tasks = memory();
        #[cfg(unix)]
        let command = "echo hello; echo error >&2; exit 7";
        #[cfg(windows)]
        let command = "echo hello & echo error >&2 & exit /b 7";
        let id = run(&tasks, "a", command).await;
        let result = until(&tasks, &id, |v| v["status"] == "exited").await;
        assert_eq!(result["exit_code"], 7);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("hello") && output.contains("error"));
        assert_eq!(
            manage(&tasks, "a", "list", &id, None).await.unwrap()["tasks"][0]["task_id"],
            id
        );
        tasks.clear("a");
        assert!(manage(&tasks, "a", "status", &id, None).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ring_keeps_tail_and_shell_exit_closes_inherited_pipes() {
        let tasks = memory();
        let id = run(&tasks, "a", "printf '%040000dEND' 1; sleep 30 &").await;
        let result = until(&tasks, &id, |v| v["status"] == "exited").await;
        let output = result["output"].as_str().unwrap();
        assert_eq!(output.len(), OUTPUT);
        assert!(output.ends_with("END"));
        assert_eq!(result["truncated"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tri06_truncation_keeps_whole_utf8_characters() {
        let tasks = memory();
        // `é` + 32762 `a` + `éEND` is OUTPUT + 1 bytes: the cut lands on the
        // second byte of the leading `é`, whose orphaned continuation must go too.
        let id = run(&tasks, "a", "printf 'é%032762d' 0 | tr 0 a; printf 'éEND'").await;
        let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(result["timed_out"], false);
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["truncated"], true);
        let output = result["output"].as_str().unwrap();
        assert_eq!(output, format!("{}éEND", "a".repeat(32762)));
        assert!(!output.contains('\u{FFFD}'));
        assert!(output.len() <= OUTPUT, "{}", output.len());
    }

    #[tokio::test]
    async fn kill_clear_and_drop_stop_tree_and_are_session_scoped() {
        for method in ["kill", "clear", "drop"] {
            let tasks = memory();
            #[cfg(target_os = "linux")]
            let command = "python3 -c 'import os,time; os.setpgrp(); print(\"ready\",flush=True); time.sleep(30)' & wait";
            #[cfg(all(unix, not(target_os = "linux")))]
            let command = "sleep 30 & echo ready; wait";
            #[cfg(windows)]
            let command = "echo ready & ping -n 30 127.0.0.1";
            let id = run(&tasks, "a", command).await;
            until(&tasks, &id, |v| {
                v["output"].as_str().unwrap().contains("ready")
            })
            .await;
            assert!(manage(&tasks, "b", "kill", &id, None).await.is_err());
            assert_eq!(
                manage(&tasks, "b", "list", &id, None).await.unwrap()["tasks"],
                json!([])
            );
            let state = Arc::downgrade(&tasks.sessions.lock().unwrap()["a"].lock().unwrap().as_ref().unwrap().tasks[0].state);
            match method {
                "kill" => {
                    assert_eq!(
                        manage(&tasks, "a", "kill", &id, None).await.unwrap()["status"],
                        "killed"
                    );
                    assert!(
                        tasks.sessions.lock().unwrap()["a"].lock().unwrap().as_ref().unwrap().tasks[0]
                            .state
                            .lock()
                            .unwrap()
                            .tree
                            .is_none()
                    );
                }
                "clear" => drop(tasks.clear("a")),
                _ => drop(tasks),
            }
            // The monitor cannot finish while any descendant holds a pipe open.
            timeout(Duration::from_secs(3), async {
                while state.strong_count() > usize::from(method == "kill") {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn finished_task_history_is_capped_while_keeping_running_tasks() {
        let tasks = memory();
        let long = run(&tasks, "a", LONG).await;

        let total_short = MAX_FINISHED + 6;
        let mut short_ids = Vec::with_capacity(total_short);
        for i in 0..total_short {
            let id = run(&tasks, "a", &format!("echo {i}")).await;
            until(&tasks, &id, |status| status["status"] != "running").await;
            short_ids.push(id);
        }

        let listed = manage(&tasks, "a", "list", &Value::Null, None).await.unwrap();
        let items = listed["tasks"].as_array().unwrap();
        assert_eq!(items.len(), 1 + MAX_FINISHED);
        assert!(
            items
                .iter()
                .any(|item| item["task_id"] == long && item["status"] == "running"),
            "running task must never be evicted"
        );
        // Oldest finished tasks were evicted; newest MAX_FINISHED remain.
        assert!(!items.iter().any(|item| item["task_id"] == short_ids[0]));
        assert!(
            items
                .iter()
                .any(|item| item["task_id"] == *short_ids.last().unwrap())
        );

        tasks.clear("a");
    }

    #[test]
    fn wait_bound_defaults_and_clamps() {
        assert_eq!(wait_bound(None).unwrap(), DEFAULT_WAIT);
        assert_eq!(wait_bound(Some(&Value::Null)).unwrap(), DEFAULT_WAIT);
        assert_eq!(wait_bound(Some(&json!(0))).unwrap(), Duration::ZERO);
        assert_eq!(wait_bound(Some(&json!(1))).unwrap(), Duration::from_secs(1));
        assert_eq!(wait_bound(Some(&json!(MAX_WAIT.as_secs()))).unwrap(), MAX_WAIT);
        assert_eq!(wait_bound(Some(&json!(3600))).unwrap(), MAX_WAIT);
        assert_eq!(wait_bound(Some(&json!(u64::MAX))).unwrap(), MAX_WAIT);
        for bad in [json!(-1), json!(1.5), json!("10"), json!(true)] {
            assert!(wait_bound(Some(&bad)).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn group_wait54() {
        let tasks = memory();
        let wait = |key, seconds| {
            let tasks = tasks.clone();
            async move { manage(&tasks, "a", "wait", &json!(key), Some(json!(seconds))).await.unwrap() }
        };
        assert_eq!(wait("any", 600).await["status"], "idle");
        let first = run(&tasks, "a", LONG).await;
        let second = run(&tasks, "a", LONG).await;
        for key in ["all", "any", first.as_str().unwrap()] {
            assert_eq!(wait(key, 0).await["timed_out"], true);
            assert!(tokio::time::timeout(Duration::from_millis(15), wait(key, 60)).await.is_err());
        }
        let stop = async {
            tokio::time::sleep(Duration::from_millis(25)).await;
            manage(&tasks, "a", "kill", &second, None).await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            manage(&tasks, "a", "kill", &first, None).await.unwrap();
        };
        let (any, all, _) = tokio::join!(wait("any", 600), wait("all", 60), stop);
        assert_eq!(any["task_id"], second);
        assert_eq!(all["timed_out"], false);
        assert_eq!(all["tasks"][0]["task_id"], first);
        assert_eq!(all["tasks"][1]["task_id"], second);
        assert_eq!(wait("all", 0).await["status"], "idle");
    }

    #[tokio::test]
    async fn wait_returns_when_the_task_settles_or_when_the_bound_passes() {
        let tasks = memory();
        #[cfg(unix)]
        let quick = "echo ready; exit 3";
        #[cfg(windows)]
        let quick = "echo ready & exit /b 3";
        let id = run(&tasks, "a", quick).await;
        let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(result["status"], "exited");
        assert_eq!(result["exit_code"], 3);
        assert!(tasks.take_notice("b").is_none());
        let notice = tasks.take_notice("a").unwrap();
        assert!(notice.contains("task-1") && notice.contains("exit=3"));
        // A registry without a store has no audit to miss.
        assert!(!notice.contains("审计未写入"), "{notice}");
        assert!(tasks.take_notice("a").is_none());
        assert_eq!(result["timed_out"], false);
        assert!(result["output"].as_str().unwrap().contains("ready"));
        assert!(result["started_at"].as_u64().is_some());
        assert!(result["finished_at"].as_u64().is_some());
        assert!(result["waited_ms"].as_u64().is_some());

        // A running task outlasts the bound: the wait says so and leaves it running.
        let id = run(&tasks, "a", LONG).await;
        let started = Instant::now();
        let result = manage(&tasks, "a", "wait", &id, Some(json!(1))).await.unwrap();
        assert_eq!(result["status"], "running");
        assert_eq!(result["exit_code"], Value::Null);
        assert_eq!(result["timed_out"], true);
        assert!(started.elapsed() >= Duration::from_millis(900));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(status(&tasks, "a", &id).await["status"], "running");

        // A wait that the bound cuts short never touches the tree.
        assert!(armed(&tasks, 1));
        // The same holds for a wait that returns at once.
        assert_eq!(
            manage(&tasks, "a", "wait", &id, Some(json!(0))).await.unwrap()["status"],
            "running"
        );
        assert!(armed(&tasks, 1));

        // Killing settles the task; the wait then reports it with no exit code.
        manage(&tasks, "a", "kill", &id, None).await.unwrap();
        let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(result["status"], "killed");
        assert_eq!(result["exit_code"], Value::Null);
        assert_eq!(result["timed_out"], false);
        assert!(result["finished_at"].as_u64().is_some());

        assert!(manage(&tasks, "a", "wait", &json!("task-99"), None).await.is_err());
        for bad in [json!("5"), json!(-1), json!(1.5)] {
            assert!(manage(&tasks, "a", "wait", &id, Some(bad)).await.is_err());
        }
        tasks.clear("a");
    }

    #[tokio::test]
    async fn a_timed_out_wait_leaves_the_task_to_finish_successfully_later() {
        let tasks = memory();
        #[cfg(unix)]
        let slow = "sleep 1; echo finished; exit 0";
        #[cfg(windows)]
        let slow = "ping -n 2 127.0.0.1 >nul & echo finished & exit /b 0";
        let id = run(&tasks, "a", slow).await;
        // The bound passes while the task still runs, before it printed anything.
        let result = manage(&tasks, "a", "wait", &id, Some(json!(0))).await.unwrap();
        assert_eq!(result["status"], "running");
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["output"], "");
        assert!(result["finished_at"].is_null());
        // The wait that returned is gone and the tree is still the task's to finish:
        // it ends by itself, with its exit code and its output intact.
        assert!(armed(&tasks, 0));
        let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(result["status"], "exited");
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["timed_out"], false);
        assert!(result["output"].as_str().unwrap().contains("finished"));
        assert!(
            result["finished_at"].as_u64().unwrap() >= result["started_at"].as_u64().unwrap()
        );
        assert!(!armed(&tasks, 0));
        let listed = manage(&tasks, "a", "list", &Value::Null, None).await.unwrap();
        assert_eq!(
            listed["tasks"].as_array().unwrap().iter().map(|t| t["status"].as_str().unwrap()).collect::<Vec<_>>(),
            ["exited"]
        );
        tasks.clear("a");
    }

    #[tokio::test]
    async fn ids_are_session_scoped_and_never_reused_after_a_restart() {
        let (tasks, dir, store) = persisted("ids");
        assert_eq!(run(&tasks, "a", "true").await, "task-1");
        assert_eq!(run(&tasks, "a", "true").await, "task-2");
        // Another session numbers its own tasks.
        assert_eq!(run(&tasks, "b", "true").await, "task-1");
        // The next run finds the numbers where the last one left them.
        drop(tasks);
        let tasks = Arc::new(Tasks::persisting(&store));
        assert_eq!(run(&tasks, "a", "true").await, "task-3");
        assert_eq!(run(&tasks, "b", "true").await, "task-2");
        // So does the same run after the session was cleared.
        tasks.clear("a");
        assert_eq!(run(&tasks, "a", "true").await, "task-4");
        // One file per session, each under its own name.
        assert_eq!(files(&dir), ["a.json", "b.json"]);
        assert_eq!(read(&dir, "a")["next"], 5);
        assert_eq!(read(&dir, "b")["next"], 3);
        tasks.clear("a");
        tasks.clear("b");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn failed_reservation_prevents_execution() {
        let (tasks, dir, store) = persisted("reserve");
        let tools = Tools::new(&dir, true, true).unwrap()
            .with_sandbox(crate::sandbox::SandboxPolicy::Off);
        tasks.list("a").unwrap();
        std::fs::write(dir.join("background"), "not a directory").unwrap();
        assert!(tasks.start("a", &tools, "echo launched > marker").is_err());
        assert_eq!(tasks.list("a").unwrap(), r#"{"tasks":[]}"#);
        assert!(!dir.join("marker").exists());
        std::fs::remove_file(dir.join("background")).unwrap();
        assert_eq!(run(&tasks, "a", "echo ok").await, "task-1");
        tasks.clear("a");
        drop(tools);
        drop((tasks, store));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn second_host_cannot_interrupt_or_renumber_live_tasks() {
        let (first, dir, store) = persisted("owners");
        let second = Arc::new(Tasks::persisting(&store));
        let id = run(&first, "a", LONG).await;
        assert!(second.list("a").unwrap_err().to_string().contains("another Lyon host"));
        assert!(second.start("a", &tools(), "true").is_err());
        assert_eq!(read(&dir, "a")["tasks"][0]["status"], "running");
        assert_eq!(run(&second, "b", "true").await, "task-1");
        first.clear("a");
        assert_eq!(status(&second, "a", &id).await["status"], "killed");
        assert_eq!(run(&second, "a", "true").await, "task-2");
        second.clear("a");
        second.clear("b");
        drop((first, second, store));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn restart_reports_lost_tasks_as_interrupted_and_signals_nothing() {
        let (tasks, dir, store) = persisted("lost");
        let id = run(&tasks, "a", LONG).await;
        // The registry goes as it does when Lyon exits: the tree ends, and the record
        // written when the task started still says running.
        drop(tasks);
        assert_eq!(read(&dir, "a")["tasks"][0]["status"], "running");

        let tasks = Arc::new(Tasks::persisting(&store));
        let result = status(&tasks, "a", &id).await;
        assert_eq!(result["task_id"], "task-1");
        assert_eq!(result["status"], "interrupted");
        assert_eq!(result["exit_code"], Value::Null);
        assert_eq!(result["finished_at"], Value::Null);
        assert_eq!(result["output"], Value::Null);
        assert!(result["truncated"].is_null());
        assert!(result["started_at"].as_u64().is_some());
        assert!(result["reason"].as_str().unwrap().contains("not run again"));
        // There is no tree behind it: kill and wait report the record and touch nothing.
        assert_eq!(
            manage(&tasks, "a", "kill", &id, None).await.unwrap()["status"],
            "interrupted"
        );
        let waited = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(waited["status"], "interrupted");
        assert_eq!(waited["timed_out"], false);
        let session = tasks.sessions.lock().unwrap();
        assert!(session["a"].lock().unwrap().as_ref().unwrap().tasks[0].state.lock().unwrap().tree.is_none());
        drop(session);
        // The file now says so explicitly, and never held the command or a PID.
        let saved = read(&dir, "a");
        assert_eq!(saved["tasks"][0]["status"], "interrupted");
        let text = std::fs::read_to_string(dir.join("background/a.json")).unwrap();
        assert!(!text.contains(LONG), "{text}");
        assert!(!text.contains("pid"), "{text}");
        tasks.clear("a");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn records_never_hold_the_command_or_the_output() {
        let (tasks, dir, store) = persisted("secrets");
        #[cfg(unix)]
        let command = "echo TOKEN=abc123; sleep 30";
        #[cfg(windows)]
        let command = "echo TOKEN=abc123 & ping -n 30 127.0.0.1";
        let id = run(&tasks, "a", command).await;
        until(&tasks, &id, |v| {
            v["output"].as_str().unwrap().contains("abc123")
        })
        .await;
        manage(&tasks, "a", "kill", &id, None).await.unwrap();
        // The monitor saves once the task settled.
        timeout(Duration::from_secs(5), async {
            while read(&dir, "a")["tasks"][0]["status"] != "killed" {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let saved = read(&dir, "a");
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["next"], 2);
        let entry = saved["tasks"][0].as_object().unwrap();
        let keys: Vec<_> = entry.keys().map(String::as_str).collect();
        assert_eq!(keys, ["exit_code", "finished_at", "id", "started_at", "status"]);
        assert!(entry["finished_at"].as_u64().is_some());
        let text = std::fs::read_to_string(dir.join("background/a.json")).unwrap();
        for secret in ["abc123", "TOKEN", "sleep 30"] {
            assert!(!text.contains(secret), "{text}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode(&dir.join("background")) & 0o777, 0o700);
            assert_eq!(mode(&dir.join("background/a.json")) & 0o777, 0o600);
        }
        // Other sessions get their own file; a name that is not a plain id gets none.
        run(&tasks, "b", "true").await;
        let odd = run(&tasks, "../escape", "true").await;
        assert_eq!(odd, "task-1");
        let final_state = manage(&tasks, "../escape", "wait", &odd, None).await.unwrap();
        assert_eq!(final_state["status"], "exited");
        assert_eq!(files(&dir), ["a.json", "b.json"]);
        assert!(!dir.join("escape.json").exists());
        tasks.clear("a");
        tasks.clear("b");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn clear_leaves_killed_tasks_in_the_record() {
        let (tasks, dir, store) = persisted("clear");
        let id = run(&tasks, "a", LONG).await;
        tasks.clear("a");
        let saved = read(&dir, "a");
        assert_eq!(saved["tasks"][0]["status"], "killed");
        assert!(saved["tasks"][0]["finished_at"].as_u64().is_some());
        // Reading it back keeps it killed: a deliberate end is not a lost task.
        drop(tasks);
        let tasks = Arc::new(Tasks::persisting(&store));
        let result = status(&tasks, "a", &id).await;
        assert_eq!(result["status"], "killed");
        assert!(result["reason"].is_null());
        assert_eq!(
            manage(&tasks, "a", "list", &Value::Null, None).await.unwrap()["tasks"].as_array().unwrap().len(),
            1
        );
        tasks.clear("a");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn invalid_records_cannot_reset_or_overwrite_history() {
        let (tasks, dir, store) = persisted("foreign");
        let records = dir.join("background");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(records.join("junk.json"), "{not json").unwrap();
        std::fs::write(records.join("version.json"), r#"{"version":99,"next":7,"tasks":[]}"#).unwrap();
        std::fs::write(
            records.join("mixed.json"),
            r#"{"version":1,"next":2,"tasks":[
                {"id":"task-9","status":"exited","exit_code":null,"started_at":1,"finished_at":2},
                {"id":"task-1","status":"exited","exit_code":0,"started_at":1,"finished_at":2},
                {"id":"task-4","status":"running","exit_code":0,"started_at":1,"finished_at":9},
                {"id":"task-3","status":"exited"}
            ]}"#,
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(records.join("mixed.json"), records.join("link.json")).unwrap();
        for session in ["junk", "version", #[cfg(unix)] "link"] {
            let path = records.join(format!("{session}.json"));
            let before = std::fs::read(&path).unwrap();
            let reason = tasks.list(session).unwrap_err().to_string();
            assert!(reason.contains(&format!("background/{session}.json")));
            assert!(tasks.start(session, &tools(), "true").is_err());
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
        let listed = manage(&tasks, "mixed", "list", &Value::Null, None).await.unwrap();
        let items = listed["tasks"].as_array().unwrap();
        assert_eq!(
            items.iter().map(|t| t["task_id"].as_str().unwrap()).collect::<Vec<_>>(),
            ["task-9", "task-1", "task-4"]
        );
        assert_eq!(items[2]["status"], "interrupted");
        assert_eq!(items[2]["exit_code"], Value::Null);
        assert_eq!(items[2]["finished_at"], Value::Null);
        // Numbers move past every id the file named, dropped or not.
        assert_eq!(run(&tasks, "mixed", "true").await, "task-10");
        assert_eq!(read(&dir, "mixed")["next"], 11);
        for session in ["junk", "version", "mixed"] {
            tasks.clear(session);
        }
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The end the monitor saw is on disk once: the real exit code, the session by
    /// hash, the task by id, and nothing of the command, the output or the process.
    /// Reading the task again writes nothing more.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_exit_the_monitor_saw_is_audited_once_by_hash_with_its_real_code() {
        let (tasks, dir, store) = persisted("audit-exit");
        let id = run(&tasks, "a", "echo TOKEN=abc123; exit 7").await;
        // The wait returns only once the task settled, audit and record included.
        let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(result["status"], "exited");
        assert_eq!(result["exit_code"], 7);
        for _ in 0..3 {
            status(&tasks, "a", &id).await;
            manage(&tasks, "a", "wait", &id, None).await.unwrap();
            manage(&tasks, "a", "list", &Value::Null, None).await.unwrap();
        }
        let events = finals(&dir);
        assert_eq!(events.len(), 1, "{events:?}");
        let event = &events[0];
        assert_eq!(keys(event), FINAL_KEYS, "{event}");
        assert_eq!(event["tool"], "background_run");
        assert_eq!(event["stage"], "background_final");
        assert_eq!(event["task_id"], "task-1");
        assert_eq!(event["status"], "exited");
        assert_eq!(event["exit_code"], 7);
        assert_eq!(event["origin"], "monitor");
        assert_eq!(event["started_at"], result["started_at"]);
        assert_eq!(event["finished_at"], result["finished_at"]);
        assert!(event["time_ms"].as_u64().is_some());
        let session = event["session"].as_str().unwrap();
        assert_eq!(session, crate::engine::short_prefix_hash("a"));
        assert_eq!(session.len(), 16, "a hash, not the id");
        assert_ne!(session, "a");
        let text = audit_text(&dir);
        for secret in ["abc123", "TOKEN", "exit 7", "pid"] {
            assert!(!text.contains(secret), "{text}");
        }
        // The notice says the end whole: nothing was missing from the audit.
        let notice = tasks.take_notice("a").unwrap();
        assert!(notice.contains("exit=7") && !notice.contains("审计未写入"), "{notice}");
        tasks.clear("a");
        assert_eq!(finals(&dir).len(), 1, "a finished task cleared is not an end");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drain_waits_for_current_session_exit_record_and_audit() {
        let (tasks, dir, store) = persisted("drain");
        run(&tasks, "a", "exit 9").await;
        tasks.drain_session("a").await;
        tasks.clear("a");
        run(&tasks, "b", LONG).await;
        run(&tasks, "a", "sleep 0.1; exit 7").await;
        run(&tasks, "a", "exit 0").await;
        let done = timeout(Duration::from_secs(5), tasks.drain_session("a")).await.unwrap();
        assert_eq!(done.len(), 2);
        assert_eq!(done[0]["exit_code"], 7);
        assert_eq!(done[1]["exit_code"], 0);
        assert!(done.iter().all(|v| v["audit_written"] == true));
        assert_eq!(read(&dir, "a")["tasks"][1]["exit_code"], 7);
        let events = finals(&dir);
        assert_eq!(events.len(), 3);
        assert!(events.iter().any(|e| e["task_id"] == "task-2" && e["exit_code"] == 7));
        tasks.clear("b");
        drop((tasks, store));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kill_and_clear_racing_monitor_preserve_one_consistent_final() {
        let (tasks, dir, store) = persisted("final-race");
        for n in 1..=12 {
            let id = run(&tasks, "a", "exit 7").await;
            let other = tasks.clone();
            let kill = tokio::spawn(async move { other.status("a", true, id.as_str().unwrap()).unwrap() });
            tokio::task::yield_now().await;
            tasks.clear("a");
            let result: Value = serde_json::from_str(&kill.await.unwrap()).unwrap();
            let events = finals(&dir);
            assert_eq!(events.len(), n);
            let event = events.last().unwrap();
            let saved = &read(&dir, "a")["tasks"][n - 1];
            assert_eq!(saved["id"], event["task_id"]);
            assert_eq!(result["task_id"], event["task_id"]);
            for field in ["status", "exit_code"] {
                assert_eq!(result[field], event[field]);
                assert_eq!(saved[field], event[field]);
            }
            match event["origin"].as_str().unwrap() {
                "monitor" => assert_eq!(event["exit_code"], 7),
                "kill" | "clear" => assert_eq!(event["status"], "killed"),
                _ => panic!("{event}"),
            }
        }
        drop((tasks, store));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_and_clear_are_audited_once_as_killed_with_no_exit_code() {
        let (tasks, dir, store) = persisted("audit-kill");
        let killed = run(&tasks, "a", "sleep 30").await;
        manage(&tasks, "a", "kill", &killed, None).await.unwrap();
        assert_eq!(finals(&dir).len(), 1, "kill is durable before the monitor runs");
        let waited = manage(&tasks, "a", "wait", &killed, None).await.unwrap();
        assert_eq!(waited["status"], "killed");
        assert_eq!(finals(&dir).len(), 1);

        let cleared = run(&tasks, "a", "sleep 30").await;
        assert_eq!(cleared, "task-2");
        let state = Arc::downgrade(&tasks.sessions.lock().unwrap()["a"].lock().unwrap().as_ref().unwrap().tasks[1].state);
        tasks.clear("a");
        // The monitor outlives the registry entry and finds nobody to tell.
        timeout(Duration::from_secs(3), async {
            while state.strong_count() > 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // The next touch of the session reads the record back: a deliberate end is
        // not a loss, so recovery adds nothing either.
        assert_eq!(
            manage(&tasks, "a", "list", &Value::Null, None).await.unwrap()["tasks"][0]["status"],
            "killed"
        );
        let events = finals(&dir);
        assert_eq!(events.len(), 2, "{events:?}");
        for (event, task, origin) in [(&events[0], "task-1", "kill"), (&events[1], "task-2", "clear")] {
            assert_eq!(keys(event), FINAL_KEYS, "{event}");
            assert_eq!(event["task_id"], task);
            assert_eq!(event["status"], "killed");
            assert_eq!(event["exit_code"], Value::Null);
            assert!(event["finished_at"].as_u64().is_some());
            assert_eq!(event["origin"], origin);
            assert_eq!(event["session"], crate::engine::short_prefix_hash("a"));
        }
        assert!(!audit_text(&dir).contains("sleep 30"));
        tasks.clear("a");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A task a previous run lost is audited as `interrupted`, with nothing claimed,
    /// when this run first finds it — and never again, however it is read or killed,
    /// nor by the run after it.
    #[tokio::test]
    async fn a_task_lost_by_a_previous_run_is_audited_once_when_recovered() {
        let (tasks, dir, store) = persisted("audit-lost");
        let id = run(&tasks, "a", LONG).await;
        // The registry goes as it does when Lyon exits: the tree ends, the record
        // still says running, and nothing could be audited of an end nobody saw.
        drop(tasks);
        assert_eq!(read(&dir, "a")["tasks"][0]["status"], "running");
        assert!(finals(&dir).is_empty());

        let tasks = Arc::new(Tasks::persisting(&store));
        let result = status(&tasks, "a", &id).await;
        assert_eq!(result["status"], "interrupted");
        let events = finals(&dir);
        assert_eq!(events.len(), 1, "{events:?}");
        let event = &events[0];
        assert_eq!(keys(event), FINAL_KEYS, "{event}");
        assert_eq!(event["task_id"], "task-1");
        assert_eq!(event["status"], "interrupted");
        assert_eq!(event["exit_code"], Value::Null);
        assert_eq!(event["finished_at"], Value::Null);
        assert_eq!(event["started_at"], result["started_at"]);
        assert_eq!(event["origin"], "recovery");
        assert_eq!(event["session"], crate::engine::short_prefix_hash("a"));
        manage(&tasks, "a", "wait", &id, None).await.unwrap();
        manage(&tasks, "a", "kill", &id, None).await.unwrap();
        manage(&tasks, "a", "list", &Value::Null, None).await.unwrap();
        drop(tasks);
        let tasks = Arc::new(Tasks::persisting(&store));
        assert_eq!(status(&tasks, "a", &id).await["status"], "interrupted");
        assert_eq!(finals(&dir).len(), 1, "{:?}", finals(&dir));
        tasks.clear("a");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A session without a record (a name that is not a plain id) is audited all the
    /// same, by hash: the execution was real, and its name is nobody's to read.
    #[tokio::test]
    async fn a_session_without_a_record_is_audited_by_hash_all_the_same() {
        let (tasks, dir, store) = persisted("audit-odd");
        let session = "../escape secret-session";
        let id = run(&tasks, session, "true").await;
        let result = manage(&tasks, session, "wait", &id, None).await.unwrap();
        assert_eq!(result["status"], "exited");
        assert!(!dir.join("background").exists(), "no record for a name that is not an id");
        let events = finals(&dir);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(keys(&events[0]), FINAL_KEYS);
        assert_eq!(events[0]["session"], crate::engine::short_prefix_hash(session));
        let text = audit_text(&dir);
        assert!(!text.contains("escape") && !text.contains("secret"), "{text}");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_kill_audit_keeps_the_end_and_says_so_once() {
        let (tasks, dir, store) = persisted("audit-kill-refused");
        std::fs::write(dir.join("execution-audit"), "not a directory").unwrap();
        let id = run(&tasks, "a", "sleep 30").await;
        let killed = manage(&tasks, "a", "kill", &id, None).await.unwrap();
        assert_eq!(killed["status"], "killed", "{killed}");
        assert_eq!(killed["exit_code"], Value::Null);
        assert!(killed["finished_at"].as_u64().is_some());
        assert_eq!(killed["audit_written"], false, "{killed}");
        let notice = tasks.take_notice("a").unwrap();
        assert!(notice.contains("task-1") && notice.contains("killed"), "{notice}");
        assert!(notice.contains("审计未写入"), "{notice}");
        assert!(!notice.contains("exit="), "{notice}");
        assert!(tasks.take_notice("a").is_none());
        assert_eq!(read(&dir, "a")["tasks"][0]["status"], "killed");
        let waited = manage(&tasks, "a", "wait", &id, None).await.unwrap();
        assert_eq!(waited["status"], "killed");
        assert_eq!(waited["timed_out"], false);
        assert!(tasks.take_notice("a").is_none());
        let repeated = manage(&tasks, "a", "kill", &id, None).await.unwrap();
        assert_eq!(repeated["status"], "killed");
        assert_eq!(repeated["audit_written"], false, "{repeated}");
        assert!(tasks.take_notice("a").is_none());
        let done = tasks.drain_session("a").await;
        assert_eq!(done.len(), 1, "{done:?}");
        assert_eq!(done[0]["status"], "killed");
        assert_eq!(done[0]["audit_written"], false, "{done:?}");
        assert!(tasks.clear("a").is_empty());
        assert!(finals(&dir).is_empty(), "a refused audit was written after all");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drain_session_waits_for_running_tasks_and_hands_back_no_output() {
        let tasks = memory();
        let quick = run(&tasks, "a", "echo TOKEN=quick; exit 3").await;
        until(&tasks, &quick, |v| v["status"] != "running").await;
        let slow = run(&tasks, "a", "echo TOKEN=slow; sleep 0.4; exit 5").await;
        let drain = tasks.drain_session("a");
        tokio::pin!(drain);
        assert!(timeout(Duration::ZERO, &mut drain).await.is_err());
        let done = timeout(Duration::from_secs(5), drain).await.unwrap();
        assert_eq!(done.len(), 2, "{done:?}");
        assert_eq!(done[0]["task_id"], quick);
        assert_eq!(done[0]["status"], "exited");
        assert_eq!(done[0]["exit_code"], 3);
        assert_eq!(done[1]["task_id"], slow);
        assert_eq!(done[1]["status"], "exited");
        assert_eq!(done[1]["exit_code"], 5);
        assert!(done[1]["finished_at"].as_u64().is_some());
        assert!(done.iter().all(|end| end["audit_written"] == true), "{done:?}");
        for end in &done {
            assert!(end.get("output").is_none() && end.get("truncated").is_none(), "{end}");
        }
        let text = done.iter().map(|end| end.to_string()).collect::<String>();
        assert!(!text.contains("TOKEN"), "{text}");
        let shown = status(&tasks, "a", &slow).await;
        assert!(shown["output"].as_str().unwrap().contains("TOKEN=slow"), "{shown}");
        assert_eq!(tasks.drain_session("a").await, done);
        assert!(tasks.drain_session("nowhere").await.is_empty());
        tasks.clear("a");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unpaid_live_exit_and_kill_survive_restart_without_duplicate_audit56() {
        let (tasks, dir, store) = persisted("retry56");
        let sink = dir.join("execution-audit");
        std::fs::write(&sink, "refused").unwrap();
        let a = run(&tasks, "session", "exit 7").await;
        let b = run(&tasks, "session", LONG).await;
        manage(&tasks, "session", "kill", &b, None).await.unwrap();
        for id in [&a, &b] {
            manage(&tasks, "session", "wait", id, None).await.unwrap();
        }
        drop(tasks);
        let debt = read(&dir, "session");
        assert_eq!(debt["tasks"].as_array().unwrap().len(), 2);
        assert!(debt["tasks"].as_array().unwrap().iter().all(|t| t["audit_pending"] == true));
        for attempt in 0..4 {
            if attempt == 1 { std::fs::remove_file(&sink).unwrap(); }
            if attempt == 2 {
                // Simulate losing the final checkpoint after both commits.
                crate::platform::atomic_config(&dir.join("background/session.json"), debt.to_string().as_bytes()).unwrap();
            }
            let tasks = Arc::new(Tasks::persisting(&store));
            assert_eq!(status(&tasks, "session", &a).await["exit_code"], 7);
            assert_eq!(status(&tasks, "session", &b).await["status"], "killed");
            assert!(tasks.take_notice("session").is_none());
            if attempt == 0 { continue; }
            let events = finals(&dir);
            assert_eq!(events.len(), 2);
            assert!(events.iter().any(|e| e["task_id"] == a && e["exit_code"] == 7));
            assert!(events.iter().any(|e| e["task_id"] == b && e["status"] == "killed"));
            assert!(!read(&dir,"session").to_string().contains("audit_pending"));
        }
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_recovery_audit_is_reported_once_and_never_again() {
        let (tasks, dir, store) = persisted("audit-lost-refused");
        let id = run(&tasks, "a", LONG).await;
        drop(tasks);
        assert_eq!(read(&dir, "a")["tasks"][0]["status"], "running");
        std::fs::write(dir.join("execution-audit"), "not a directory").unwrap();

        let tasks = Arc::new(Tasks::persisting(&store));
        let result = status(&tasks, "a", &id).await;
        assert_eq!(result["status"], "interrupted", "{result}");
        assert_eq!(read(&dir, "a")["tasks"][0]["status"], "interrupted");
        let notice = tasks.take_notice("a").unwrap();
        assert!(notice.contains("task-1") && notice.contains("interrupted"), "{notice}");
        assert!(notice.contains("审计未写入"), "{notice}");
        assert!(!notice.contains("exit="), "{notice}");
        drop(tasks);

        let tasks = Arc::new(Tasks::persisting(&store));
        assert_eq!(status(&tasks, "a", &id).await["status"], "interrupted");
        assert!(tasks.take_notice("a").is_none(), "a refused recovery audit was asked for again");
        assert!(finals(&dir).is_empty());
        tasks.clear("a");
        drop((tasks, store));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A store that refuses the line neither blocks the end nor gets it later: the
    /// task settles with its exit code, the record is whole, the notice says the audit
    /// is missing, the refusal is logged by hash, and no later read writes it. Runs
    /// in a child whose XDG paths and log lie in the test directory.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_refused_audit_neither_blocks_the_final_state_nor_replays_it() {
        const NAME: &str = "engine::background::tests::a_refused_audit_neither_blocks_the_final_state_nor_replays_it";
        if let Some(dir) = std::env::var_os("LYON_TEST_BACKGROUND_AUDIT") {
            let dir = PathBuf::from(dir);
            let store = Store::open(&dir.join("sessions.db")).unwrap();
            let tasks = Arc::new(Tasks::persisting(&store));
            std::fs::write(dir.join("execution-audit"), "not a directory").unwrap();
            let id = run(&tasks, "a", "echo done; exit 0").await;
            let result = manage(&tasks, "a", "wait", &id, None).await.unwrap();
            assert_eq!(result["status"], "exited", "{result}");
            assert_eq!(result["exit_code"], 0);
            let notice = tasks.take_notice("a").unwrap();
            assert!(notice.contains("task-1") && notice.contains("exit=0"), "{notice}");
            assert!(notice.contains("审计未写入"), "{notice}");
            assert_eq!(read(&dir, "a")["tasks"][0]["status"], "exited");
            assert_eq!(read(&dir, "a")["tasks"][0]["exit_code"], 0);
            let id2 = run(&tasks, "a", "sleep 30").await;
            let killed = manage(&tasks, "a", "kill", &id2, None).await.unwrap();
            assert_eq!(killed["audit_written"], false);
            manage(&tasks, "a", "wait", &id2, None).await.unwrap();
            assert!(tasks.take_notice("a").unwrap().contains("审计未写入"));
            assert!(tasks.take_notice("a").is_none());
            let repeated = manage(&tasks, "a", "kill", &id2, None).await.unwrap();
            assert_eq!(repeated["audit_written"], false);
            run(&tasks, "clear", LONG).await;
            assert!(tasks.clear("clear")[0].contains("审计未写入"));
            let lost = Arc::new(Tasks::persisting(&store));
            run(&lost, "lost", LONG).await;
            drop(lost);
            tasks.list("lost").unwrap();
            assert!(tasks.take_notice("lost").unwrap().contains("审计未写入"));
            // The sink would work again; nothing comes late.
            std::fs::remove_file(dir.join("execution-audit")).unwrap();
            for _ in 0..3 {
                status(&tasks, "a", &id).await;
                manage(&tasks, "a", "wait", &id, None).await.unwrap();
                manage(&tasks, "a", "list", &Value::Null, None).await.unwrap();
            }
            tasks.clear("a");
            drop(tasks);
            assert!(!dir.join("execution-audit").exists(), "a refused audit was replayed");
            let log = std::fs::read_to_string(std::env::var("LYON_LOG_FILE").unwrap()).unwrap();
            assert!(log.contains("background.audit_failed"), "{log}");
            assert!(log.contains(&crate::engine::short_prefix_hash("a")), "{log}");
            assert!(!log.contains("\"session\":\"a\""), "{log}");
            let refused: Vec<&str> = log.lines().filter(|line| line.contains("background.audit_failed")).collect();
            assert_eq!(refused.len(), 4, "{log}");
            for origin in ["monitor", "kill", "clear", "recovery"] {
                let field = format!("\"origin\":\"{origin}\"");
                assert_eq!(refused.iter().filter(|line| line.contains(&field)).count(), 1, "{origin}: {refused:?}");
            }
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "lyon-background-audit-refused-{}-{}",
            std::process::id(),
            crate::log::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("LYON_TEST_BACKGROUND_AUDIT", &dir)
            .env("XDG_DATA_HOME", dir.join("xdg-data"))
            .env("XDG_CONFIG_HOME", dir.join("xdg-config"))
            .env("XDG_STATE_HOME", dir.join("xdg-state"))
            .env("HOME", dir.join("home"))
            .env("LYON_LOG_FILE", dir.join("xdg-data/lyon-rust/logs/lyon.jsonl"))
            .current_dir(&dir)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A poisoned task state must still have its guard taken and its real process tree
    /// killed when the task drops during unwind. The old double panic aborts, so this
    /// runs inside a child test process.
    #[cfg(unix)]
    #[tokio::test]
    async fn fs_p2_g3_c04_background_poisoned_drop_cleans_up_process_in_child() {
        const NAME: &str =
            "engine::background::tests::fs_p2_g3_c04_background_poisoned_drop_cleans_up_process_in_child";
        if std::env::var_os("LYON_TEST_FS_P2_G3_C04_BACKGROUND").is_some() {
            let tasks = memory();
            run(&tasks, "a", PID_COMMAND).await;
            let pid = rustix::process::Pid::from_raw(ready_pid(Path::new("pid")).await).unwrap();
            assert!(
                rustix::process::test_kill_process(pid).is_ok(),
                "the background process did not start"
            );
            let state = tasks.sessions.lock().unwrap()["a"].lock().unwrap().as_ref().unwrap().tasks[0].state.clone();
            let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _state = state.lock().unwrap();
                panic!("poison background task state");
            }));
            assert!(poisoned.is_err());
            assert!(state.is_poisoned());
            let unwind = std::thread::spawn(move || {
                let _tasks = tasks;
                panic!("unwind through Task::drop");
            });
            assert!(unwind.join().is_err());
            timeout(Duration::from_secs(3), async {
                while rustix::process::test_kill_process(pid).is_ok() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the process survived a poisoned Task::drop");
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "lyon-background-poison-drop-{}-{}",
            std::process::id(),
            crate::log::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("LYON_TEST_FS_P2_G3_C04_BACKGROUND", "1")
            .current_dir(&dir)
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "poisoned background drop aborted or failed in child: {stderr}"
        );
        assert!(
            stdout.contains(&format!("test {NAME} ... ok")) && stdout.contains("1 passed"),
            "the child test did not run exactly once; stdout: {stdout}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fs_p2_g3_c04_background_normal_drop_cleans_up_process() {
        let dir = std::env::temp_dir().join(format!(
            "lyon-background-normal-drop-{}-{}",
            std::process::id(),
            crate::log::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let tools = Tools::new(&dir, false, true).unwrap();
        let tasks = memory();
        tasks.start("a", &tools, PID_COMMAND).unwrap();
        let pid =
            rustix::process::Pid::from_raw(ready_pid(&dir.join("pid")).await).unwrap();
        assert!(rustix::process::test_kill_process(pid).is_ok());
        drop(tasks);
        timeout(Duration::from_secs(3), async {
            while rustix::process::test_kill_process(pid).is_ok() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the process survived a normal Task::drop");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
