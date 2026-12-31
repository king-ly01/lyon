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
/// How long the pipes may stay open past the child's exit, held by a grandchild that
/// inherited them, before the task settles without them (Go's `WaitDelay`).
const DRAIN_DEADLINE: Duration = Duration::from_secs(2);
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

pub(crate) struct Tasks {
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

pub(crate) struct State {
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
    pub(crate) fn persisting(store: &Store) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            dir: Some(store.directory().join("background")),
            store: Some(store.clone()),
        }
    }

    pub(crate) fn clear(&self, session: &str) -> Vec<String> {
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

    pub(crate) async fn drain_session(&self, session: &str) -> Vec<Value> {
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

    pub(crate) async fn call(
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
            if args.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "command" | "timeout_secs" | "sandbox_permissions" | "justification" | "cwd"
                )
            }) {
                return Err("invalid background tool arguments".into());
            }
            let cwd = text("cwd");
            let timeout = args.get("timeout_secs").and_then(Value::as_u64);
            return self.start(session, tools, text("command").ok_or("missing command")?, cwd, timeout);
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

    fn start(
        self: &Arc<Self>,
        session: &str,
        tools: &Tools,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<u64>,
    ) -> Result<String> {
        let command = match cwd {
            Some(cwd) => format!("{}{}", cd_prefix(tools, cwd)?, command),
            None => command.to_owned(),
        };
        let command = command.as_str();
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
        drop(guard);
        if let Some(seconds) = timeout {
            let this = Arc::clone(self);
            let (session, task_id) = (session.to_owned(), id.clone());
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(seconds.max(1))).await;
                let _ = this.status(&session, true, &task_id);
            });
        }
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
            let state = lock(state);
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

    pub(crate) fn take_notice(&self, key: &str) -> Option<String> {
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
            // Go's `WaitDelay`: both pipes are read for as long as the child runs, and
            // once it has exited they get DRAIN_DEADLINE to reach EOF, so a grandchild
            // that inherited the write end cannot hold the task open.
            let mut stdout = spawn_drain(stdout, &state);
            let mut stderr = spawn_drain(stderr, &state);
            let exit = child.wait().await;
            let drained = tokio::time::timeout(DRAIN_DEADLINE, async { tokio::join!(&mut stdout, &mut stderr) })
                .await
                .is_ok();
            if !drained {
                stdout.abort();
                stderr.abort();
                // A cancelled reader ends before the status is final, so the output
                // never grows past the exit the record reports.
                let _ = tokio::join!(stdout, stderr);
            }
            // The terminal status, and only it, is set once every readable byte is in.
            {
                let mut state = lock(&state);
                if state.status == Status::Running {
                    state.code = exit.as_ref().ok().and_then(|status| status.code());
                    state.status = if exit.is_ok() { Status::Exited } else { Status::Failed };
                    state.finished_at = Some(crate::log::now_ms());
                }
                state.tree.take();
            }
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

/// The pipe reader as its own task, so the exit path can bound how long a
/// grandchild that inherited the write end may hold the terminal status back.
fn spawn_drain(
    pipe: impl AsyncRead + Unpin + Send + 'static,
    state: &Arc<Mutex<State>>,
) -> tokio::task::JoinHandle<()> {
    let state = state.clone();
    tokio::spawn(async move { drain(pipe, &state).await })
}

async fn drain(mut pipe: impl AsyncRead + Unpin, state: &Mutex<State>) {
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = pipe.read(&mut buf).await {
        let mut state = lock(state);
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
mod tests;

/// A background task starts in the workspace root, so an explicit `cwd` becomes an
/// absolute, quoted `cd` in front of the command.
fn cd_prefix(tools: &Tools, cwd: &str) -> Result<String> {
    let cwd = cwd.trim();
    if cwd.is_empty() || cwd.contains(['\n', '\r', '\0']) {
        return Err("invalid cwd".into());
    }
    let path = std::path::Path::new(cwd);
    let absolute = if path.is_absolute() { path.to_path_buf() } else { tools.root_path().join(path) };
    let text = absolute.to_string_lossy();
    Ok(if cfg!(windows) {
        format!("cd /d \"{}\" && ", text.replace('"', ""))
    } else {
        format!("cd '{}' && ", text.replace('\'', "'\\''"))
    })
}
