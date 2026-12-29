use super::*;
use crate::permissions::Change;
use crate::sandbox::SandboxPolicy;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

pub(super) fn ceiling() -> Change {
    Change {
        web: Some(Level::Deny),
        mcp: Some(Level::Deny),
        ..Change::default()
    }
}

pub(super) const TIMED_OUT: &str = "subagent timed out; inspect existing work before retrying";

pub(super) struct CallBudget {
    admitted: AtomicUsize,
    limit: usize,
    pub session_limit: usize,
}

impl CallBudget {
    pub(super) fn new(limit: usize, session_limit: usize) -> Arc<Self> {
        Arc::new(Self {
            admitted: AtomicUsize::new(0),
            limit,
            session_limit,
        })
    }

    pub(super) fn exhausted(&self, pending: usize) -> bool {
        self.used() + pending >= self.limit
    }

    pub(super) fn admit(&self, count: usize) {
        self.admitted.fetch_add(count, AtomicOrdering::Relaxed);
    }

    pub(super) fn used(&self) -> usize {
        self.admitted.load(AtomicOrdering::Relaxed)
    }
}

#[derive(Default)]
pub(super) struct Options {
    pub agent: Option<String>,
    pub permissions: Option<Change>,
    pub max_tool_calls: Option<usize>,
    pub max_verify_rounds: u8,
    pub checks: Vec<assertions::Check>,
    pub paths: Vec<String>,
    /// Orchestrate metadata the child call carries: the role names the task in its
    /// identity, the workspace scopes the child's tools to a subdirectory of the parent.
    pub role: Option<String>,
    pub workspace: Option<String>,
}

impl Options {
    pub(super) fn parse(args: &mut Value) -> Result<Self> {
        let Some(object) = args.as_object_mut() else {
            return Err("invalid delegation arguments".into());
        };
        let mut options = Self::default();
        match object.remove("agent") {
            None => (),
            Some(Value::String(name)) if crate::agents::valid_name(&name) => {
                options.agent = Some(name);
            }
            Some(_) => return Err("delegate agent must be a custom agent's name".into()),
        }
        match object.remove("permissions") {
            None => (),
            Some(value) => options.permissions = Some(strict_change(&value)?),
        }
        match object.remove("role") {
            None => (),
            Some(Value::String(name)) if crate::agents::valid_name(&name) => {
                options.role = Some(name);
            }
            Some(_) => return Err("delegate role must be an agent role's name".into()),
        }
        match object.remove("workspace") {
            None => (),
            Some(Value::String(path)) => options.workspace = Some(path),
            Some(_) => return Err("delegate workspace must be a relative directory".into()),
        }
        match object.remove("max_tool_calls") {
            None => (),
            Some(value) => {
                options.max_tool_calls = Some(
                    value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| (1..=256).contains(n))
                        .ok_or("delegate max_tool_calls must be 1..256")?,
                );
            }
        }
        match object.remove("max_verify_rounds") {
            None => (),
            Some(value) => {
                options.max_verify_rounds = value
                    .as_u64()
                    .filter(|n| *n <= 3)
                    .ok_or("delegate max_verify_rounds must be 0..3")?
                    as u8;
            }
        }
        match object.remove("verify") {
            None => (),
            Some(value) => {
                let mut paths = BTreeSet::new();
                for check in value.as_array().into_iter().flatten() {
                    if let Some(path) = check["path"].as_str() {
                        paths.insert(path.to_owned());
                    }
                }
                options.paths = paths.into_iter().collect();
                options.checks = assertions::parse(&value)?;
            }
        }
        Ok(options)
    }

    pub(super) fn is_custom(&self) -> bool {
        self.agent.is_some()
            || self.permissions.is_some()
            || self.max_tool_calls.is_some()
            || self.max_verify_rounds > 0
            || self.has_checks()
            || self.workspace.is_some()
    }

    pub(super) fn has_checks(&self) -> bool {
        !self.checks.is_empty()
    }

    pub(super) fn tool_budget(&self, session: usize, agent: Option<usize>) -> usize {
        [
            session,
            agent.unwrap_or(usize::MAX),
            self.max_tool_calls.unwrap_or(usize::MAX),
        ]
        .into_iter()
        .min()
        .unwrap_or(1)
        .max(1)
    }
}

fn strict_change(value: &Value) -> Result<Change> {
    let object = value
        .as_object()
        .ok_or("delegate permissions must be an object")?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "mode" | "sandbox" | "read" | "write" | "shell"
        )
    }) {
        return Err(
            "delegate permissions may only name mode, sandbox, read, write and shell".into(),
        );
    }
    if object.values().any(|value| !value.is_string()) {
        return Err("delegate permissions values must be strings".into());
    }
    Change::parse(value.clone())
}

pub(super) fn cap(
    base: Permissions,
    agent: Option<&Change>,
    call: Option<&Change>,
    writable: bool,
    explicit_shell: bool,
) -> Result<Permissions> {
    let mut cap = base.cap(&ceiling());
    if let Some(change) = agent {
        cap = cap.cap(change);
    }
    if let Some(change) = call {
        cap = cap.cap(change);
    }
    if writable {
        if cap.write == Level::Deny {
            return Err(
                "writable delegation requires write permission: the agent or the call denies write"
                    .into(),
            );
        }
        if cap.effective_sandbox() == SandboxPolicy::ReadOnly {
            return Err("writable delegation requires write permission: a read-only sandbox cannot be written".into());
        }
    } else {
        cap.write = Level::Deny;
        if !explicit_shell {
            cap.shell = Level::Deny;
        }
    }
    if explicit_shell {
        // A requested shell is never quietly downgraded: a plan or a denying parent
        // refuses the call instead of launching a child without it, writable or not.
        if cap.mode == Mode::Plan {
            return Err(SHELL_IN_PLAN.into());
        }
        if cap.shell == Level::Deny {
            return Err(SHELL_DENIED.into());
        }
    }
    Ok(cap)
}

/// Whether the call or the chosen agent asked for a shell in so many words.
pub(super) fn shell_requested(agent: Option<&Change>, call: Option<&Change>) -> bool {
    let requested = |change: Option<&Change>| change.is_some_and(|c| c.shell == Some(Level::Allow));
    requested(call) || requested(agent)
}

pub(super) const SHELL_IN_PLAN: &str =
    "shell delegation requires shell permission: plan mode forbids a shell for a child";
pub(super) const SHELL_DENIED: &str =
    "shell delegation requires shell permission: the parent or the agent denies shell";
pub(super) const DETACHED_WRITE: &str =
    "writable delegation requires explicit write permission; a detached child cannot prompt";
pub(super) const DETACHED_SHELL: &str =
    "shell delegation requires explicit shell permission; a detached child cannot prompt";
pub(super) const SESSION_SHELL: &str =
    "shell delegation requires shell permission: the session was started without --allow-shell";
pub(super) const SANDBOX_UNAVAILABLE: &str =
    "shell delegation requires a read-only sandbox for the child's shell; none is available on this host";

/// A refusal of the call itself (policy, plan, missing session capability), as opposed to a
/// child that ran and failed. Every task of an orchestration hits it identically, so the
/// whole call is refused rather than reported as a batch of failed rows.
pub(super) fn policy_error(error: &str) -> bool {
    [
        SHELL_IN_PLAN,
        SHELL_DENIED,
        DETACHED_WRITE,
        DETACHED_SHELL,
        SESSION_SHELL,
        SANDBOX_UNAVAILABLE,
        "writable delegation requires write permission",
    ]
    .iter()
    .any(|known| error.starts_with(known))
}

/// One child's terminal outcome, keyed by what the child was asked to do rather than by
/// the whole batch, so a later retry of only that task can resolve it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct TaskOutcome {
    pub key: String,
    pub ok: bool,
}

/// What `delegate`/`orchestrate` hand back: the model-facing text plus the structural
/// per-task outcomes for the parent's failure tracking.
#[derive(Clone, Debug)]
pub(super) struct Batch {
    pub text: String,
    pub tasks: Vec<TaskOutcome>,
}

impl Batch {
    pub fn ok(&self) -> bool {
        self.tasks.iter().all(|task| task.ok)
    }
}

/// The call fields that make a task what it is: its prompt (added by `task_key`), the
/// capability it runs with, what it is verified against and where. Timing, batch layout,
/// the tool that launched it and the other tasks in the batch do not.
pub(super) const IDENTITY_FIELDS: [&str; 7] = [
    "writable",
    "agent",
    "role",
    "permissions",
    "verify",
    "max_verify_rounds",
    "workspace",
];

/// Canonical identity of one task under its call options; the batch shape and the other
/// tasks are left out on purpose so a focused retry resolves the original failure. The
/// same task delegated through `delegate` or `orchestrate`, in the original call or in a
/// retry, gets the same key, so a later success clears the earlier failure.
pub(super) fn task_key(call: &Value, task: &Value) -> String {
    let options = identity_options(call, None);
    canonicalize_value(json!({"options": options, "task": task})).to_string()
}

/// Restricts `call` to the identity fields, filling in the one orchestrate adds outside the
/// call (the child's workspace) so both tools agree on the same shape.
pub(super) fn identity_options(call: &Value, workspace: Option<&str>) -> Value {
    let mut options = serde_json::Map::new();
    for field in IDENTITY_FIELDS {
        options.insert(field.to_owned(), call.get(field).cloned().unwrap_or(Value::Null));
    }
    if let Some(workspace) = workspace {
        options.insert("workspace".to_owned(), json!(workspace));
    }
    Value::Object(options)
}

/// One orchestrate task as the `delegate` call that runs it. This is also the task's
/// identity: the role is part of it whether built-in or installed, so two roles never
/// share a key, and only non-default capabilities count (`writable: false`, the parent
/// workspace and the model do not). `orchestrate` launches through it and a refused call
/// records through it, so a failure and its retry always agree.
pub(super) fn orchestrate_task_call(task: &Value, write: bool) -> Result<Value> {
    let mut call = json!({ "tasks": [task["prompt"]] });
    if let Some(role) = task["role"].as_str() {
        if !crate::agents::valid_name(role) {
            return Err("orchestrate role must be an agent role's name".into());
        }
        call["role"] = json!(role);
        if !built_in_role(role) {
            call["agent"] = json!(role);
        }
    }
    for field in ["permissions", "workspace"] {
        if let Some(value) = task.get(field).filter(|value| !value.is_null())
            && !(field == "workspace" && value == ".")
        {
            call[field] = value.clone();
        }
    }
    match task.get("writable").filter(|value| !value.is_null()) {
        None | Some(Value::Bool(false)) => (),
        Some(Value::Bool(true)) if write => call["writable"] = json!(true),
        Some(_) => return Err("writable delegation requires write permission".into()),
    }
    Ok(call)
}

/// Per-task identities for a call refused before any child could report: the parent's
/// unresolved set then holds exactly the tasks a focused retry has to resolve.
pub(super) fn refused_tasks(name: &str, args: &str) -> Vec<TaskOutcome> {
    let Ok(mut call) = serde_json::from_str::<Value>(args) else {
        return vec![];
    };
    let Some(tasks) = call.get_mut("tasks").and_then(Value::as_array_mut) else {
        return vec![];
    };
    let tasks = std::mem::take(tasks);
    // A task refused for lack of write has the identity it would run under once write is
    // granted, so that retry settles it.
    let write = true;
    tasks
        .iter()
        .filter_map(|task| match (name, task) {
            ("orchestrate", Value::Object(_)) => orchestrate_task_call(task, write).ok(),
            (_, Value::String(prompt)) => Some(json!({ "tasks": [prompt] })),
            _ => None,
        })
        .map(|task_call| {
            let prompt = task_call["tasks"][0].clone();
            let mut options = identity_options(&call, None);
            for (field, value) in identity_options(&task_call, None).as_object().into_iter().flatten() {
                if !value.is_null() {
                    options[field] = value.clone();
                }
            }
            TaskOutcome { key: task_key(&options, &prompt), ok: false }
        })
        .collect()
}

pub(super) fn built_in_role(role: &str) -> bool {
    matches!(
        role,
        "core" | "explore" | "audit" | "reviewer" | "researcher" | "planner" | "tester" | "writer" | "coder"
    )
}

/// A `delegate`/`orchestrate` call that hands write to a child; the dispatcher approves
/// it as the write class, and that single approval covers the children it launches.
pub(super) fn requests_write(args: &str) -> bool {
    let call = Call::parse(args);
    call.args["writable"] == true
        || call.args["tasks"].as_array().is_some_and(|tasks| tasks.iter().any(|t| t["writable"] == true))
}

#[derive(Clone)]
pub(super) struct Verified {
    pub passed: bool,
    pub report: Value,
}

pub(super) enum Verdict {
    Report(Value),
    Unverified(String),
}

impl Verdict {
    pub(super) fn verified(self, options: &Options) -> Verified {
        match self {
            Self::Report(report) => Verified {
                passed: report["passed"] == true,
                report,
            },
            Self::Unverified(reason) => Verified {
                passed: false,
                report: unverified_report(options, &reason),
            },
        }
    }
}

fn unverified_report(options: &Options, reason: &str) -> Value {
    let results: Vec<Value> = options
        .checks
        .iter()
        .map(|check| {
            let mut result =
                json!({"kind": check.kind(), "passed": false, "detail": "not evaluated"});
            if let Some(path) = check.path() {
                result["path"] = json!(path);
            }
            result
        })
        .collect();
    json!({
        "process": {"status": null, "exit_code": null, "exited_ok": false},
        "business_verified": false,
        "passed": false,
        "provenance_verified": false,
        "results": results,
        "reason": reason,
    })
}

#[derive(Default)]
pub(super) struct Outcome {
    pub error: Option<String>,
    pub verified: Option<Verified>,
    pub rounds: u8,
    pub timed_out: bool,
    /// The worker was stopped by a targeted `cancel_agent`, whatever text the
    /// error carries after the marker.
    pub cancelled: bool,
}

impl Outcome {
    pub(super) fn mark_unevaluated(&mut self, options: &Options) {
        if options.has_checks() && self.verified.is_none() {
            self.verified = Some(Verdict::Unverified("not evaluated".into()).verified(options));
        }
    }

    pub(super) fn status(&self) -> &'static str {
        if self.cancelled {
            "cancelled"
        } else if self.timed_out {
            "timed_out"
        } else if self.error.is_some() {
            "failed"
        } else if self
            .verified
            .as_ref()
            .is_some_and(|verified| verified.passed)
        {
            "verified"
        } else if self.verified.is_some() {
            "verification_failed"
        } else {
            "completed"
        }
    }

    pub(super) fn passed(&self) -> Option<bool> {
        self.verified
            .as_ref()
            .map(|verified| verified.passed && self.error.is_none() && !self.timed_out && !self.cancelled)
    }

    pub(super) fn entry(&self, result: Option<String>) -> Value {
        let verified = self.verified.as_ref();
        let passed = self.passed().unwrap_or(false);
        let mut entry = json!({
            "verification": if passed { "PASS" } else { "FAIL" },
            "verify_passed": passed,
            "verify_rounds": self.rounds,
            "business_verified": verified.map(|verified| verified.report["business_verified"] == true),
            "results": verified.map(|verified| verified.report["results"].clone()),
            "result": result,
            "error": self.error,
            "cancelled": self.cancelled,
        });
        if let Some(reason) = verified.and_then(|verified| verified.report["reason"].as_str()) {
            entry["reason"] = json!(reason);
        }
        entry
    }
}

pub(super) fn repair_prompt(report: &Value, key: Option<&str>) -> String {
    let mut text = String::from(
        "[lyon verification] The acceptance checks on your task did not pass. Fix the work in your own workspace, then report again. The same time limit and tool budget apply; you cannot delegate.\nFailed checks:\n",
    );
    for result in report["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|result| result["passed"] != true)
    {
        let kind = result["kind"].as_str().unwrap_or("check");
        let path = result["path"]
            .as_str()
            .map(|path| format!(" {path}"))
            .unwrap_or_default();
        let detail = result["detail"].as_str().unwrap_or("not passed");
        text.push_str(&format!("- {kind}{path}: {detail}\n"));
    }
    crate::progress::redact(&clip(&text, 4096), key)
}

pub(super) fn verify_paths(call: &Call) -> Vec<String> {
    let mut paths = BTreeSet::new();
    if let Some(path) = call.text("path") {
        paths.insert(path.to_owned());
    }
    for check in call.args["checks"].as_array().into_iter().flatten() {
        if let Some(path) = check["path"].as_str() {
            paths.insert(path.to_owned());
        }
    }
    paths.into_iter().collect()
}

pub(super) fn has_checks(call: &Call) -> bool {
    call.args.get("checks").is_some()
}

pub(super) async fn authorize_paths(
    engine: &Engine,
    session: &str,
    paths: &[String],
) -> std::result::Result<(), (String, Result<Permit>)> {
    for path in paths {
        let args = json!({"path": path}).to_string();
        let permit = engine
            .authorize_call(session, "read_file", &args, None, SandboxChoice::None, None)
            .await;
        if !matches!(permit, Ok(Permit::Normal(_))) {
            return Err((path.clone(), permit));
        }
    }
    Ok(())
}

pub(super) fn refusal_reason(path: &str, permit: &Result<Permit>) -> String {
    match permit {
        Ok(_) => format!("read permission denied for {path}"),
        Err(_) => format!("read permission for {path} could not be verified"),
    }
}

pub(super) fn kind_counts(checks: &Value) -> Value {
    let mut counts = BTreeMap::<String, usize>::new();
    for check in checks.as_array().into_iter().flatten() {
        *counts
            .entry(check["kind"].as_str().unwrap_or("unknown").to_owned())
            .or_insert(0) += 1;
    }
    json!(counts)
}

pub(super) fn verify_audit(
    session: Option<&str>,
    task: &str,
    checks: &Value,
    report: &Value,
) -> Value {
    json!({
        "time_ms": crate::log::now_ms(),
        "attempt": next_attempt(),
        "stage": "verify",
        "tool": "manage_task",
        "session": session.map(short_prefix_hash),
        "task_id": task,
        "kinds": kind_counts(checks),
        "business_verified": report["business_verified"],
        "passed": report["passed"],
    })
}

pub(super) async fn round(
    engine: &Engine,
    messages: &mut Vec<Value>,
    tx: &Events,
    track: Option<&str>,
    deadline: tokio::time::Instant,
) -> std::result::Result<Result<()>, &'static str> {
    let (sink, rx) = mpsc::channel(16);
    // Keep the nested turn out of the parent's already-deep polling stack.
    let snapshot = engine.request_snapshot();
    let work = Box::pin(engine.run_messages(messages, &sink, None, Some(tx), track, snapshot));
    deliver(engine, work, rx, tx, deadline).await
}

/// Drives the child's run `work` and forwards the progress it queues: its text to the
/// agent display and its retries to `tx`. The child's other events stay private.
async fn deliver(
    engine: &Engine,
    work: impl std::future::Future<Output = Result<()>>,
    mut rx: mpsc::Receiver<Event>,
    tx: &Events,
    deadline: tokio::time::Instant,
) -> std::result::Result<Result<()>, &'static str> {
    tokio::pin!(work);
    let deadline = tokio::time::sleep_until(deadline);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return Err(TIMED_OUT),
            result = &mut work => {
                // The child has stopped, so nothing more will be queued: the events it left
                // behind are its last progress and are delivered before the result.
                while let Ok(event) = rx.try_recv() {
                    forward(engine, tx, event);
                }
                return Ok(result);
            }
            Some(event) = rx.recv() => forward(engine, tx, event),
        }
    }
}

fn forward(engine: &Engine, tx: &Events, event: Event) {
    if let Event::Delta(delta) = &event {
        engine.agent_delta(delta);
    }
    if let Event::Retry { .. } = event {
        let _ = tx.try_send(event);
    }
}

pub(super) async fn evaluate(
    engine: &Engine,
    options: &Options,
    deadline: tokio::time::Instant,
) -> std::result::Result<Verdict, &'static str> {
    if let Err((path, permit)) = authorize_paths(engine, "", &options.paths).await {
        return Ok(Verdict::Unverified(refusal_reason(&path, &permit)));
    }
    let Some(tools) = engine.tools.as_ref() else {
        return Ok(Verdict::Unverified("no workspace to read".into()));
    };
    let process = json!({"status": null, "exit_code": null});
    match tokio::time::timeout_at(
        deadline,
        assertions::evaluate(tools, &options.checks, &process),
    )
    .await
    {
        Ok(Ok(report)) => Ok(Verdict::Report(report)),
        Ok(Err(error)) => Ok(Verdict::Unverified(error.to_string())),
        Err(_) => Err(TIMED_OUT),
    }
}

/// The mailbox half of `manage_task` (AGY-GAP-07), shared by the parent's definition and
/// the delegated child's: the same action names and properties in both, so a child reads
/// the contract the parent advertises.
fn mailbox_properties() -> Value {
    json!({
        "to": {"type":"string","description":"The peer addressed by send_message: `parent`, or a subagent run id such as `sub-2` as read_messages lists under peers."},
        "body": {"type":"string","description":"The message, 1..=65536 bytes."},
        "message_id": {"type":"string","description":"Optional id of your choosing (1..=128 printable ASCII) that deduplicates a retried send_message."},
        "at_ms": {"type":"integer","minimum":0,"description":"schedule_wakeup: epoch milliseconds to fire at."},
        "delay_ms": {"type":"integer","minimum":0,"description":"schedule_wakeup: alternative to at_ms; fire this long from now."},
        "every_ms": {"type":"integer","minimum":1000,"description":"schedule_wakeup: re-arm this often after firing instead of firing once."},
        "reason": {"type":"string","description":"schedule_wakeup: a short reminder returned with the wakeup."},
        "wakeup_id": {"type":"string","description":"cancel_wakeup: the id schedule_wakeup returned; omit to cancel all of your wakeups."}
    })
}

fn mailbox_actions() -> Vec<Value> {
    vec![
        json!({"type":"string","enum":["send_message"],"description":"Leave a message for a peer of this session; retried sends with the same message_id are delivered once."}),
        json!({"type":"string","enum":["read_messages"],"description":"Take the messages addressed to you (each delivered once) and fire your own due wakeups; other peers' wakeups stay armed for them."}),
        json!({"type":"string","enum":["schedule_wakeup"],"description":"Ask to be woken at a time, once or periodically."}),
        json!({"type":"string","enum":["cancel_wakeup"],"description":"Cancel one of your wakeups by id, or all of them."}),
    ]
}

/// `action` as `oneOf` alternatives: the task actions of this definition followed by the
/// mailbox ones, so a validator sees one flat set of alternatives.
fn action_alternatives(task: &[&str]) -> Value {
    let mut options: Vec<Value> = task.iter().map(|action| json!({"type":"string","enum":[action]})).collect();
    options.extend(mailbox_actions());
    let mut action = json!({"oneOf": options});
    action["description"] = json!("The action to perform.");
    action
}

/// `properties` with the mailbox parameters merged in; the task parameters of the
/// full definition are added by the caller.
fn with_mailbox(mut properties: Value) -> Value {
    let mailbox = mailbox_properties();
    for (name, value) in mailbox.as_object().expect("an object") {
        properties[name] = value.clone();
    }
    properties
}

pub(super) fn mailbox_definition() -> Value {
    let action = action_alternatives(&[]);
    json!({"type":"function","function":{"name":"manage_task","description":"This session's peer mailbox (AGY-GAP-07): you are one peer of the session that delegated to you, and `parent` is the delegating agent. Leave a message for a peer with send_message, take what was addressed to you with read_messages (which also returns your due wakeups and the peers you may address), and schedule or cancel your own wakeups. Messages and wakeups survive a restart.","parameters":{"type":"object","properties":with_mailbox(json!({"action": action})),"required":["action"],"additionalProperties":false}}})
}

pub(super) fn manage_task_definition(full: bool) -> Value {
    let mailbox_text = " The session's peer mailbox (AGY-GAP-07): send_message (to, body, optional message_id) leaves a message for a peer; read_messages takes what was addressed to you and fires your own due wakeups; schedule_wakeup (at_ms or delay_ms, optional every_ms, reason) and cancel_wakeup (wakeup_id, or all of yours) manage your wakeups. Each subagent is a peer named by its run id (sub-N); messages and wakeups survive a restart.";
    if !full {
        let action = action_alternatives(&["subagents"]);
        let properties = with_mailbox(json!({"action": action, "task_id": {"type":"string"}}));
        return json!({"type":"function","function":{"name":"manage_task","description":format!("List this session's subagent records: id, status, limits and a retained worktree, when any. Read-only.{mailbox_text}"),"parameters":{"type":"object","properties":properties,"required":["action"],"additionalProperties":false}}});
    }
    let mut checks = assertions::schema();
    checks["description"] = json!(
        "Verify a stopped task. All checks must pass, including at least one artifact check (file_exists, file_size, non_empty, sha256, regex or json_field). exit_code, process_running and window_title are read-only signals and cannot establish business_verified alone."
    );
    let action = action_alternatives(&["list", "status", "wait", "kill", "verify", "subagents"]);
    let properties = with_mailbox(json!({
        "action": action,
        "task_id":{"type":"string"},
        "timeout_secs":{"type":"integer","minimum":0,"maximum":600},
        "path":{"type":"string"},
        "sha256":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},
        "checks":checks
    }));
    json!({"type":"function","function":{"name":"manage_task","description":format!("List, inspect, wait or kill this session's tasks; list its subagents. Prefer wait over repeated status polling: wait blocks until the task settles (30s default, up to 600s); omit task_id to wait for whichever running task finishes first, or set task_id=all to wait for all currently running tasks. Zero seconds checks immediately. Timeout does not cancel. Waiting, list and status do not consume the tool budget. For a stopped task, verify either compares path (up to 64 MiB) against an independently expected sha256, or evaluates checks on the artifacts. A match or an exit code does not prove provenance or business completion.{mailbox_text}"),"parameters":{"type":"object","properties":properties,"required":["action"],"additionalProperties":false}}})
}

pub(super) fn delegate_properties() -> Value {
    let mut verify = assertions::schema();
    verify["description"] = json!(
        "Acceptance checks evaluated on each child's workspace after it reports. exit_code checks need a real process and fail here; use manage_task verify for those. A failed evaluation goes back to the same child while max_verify_rounds allows."
    );
    json!({
        "agent": {"type":"string","description":"A custom agent by name; its instructions, permission cap, max_tool_calls and timeout_secs apply to every task, only tightening the session's own limits."},
        "permissions": {"type":"object","properties":{"mode":{"type":"string","enum":["auto","plan"]},"sandbox":{"type":"string","enum":["workspace-write","read-only","off"]},"read":{"type":"string","enum":["allow","ask","deny"]},"write":{"type":"string","enum":["allow","ask","deny"]},"shell":{"type":"string","enum":["allow","ask","deny"]}},"additionalProperties":false,"description":"Only ever tightens what the session allows the children; web and MCP stay denied."},
        "max_tool_calls": {"type":"integer","minimum":1,"maximum":256,"description":"The most tool calls one child may make, shared by its repair rounds; never above the session's or the agent's limit."},
        "max_verify_rounds": {"type":"integer","minimum":0,"maximum":3,"default":0,"description":"How many times failed checks go back to the same child for repair, within the same timeout and tool budget."},
        "verify": verify
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_leave_the_legacy_call_and_take_only_valid_values() {
        let mut value = json!({"tasks":["a"],"timeout_secs":30,"writable":false,"agent":"maker",
            "permissions":{"read":"allow","shell":"deny"},"max_tool_calls":8,"max_verify_rounds":2,
            "verify":[{"kind":"non_empty","path":"artifact"}]});
        let options = Options::parse(&mut value).unwrap();
        assert!(options.is_custom() && options.has_checks());
        assert_eq!(options.agent.as_deref(), Some("maker"));
        assert_eq!(
            options.permissions,
            Some(Change {
                read: Some(Level::Allow),
                shell: Some(Level::Deny),
                ..Change::default()
            })
        );
        assert_eq!(options.max_tool_calls, Some(8));
        assert_eq!(options.max_verify_rounds, 2);
        assert_eq!(options.checks.len(), 1);
        assert_eq!(options.paths, ["artifact"]);
        assert_eq!(
            value,
            json!({"tasks":["a"],"timeout_secs":30,"writable":false})
        );
        let mut legacy = json!({"tasks":["a"]});
        assert!(!Options::parse(&mut legacy).unwrap().is_custom());
        for (key, bad) in [
            ("agent", json!("not a name!")),
            ("agent", json!(7)),
            ("permissions", json!({"web":"allow"})),
            ("permissions", json!({"read":"sometimes"})),
            ("permissions", json!({"read":null})),
            ("permissions", json!("read")),
            ("max_tool_calls", json!(0)),
            ("max_tool_calls", json!(257)),
            ("max_tool_calls", json!("8")),
            ("max_verify_rounds", json!(4)),
            ("max_verify_rounds", json!(-1)),
            ("verify", json!({"kind":"non_empty"})),
            ("verify", json!([])),
        ] {
            let mut value = json!({"tasks":["a"]});
            value[key] = bad.clone();
            assert!(Options::parse(&mut value).is_err(), "{key}: {bad}");
        }
        let mut explicit = json!({"tasks":["a"],"max_verify_rounds":0,"agent":null,"verify":null});
        assert!(Options::parse(&mut explicit).is_err());
    }

    #[test]
    fn tool_budget_is_the_smallest_limit_and_at_least_one() {
        let mut value = json!({"tasks":["a"],"max_tool_calls":8});
        let options = Options::parse(&mut value).unwrap();
        assert_eq!(options.tool_budget(256, Some(1)), 1);
        assert_eq!(options.tool_budget(4, Some(16)), 4);
        assert_eq!(options.tool_budget(256, None), 8);
        let options = Options::default();
        assert_eq!(options.tool_budget(32, None), 32);
        assert_eq!(options.tool_budget(32, Some(64)), 32);
        assert_eq!(options.tool_budget(0, None), 1);
    }

    #[test]
    fn cap_only_tightens_and_a_writable_child_needs_write() {
        let base = Permissions::default();
        let readonly = cap(base, None, None, false, false).unwrap();
        assert_eq!(
            readonly,
            Permissions {
                write: Level::Deny,
                shell: Level::Deny,
                web: Level::Deny,
                mcp: Level::Deny,
                ..base
            }
        );
        let stricter = strict_change(&json!({"read":"ask","mode":"plan"})).unwrap();
        let capped = cap(
            base,
            Some(&strict_change(&json!({"write":"allow"})).unwrap()),
            Some(&stricter),
            false,
            false,
        )
        .unwrap();
        assert_eq!(capped.read, Level::Ask);
        assert_eq!(capped.mode, Mode::Plan);
        assert_eq!(
            capped.write,
            Level::Deny,
            "a read-only child never writes, whatever the overlay says"
        );
        let lifted = strict_change(&json!({"shell":"allow","read":"allow"})).unwrap();
        let writable = cap(base, None, Some(&lifted), true, false).unwrap();
        assert_eq!(writable.shell, Level::Ask);
        assert_eq!(writable.write, Level::Ask, "Ask is never promoted");
        assert_eq!(writable.web, Level::Deny);
        let denied = strict_change(&json!({"write":"deny"})).unwrap();
        assert!(cap(base, None, Some(&denied), true, false).is_err());
        assert!(
            cap(base, Some(&denied), None, true, false).is_err(),
            "an agent's cap refuses a writable run too"
        );
        let sandboxed = strict_change(&json!({"sandbox":"read-only"})).unwrap();
        assert!(cap(base, None, Some(&sandboxed), true, false).is_err());
        assert!(cap(base, None, Some(&sandboxed), false, false).is_ok());
        let asking = Permissions {
            write: Level::Ask,
            ..base
        };
        let writable = cap(asking, None, None, true, false).unwrap();
        assert_eq!(writable.write, Level::Ask);
        assert_eq!(
            cap(
                asking,
                None,
                Some(&strict_change(&json!({"write":"ask"})).unwrap()),
                true, false)
            .unwrap()
            .write,
            Level::Ask
        );
        assert_eq!(
            cap(
                asking,
                Some(&strict_change(&json!({"write":"deny"})).unwrap()),
                None,
                true, false)
            .unwrap_err()
            .to_string(),
            "writable delegation requires write permission: the agent or the call denies write"
        );
        assert!(
            cap(
                Permissions {
                    read: Level::Deny,
                    ..base
                },
                None,
                None,
                true, false)
            .unwrap()
            .read
                == Level::Deny
        );
    }

    #[test]
    fn a_requested_shell_is_kept_for_a_read_only_child_or_refused_up_front() {
        let base = Permissions::default();
        assert!(!shell_requested(None, None));
        let call = strict_change(&json!({"read":"allow"})).unwrap();
        assert!(!shell_requested(None, Some(&call)));
        let shell = strict_change(&json!({"shell":"allow","write":"deny"})).unwrap();
        assert!(shell_requested(None, Some(&shell)));
        assert!(shell_requested(Some(&shell), None));
        let verifier = cap(base, None, Some(&shell), false, true).unwrap();
        assert_eq!(verifier.write, Level::Deny, "a verifier never writes");
        assert_eq!(verifier.shell, Level::Ask, "the parent's Ask is kept for the prompt");
        assert_eq!(verifier.web, Level::Deny);
        assert_eq!(verifier.mcp, Level::Deny);
        let allowed = Permissions { shell: Level::Allow, ..base };
        assert_eq!(cap(allowed, None, Some(&shell), false, true).unwrap().shell, Level::Allow);
        assert_eq!(
            cap(Permissions { mode: Mode::Plan, ..base }, None, Some(&shell), false, true)
                .unwrap_err()
                .to_string(),
            SHELL_IN_PLAN
        );
        assert_eq!(
            cap(Permissions { shell: Level::Deny, ..base }, None, Some(&shell), false, true)
                .unwrap_err()
                .to_string(),
            SHELL_DENIED
        );
        assert_eq!(
            cap(base, Some(&strict_change(&json!({"shell":"deny"})).unwrap()), Some(&shell), false, true)
                .unwrap_err()
                .to_string(),
            SHELL_DENIED,
            "an agent's cap cannot be lifted by the call either"
        );
        let plain = cap(base, None, None, false, false).unwrap();
        assert!(plain.shell == Level::Deny && plain.write == Level::Deny);
        let writable = cap(Permissions { shell: Level::Allow, ..base }, None, None, true, false).unwrap();
        assert!(writable.shell == Level::Allow && writable.write == Level::Ask);
    }

    #[test]
    fn outcome_states_pass_fail_rounds_and_the_error_that_stopped_a_repair() {
        let report = json!({"business_verified":true,"passed":true,"results":[{"kind":"non_empty","path":"a","passed":true,"detail":"non-empty"}]});
        let passed = Outcome {
            error: None,
            verified: Some(Verified {
                passed: true,
                report: report.clone(),
            }),
            rounds: 2,
            timed_out: false,
            cancelled: false,
        };
        assert_eq!(passed.status(), "verified");
        assert_eq!(passed.passed(), Some(true));
        let entry = passed.entry(Some("branch: lyon-1\nworktree: /t\ndone".into()));
        assert_eq!(
            entry,
            json!({
                "verification": "PASS", "verify_passed": true, "verify_rounds": 2, "business_verified": true,
                "results": [{"kind":"non_empty","path":"a","passed":true,"detail":"non-empty"}],
                "result": "branch: lyon-1\nworktree: /t\ndone", "error": null, "cancelled": false
            })
        );
        let cancelled = Outcome {
            error: Some("cancelled; unfinished worktree: /t".into()),
            verified: Some(Verified { passed: true, report: report.clone() }),
            rounds: 1,
            timed_out: false,
            cancelled: true,
        };
        assert_eq!(cancelled.status(), "cancelled", "a targeted cancel outranks a verified pass");
        assert_eq!(cancelled.passed(), Some(false));
        let entry = cancelled.entry(None);
        assert_eq!(entry["cancelled"], true);
        assert_eq!(entry["verification"], "FAIL");

        let failed_report = json!({"business_verified":true,"passed":false,"results":[
            {"kind":"non_empty","path":"a","passed":true,"detail":"non-empty"},
            {"kind":"json_field","path":"p","passed":false,"detail":"field differed"}
        ]});
        let failed = Outcome {
            cancelled: false,
            error: None,
            verified: Some(Verified {
                passed: false,
                report: failed_report.clone(),
            }),
            rounds: 1,
            timed_out: false,
        };
        assert_eq!(failed.status(), "verification_failed");
        assert_eq!(failed.passed(), Some(false));
        let entry = failed.entry(Some("claimed".into()));
        assert_eq!(entry["verification"], "FAIL");
        assert_eq!(entry["verify_passed"], false);
        assert_eq!(entry["business_verified"], true);
        assert_eq!(entry["results"][1]["passed"], false);
        assert_eq!(entry["result"], "claimed");
        assert!(entry["error"].is_null() && entry.get("reason").is_none());

        let stopped = Outcome {
            cancelled: false,
            error: Some("incomplete: agent_tool_limit".into()),
            verified: Some(Verified {
                passed: false,
                report: failed_report,
            }),
            rounds: 1,
            timed_out: false,
        };
        assert_eq!(stopped.status(), "failed");
        let entry = stopped.entry(None);
        assert_eq!(entry["verification"], "FAIL");
        assert_eq!(entry["verify_passed"], false);
        assert!(entry["result"].is_null());
        assert_eq!(entry["error"], "incomplete: agent_tool_limit");

        let mut timed_out = Outcome {
            timed_out: true,
            error: Some("subagent timed out".into()),
            verified: None,
            ..Outcome::default()
        };
        let mut args = json!({"verify":[{"kind":"non_empty","path":"artifact"}]});
        timed_out.mark_unevaluated(&Options::parse(&mut args).unwrap());
        assert_eq!(timed_out.status(), "timed_out");
        let entry = timed_out.entry(None);
        assert_eq!(entry["verification"], "FAIL");
        assert!(
            entry["verify_passed"] == false
                && entry["business_verified"] == false
                && entry["verify_rounds"] == 0
                && entry["results"][0]["detail"] == "not evaluated"
        );
        assert_eq!(entry["error"], "subagent timed out");

        let unverified = Verdict::Unverified("read permission denied for a".into())
            .verified(&Options::default());
        assert!(!unverified.passed);
        assert_eq!(
            unverified_report(&Options::default(), "x")["results"],
            json!([])
        );
        let denied = Outcome {
            verified: Some(unverified),
            ..Outcome::default()
        };
        assert_eq!(denied.status(), "verification_failed");
        assert_eq!(denied.entry(None)["reason"], "read permission denied for a");
        let lost = Outcome {
            error: Some("broken".into()),
            ..Outcome::default()
        };
        assert_eq!(lost.status(), "failed");
        assert!(lost.passed().is_none());
        let plain = Outcome {
            ..Outcome::default()
        };
        assert_eq!(plain.status(), "completed");
        assert!(plain.passed().is_none());
    }

    #[test]
    fn unverified_report_fails_every_check_with_the_reason_alone() {
        let mut value = json!({"tasks":["a"],"verify":[{"kind":"non_empty","path":"artifact"},{"kind":"exit_code","expected":0}]});
        let options = Options::parse(&mut value).unwrap();
        let report = unverified_report(&options, "read permission denied for artifact");
        assert_eq!(report["passed"], false);
        assert_eq!(report["business_verified"], false);
        assert_eq!(report["provenance_verified"], false);
        let results = report["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0],
            json!({"kind":"non_empty","passed":false,"detail":"not evaluated","path":"artifact"})
        );
        assert!(results[1].get("path").is_none());
        assert_eq!(report["reason"], "read permission denied for artifact");
    }

    #[test]
    fn verify_paths_are_deduplicated_and_repair_prompt_names_failed_checks_only() {
        let paths = verify_paths(&Call::parse(
            r#"{"action":"verify","task_id":"task-1","path":"a","checks":[{"kind":"non_empty","path":"b"},{"kind":"file_exists","path":"a"},{"kind":"exit_code","expected":0}]}"#,
        ));
        assert_eq!(paths, ["a", "b"]);
        assert!(verify_paths(&Call::parse(r#"{"action":"verify","task_id":"task-1"}"#)).is_empty());
        assert!(has_checks(&Call::parse(
            r#"{"action":"verify","checks":[]}"#
        )));
        assert!(!has_checks(&Call::parse(
            r#"{"action":"verify","path":"a"}"#
        )));
        let report = json!({"results":[
            {"kind":"non_empty","path":"artifact","passed":false,"detail":"empty or whitespace only"},
            {"kind":"exit_code","passed":true,"detail":"exit code 0"},
            {"kind":"regex","path":"artifact","passed":false,"detail":"pattern absent"}
        ]});
        let prompt = repair_prompt(&report, None);
        assert!(prompt.starts_with("[lyon verification]"));
        assert!(prompt.contains("- non_empty artifact: empty or whitespace only\n"));
        assert!(prompt.contains("- regex artifact: pattern absent\n"));
        assert!(!prompt.contains("exit code 0"));
        let audit = verify_audit(
            Some("session"),
            "task-1",
            &report["results"],
            &json!({"business_verified":true,"passed":false}),
        );
        assert_eq!(audit["stage"], "verify");
        assert_eq!(audit["task_id"], "task-1");
        assert_eq!(audit["session"].as_str().map(str::len), Some(16));
        assert_eq!(
            audit["kinds"],
            json!({"exit_code":1,"non_empty":1,"regex":1})
        );
        assert_eq!(audit["business_verified"], true);
        assert_eq!(audit["passed"], false);
        for absent in [
            "results", "checks", "path", "pattern", "detail", "output", "stdout",
        ] {
            assert!(audit[absent].is_null(), "{absent}");
        }
        assert_eq!(kind_counts(&Value::Null), json!({}));
    }

    #[test]
    fn call_budget_counts_admissions_until_exhausted() {
        let budget = CallBudget::new(2, 10);
        assert!(budget.exhausted(2) && budget.used() == 0);
        let shared = budget.clone();
        shared.admit(1);
        assert!(budget.exhausted(1) && !budget.exhausted(0));
        budget.admit(1);
        assert!(shared.exhausted(0) && budget.used() == 2);
        let empty = CallBudget::new(0, 10);
        assert_eq!(empty.used(), 0);
        assert!(empty.exhausted(0));
    }

    #[test]
    fn definitions_keep_the_legacy_actions_and_add_the_new_ones() {
        let action_names = |def: &Value| -> Vec<String> {
            def["function"]["parameters"]["properties"]["action"]["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|v| v["enum"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_owned()))
                .collect()
        };
        let full = manage_task_definition(true);
        assert_eq!(
            action_names(&full),
            vec!["list", "status", "wait", "kill", "verify", "subagents", "send_message", "read_messages", "schedule_wakeup", "cancel_wakeup"]
        );
        assert!(full["function"]["parameters"]["properties"]["checks"].is_object());
        let listing = manage_task_definition(false);
        assert_eq!(
            action_names(&listing),
            vec!["subagents", "send_message", "read_messages", "schedule_wakeup", "cancel_wakeup"]
        );
        assert_eq!(
            action_names(&mailbox_definition()),
            vec!["send_message", "read_messages", "schedule_wakeup", "cancel_wakeup"]
        );
        assert!(
            listing["function"]["parameters"]["properties"]
                .get("path")
                .is_none()
        );
        let extra = delegate_properties();
        for key in [
            "agent",
            "permissions",
            "max_tool_calls",
            "max_verify_rounds",
            "verify",
        ] {
            assert!(extra[key].is_object(), "{key}");
        }
        assert_eq!(
            extra["permissions"]["properties"]
                .as_object()
                .unwrap()
                .len(),
            5
        );
    }

    #[tokio::test]
    async fn round_delivers_the_progress_queued_behind_a_finished_child() {
        let root = std::env::temp_dir().join(format!("lyon-delegation-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::store::Store::open(&root.join("sessions.sqlite")).unwrap();
        let engine = Engine::new(
            crate::model::Model::new("http://127.0.0.1:9/v1", None, "test").unwrap(),
            store,
            None,
            1,
        )
        .unwrap()
        .cancellable_job();
        let running = engine
            .track_agent("look around", "explore", "test")
            .unwrap();
        let mut child = engine.clone();
        child.running_id = Some(running.id);
        let (tx, mut retries) = mpsc::channel(64);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut words = 0;
        // A child that fills the queue and then finishes, and one whose stream is longer
        // than the queue: whatever it left queued is its last progress, and all of it
        // reaches the display before the result does.
        for queued in [16usize, 64] {
            let (sink, progress) = mpsc::channel(16);
            let work = async move {
                for _ in 0..queued - 4 {
                    sink.send(Event::Delta("word ".into())).await.unwrap();
                }
                for attempt in 0..4 {
                    sink.send(Event::Retry {
                        attempt,
                        max: 4,
                        reason: "rate limited".into(),
                    })
                    .await
                    .unwrap();
                }
                Ok(())
            };
            let result = deliver(&child, work, progress, &tx, deadline).await;
            assert!(matches!(result, Ok(Ok(()))), "{queued}: {result:?}");
            words += queued - 4;
            let tail = engine
                .agent_snapshots()
                .into_iter()
                .find(|agent| agent.id == running.id)
                .map(|agent| agent.tail)
                .unwrap();
            assert_eq!(tail, "word ".repeat(words), "{queued} queued");
            let mut seen = Vec::new();
            while let Ok(event) = retries.try_recv() {
                seen.push(event);
            }
            assert_eq!(
                seen,
                (0..4)
                    .map(|attempt| Event::Retry {
                        attempt,
                        max: 4,
                        reason: "rate limited".into()
                    })
                    .collect::<Vec<_>>(),
                "{queued} queued"
            );
        }
        drop(running);
        drop(child);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }
}
