use super::*;

impl LineStats {
    pub(crate) fn record(&mut self, change: &FileChange) {
        if change.before != change.after {
            use sha2::{Digest, Sha256};
            let digest = |bytes: &Vec<u8>| Sha256::digest(bytes).into();
            self.deltas.push(ChangeDigest {
                path: change.path.clone(),
                before: change.before.as_ref().map(digest),
                after: change.after.as_ref().map(digest),
            });
        }
        // Include line terminators so a missing final newline counts as a change.
        fn lines(data: &Option<Vec<u8>>) -> Vec<&[u8]> { data.as_deref().unwrap_or_default()
            .split_inclusive(|&b| b == b'\n').collect() }
        let (before, after) = (lines(&change.before), lines(&change.after));
        let prefix = before.iter().zip(&after).take_while(|(a, b)| a == b).count();
        let (before, after) = (&before[prefix..], &after[prefix..]);
        let suffix = before.iter().rev().zip(after.iter().rev()).take_while(|(a, b)| a == b).count();
        let (before, after) = (&before[..before.len()-suffix], &after[..after.len()-suffix]);
        // Longest common subsequence via increasing positions of matching lines.
        let mut positions = std::collections::HashMap::new();
        let mut tails = Vec::new();
        if !before.is_empty() {
            for (i, &line) in after.iter().enumerate() {
                positions.entry(line).or_insert_with(Vec::new).push(i);
            }
            for line in before {
                if let Some(indices) = positions.get(line) {
                    for &i in indices.iter().rev() {
                        let n = tails.partition_point(|&j| j < i);
                        if n == tails.len() { tails.push(i); } else { tails[n] = i; }
                    }
                }
            }
        }
        self.added += after.len() - tails.len();
        self.removed += before.len() - tails.len();
    }
}

/// Outcome line, success flag and a few result lines shown when a tool ends.
pub(crate) fn tool_summary(
    mcp_is_error: bool,
    name: &str,
    call: &Call,
    output: &str,
    key: Option<&str>,
) -> (String, bool, Vec<String>) {
    let mut parts: Vec<String> = Vec::new();
    let mut preview: Vec<String> = Vec::new();
    let mut ok = true;
    let size = || format!("{} bytes", output.len());
    let path = shield(&one_line(call.text("path").unwrap_or(".")), key);
    let command_result = matches!(name, "shell" | "background_run" | "manage_task")
        .then(|| serde_json::from_str::<Value>(output).ok()).flatten();
    match name {
        "view_image" => parts.push(labeled("View image", &path)),
        "read_file" => {
            parts.push(labeled("Read", &path));
            if output.is_empty() {
                parts.push("empty".into());
            } else {
                parts.push(counted(output.lines().count(), "line", "lines"));
            }
            if let Some(range) = read_range(call) {
                parts.push(format!("({range})"));
            }
            parts.push(size());
        }
        "list_dir" => {
            parts.push(labeled("List", &path));
            match serde_json::from_str::<Vec<String>>(output) {
                Ok(entries) if entries.is_empty() => parts.push("empty".into()),
                Ok(entries) => parts.push(counted(entries.len(), "entry", "entries")),
                Err(_) => parts.push(size()),
            }
        }
        "find_files" => {
            parts.push(tool_title(name, call, key));
            let (list, notes) = output.split_once('\n').unwrap_or((output, ""));
            match serde_json::from_str::<Vec<String>>(list) {
                Ok(files) if files.is_empty() && notes.is_empty() => parts.push("no matches".into()),
                Ok(files) => parts.push(counted(files.len(), "file", "files")),
                Err(_) => parts.push(size()),
            }
            if !notes.is_empty() {
                parts.push("partial search".into());
                preview.extend(notes.lines().take(2).map(str::to_owned));
            }
        }
        "grep_search" => {
            parts.push(tool_title(name, call, key));
            if output.trim() == "No matches." {
                parts.push("no matches".into());
            } else if output.starts_with("Not searching \"") {
                parts.push("not searched".into());
                preview.push(output.to_owned());
            } else {
                let (mut matches, mut files, mut skipped) = (0usize, BTreeSet::new(), 0usize);
                let mut partial = false;
                for line in output.lines().filter(|line| !line.trim().is_empty()) {
                    if line.starts_with("[search stopped ") || line.starts_with("[output truncated ") {
                        partial = true;
                        continue;
                    }
                    if let Some(note) = line.strip_prefix("[skipped ") {
                        skipped = skipped.saturating_add(note.split(' ').next().and_then(|s| s.parse().ok()).unwrap_or(0));
                        continue;
                    }
                    if line.starts_with("[showing ") || line == "Matches per file:" {
                        partial = true;
                        continue;
                    }
                    if partial { continue; }
                    matches += 1;
                    files.insert(line.split(':').next().unwrap_or("").to_owned());
                    if preview.len() < GREP_PREVIEW {
                        preview.push(line.to_owned());
                    }
                }
                parts.push(counted(matches, "match", "matches"));
                if files.len() > 1 {
                    parts.push(format!("in {} files", files.len()));
                }
                if skipped > 0 {
                    parts.push(format!("{skipped} skipped"));
                }
                if partial { parts.push("partial search".into()); }
            }
        }
        "apply_patch" => parts.push("Patch".into()),
        "write_file" => {
            parts.push(labeled("Write", &path));
            parts.push(format!(
                "{} bytes",
                call.text("content").map_or(0, str::len)
            ));
        }
        "edit_file" => {
            parts.push(labeled("Edit", &path));
            parts.push(counted(call.count("edits").unwrap_or(1), "edit", "edits"));
        }
        "web_fetch" | "browser" => {
            parts.push(tool_title(name, call, key));
            parts.push(format!("{} chars", output.chars().count()));
            preview.extend(
                output
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .map(str::to_owned),
            );
        }
        "shell" | "background_run" if name == "shell" || command_result.as_ref().is_some_and(|v| {
            v["status"].is_number() || v["exit_code"].is_number()
        }) => match command_result {
            Some(value) => {
                let status = value["status"].as_u64().or_else(|| value["exit_code"].as_u64());
                ok = status == Some(0);
                parts.push(match status {
                    Some(code) => format!("exit {code}"),
                    None => "killed".to_owned(),
                });
                let (stdout, stderr) = (
                    value["stdout"].as_str().unwrap_or(""),
                    value["stderr"].as_str().unwrap_or(""),
                );
                if stderr.lines().any(|line| line.trim() == "ERROR: Input redirection is not supported, exiting the process immediately.") {
                    ok = false;
                    parts.push("redirected input rejected; verify intermediate steps".into());
                }
                if stdout.is_empty() && stderr.is_empty() {
                    parts.push("no output".into());
                }
                if !stdout.is_empty() {
                    parts.push(format!(
                        "{} stdout",
                        counted(stdout.lines().count(), "line", "lines")
                    ));
                }
                if !stderr.is_empty() {
                    parts.push(format!(
                        "{} stderr",
                        counted(stderr.lines().count(), "line", "lines")
                    ));
                }
                let (out, err): (Vec<&str>, Vec<&str>) =
                    (stdout.lines().collect(), stderr.lines().collect());
                preview.extend(
                    out.iter()
                        .take(if err.is_empty() {
                            SHELL_PREVIEW
                        } else {
                            SHELL_PREVIEW - 1
                        })
                        .map(|line| (*line).to_owned()),
                );
                let remaining = SHELL_PREVIEW - preview.len();
                preview.extend(err[err.len().saturating_sub(remaining)..].iter().map(|line| (*line).to_owned()));
            }
            None => parts.push(size()),
        },
        "background_run" | "manage_task" => {
            let task = command_result.unwrap_or_default();
            if let Some(items) = task["tasks"].as_array() {
                parts.push(counted(items.len(), "task", "tasks"));
            } else if let Some(entries) = task["subagents"].as_array() {
                parts.push(counted(entries.len(), "subagent", "subagents"));
            } else if let Some(results) = task["results"].as_array() {
                let code = task["process"]["exit_code"].as_i64();
                match code {
                    Some(code) => parts.push(format!("进程 exit {code}")),
                    None => parts.push(format!("进程 {}", task["process"]["status"].as_str().unwrap_or("unknown"))),
                }
                let business = results.iter().filter(|result| result["kind"].as_str().is_some_and(assertions::artifact)).collect::<Vec<_>>();
                let passed = business.iter().filter(|result| result["passed"] == true).count();
                parts.push(format!(
                    "业务验收{} ({passed}/{})",
                    if task["business_verified"] == true { "通过" } else { "未通过" },
                    business.len()
                ));
                ok = task["passed"] == true;
            } else {
                parts.push(labeled("Task", task["task_id"].as_str().unwrap_or("?")));
                parts.push(match task["status"].as_str() {
                    Some("artifact_checked") => {
                        ok = task["matches"] == true;
                        if ok { "产物摘要匹配，未验证来源".into() } else { "产物摘要不匹配".into() }
                    }
                    Some("running") if task["timed_out"] == true => "等待超时，任务仍在运行".into(),
                    Some("running") => "运行中".into(),
                    Some("exited") => {
                        ok = task["exit_code"] == 0;
                        format!("exit {} · 业务结果待核验", task["exit_code"])
                    }
                    Some("killed") => "已终止".into(),
                    Some("interrupted") => {
                        ok = false;
                        "宿主中断，先核对产物再决定是否重试".into()
                    }
                    _ => {
                        ok = false;
                        "任务失败或状态未知".into()
                    }
                });
            }
        }
        "delegate" => {
            parts.push(tool_title(name, call, key));
            match serde_json::from_str::<Vec<Value>>(output) {
                Ok(results) => {
                    parts.push(counted(results.len(), "result", "results"));
                    let passed = results.iter().filter(|result| result["verification"] == "PASS").count();
                    if call.args.get("verify").is_some() {
                        ok = passed == results.len();
                        parts.push(format!("验收 {passed} PASS · {} FAIL", results.len() - passed));
                    }
                    // Without assertions a failed child is still a failed call: an entry that
                    // carries an error or failed its checks never counts as success.
                    if results.iter().any(|result| !delegation_entry_ok(result)) {
                        ok = false;
                    }
                }
                Err(_) => {
                    ok = false;
                    parts.push(size());
                }
            }
        }
        "orchestrate" => {
            parts.push(tool_title(name, call, key));
            match serde_json::from_str::<Value>(output) {
                Ok(report) if report["results"].is_array() => {
                    let results = report["results"].as_array().expect("checked");
                    parts.push(counted(results.len(), "result", "results"));
                    let failed = results.iter().filter(|row| row["status"] != "done").count();
                    if failed > 0 {
                        ok = false;
                        parts.push(format!("{failed} failed"));
                    }
                }
                _ => {
                    ok = false;
                    parts.push(size());
                }
            }
        }
        "update_tasks" => {
            parts.push(tool_title(name, call, key));
            let completed = call.args["tasks"].as_array().map_or(0, |tasks| {
                tasks
                    .iter()
                    .filter(|task| task["status"] == "completed")
                    .count()
            });
            if completed > 0 {
                parts.push(format!("{completed} completed"));
            }
        }
        "remember" => {
            parts.push(tool_title(name, call, key));
            parts.push(format!("{} bytes", call.text("note").map_or(0, str::len)));
        }
        "recall_memory" => {
            parts.push(tool_title(name, call, key));
            let notes = output
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            parts.push(if notes == 0 {
                "no notes".into()
            } else {
                counted(notes, "note", "notes")
            });
        }
        "ask_question" => {
            parts.push(tool_title(name, call, key));
            parts.push(labeled("Answered", &shield(&one_line(output), key)));
            if output == CANCELLED_QUESTION {
                ok = false;
            }
        }
        _ if name.starts_with("mcp__") => {
            parts.push(tool_title(name, call, key));
            if mcp_is_error {
                ok = false;
                parts.push(format!("error: {}", shield(output, key)));
            } else {
                parts.push(format!("{} chars", output.chars().count()));
            }
            preview.extend(
                output
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .map(str::to_owned),
            );
        }
        _ => {
            parts.push(name.to_owned());
            parts.push(size());
        }
    }
    if let Some(stats) = &call.changes {
        parts.insert(1, format!("+{} -{}", stats.added, stats.removed));
    }
    (parts.join(" · "), ok, protect(preview, key))
}

/// What a call's `sandbox_permissions` field asks for, when the tool is not even
/// advertised in this run.
#[derive(Clone, Copy)]
pub(crate) enum Escalation {
    None,
    Requested,
    Malformed(&'static str),
}

pub(crate) fn shell_request<'a>(name: &str, call: &'a Call) -> std::result::Result<Option<&'a str>, &'static str> {
    if !matches!(name, "shell" | "background_run") {
        return Ok(None);
    }
    let reason = call.args.get("justification");
    match call.args.get("sandbox_permissions").map(Value::as_str) {
        None | Some(Some("use_default")) if reason.is_none() => Ok(None),
        Some(Some("require_escalated")) => {
            let why = reason.and_then(Value::as_str).map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 2048)
                .ok_or("require_escalated requires a nonempty justification (up to 2048 bytes)")?;
            if call.text("command").is_none_or(|s| s.trim().is_empty() || s.contains('\0')) {
                return Err("missing or invalid command");
            }
            Ok(Some(why))
        }
        _ => Err("invalid sandbox_permissions or unexpected justification"),
    }
}

/// Why a `sandbox_permissions: "require_escalated"` request (GS1) was refused. Each
/// cause names itself in the refusal the model reads, so it stops asking instead of
/// re-trying a request no answer can make eligible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EscalationRefusal {
    /// Plan mode: nothing outside a read may run, escalated or not.
    PlanMode,
    /// The call runs inside a delegated subagent or an isolated workspace, where the
    /// parent's reviewer is not this call's reviewer.
    Delegated,
    /// No local terminal is attached (detached run), so nobody can review the request.
    Detached,
    /// A terminal is attached but no interactive reviewer answers prompts.
    NoReviewer,
    /// The tool is not `shell`/`background_run`, or the session's sandbox is not
    /// workspace-write: escalation only lifts a workspace-write sandbox.
    NotApplicable,
    /// The reviewer saw the request and denied it.
    Denied,
    /// The request was refused by policy — AutoSafe, a permission level or the
    /// session's rules — before or without the user being asked. Not a user denial.
    Policy,
    /// The reviewer's decision could not be verified or persisted.
    Unverifiable,
}

impl EscalationRefusal {
    /// The refusal the model reads: the cause by name, then `Not executed; do not retry`.
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::PlanMode => "require_escalated refused: plan mode blocks escalation. Not executed; do not retry",
            Self::Delegated => "require_escalated refused: a subagent or isolated workspace has no local reviewer for escalation. Not executed; do not retry",
            Self::Detached => "require_escalated refused: no local terminal reviewer is attached in this detached run. Not executed; do not retry",
            Self::NoReviewer => "require_escalated refused: the attached terminal has no interactive reviewer. Not executed; do not retry",
            Self::NotApplicable => "require_escalated refused: escalation only applies to shell/background_run under the workspace-write sandbox. Not executed; do not retry",
            Self::Denied => "require_escalated refused: denied by the user. Not executed; do not retry",
            Self::Policy => "require_escalated refused: denied by policy (AutoSafe or the permission levels), not by the user. Not executed; do not retry",
            Self::Unverifiable => "require_escalated refused: the decision could not be verified or saved. Not executed; do not retry",
        }
    }

    /// The cause when the request is refused before anyone is asked: `eligible` is
    /// false for exactly one of these reasons, checked from the outermost context in.
    pub(crate) fn before_review(plan: bool, delegated: bool, detached: bool, has_reviewer: bool, not_applicable: bool) -> Self {
        if plan {
            Self::PlanMode
        } else if delegated {
            Self::Delegated
        } else if detached {
            Self::Detached
        } else if not_applicable {
            Self::NotApplicable
        } else if has_reviewer {
            // A reviewer is attached, so this is not a missing-reviewer refusal:
            // policy kept the request from being offered (e.g. shell denied by a
            // permission level), which is a policy refusal, not a user denial.
            Self::Policy
        } else {
            Self::NoReviewer
        }
    }

    /// The cause when the request was refused after authorization ran.
    pub(crate) fn after_review(decision: &str, levels_mode_plan: bool) -> Self {
        match decision {
            "policy_denied" if levels_mode_plan => Self::PlanMode,
            "policy_denied" => Self::Policy,
            "reviewer_unavailable" => Self::NoReviewer,
            "user_denied" => Self::Denied,
            _ => Self::Unverifiable,
        }
    }
}

pub(crate) fn retry_key(name: &str, call: &Call) -> Option<(String, String)> {
    let operation = match name {
        "shell" => call.text("command")?.to_owned(),
        _ if name.starts_with("mcp__") => canonicalize_value(call.args.clone()).to_string(),
        _ => return None,
    };
    Some((name.to_owned(), operation))
}

pub(crate) fn partial_command(output: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(output) else { return false };
    let code = value["status"].as_u64().or_else(|| value["exit_code"].as_u64());
    // Timeout, launch errors and signal terminations are not partial results.
    if !matches!(code, Some(1..=123)) { return false; }
    let stdout = value["stdout"].as_str().unwrap_or("");
    let stderr = value["stderr"].as_str().unwrap_or("").to_ascii_lowercase();
    let useful = stdout.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        !line.is_empty() && !["error:", "fatal:", "usage:", "failed:", "traceback"]
            .iter().any(|prefix| line.starts_with(prefix))
    });
    if !useful || ["fatal:", "traceback", "syntax error", "syntaxerror", "command not found",
        "input redirection is not supported", "compilation failed", "test failed"]
        .iter().any(|cause| stderr.contains(cause)) {
        return false;
    }
    let mut errors = 0;
    let mut inaccessible = 0;
    for line in stderr.lines().filter(|s| !s.trim().is_empty()) {
        if ["permission denied", "operation not permitted", "access denied", "cannot access",
            "no such file or directory", "拒绝访问", "权限不够", "没有权限", "无法访问"]
            .iter().any(|cause| line.contains(cause)) {
            inaccessible += 1;
        } else if ["error", "failed", "exception"].iter().any(|cause| line.contains(cause)) {
            errors += 1;
        }
    }
    errors == 0 || inaccessible > errors
}

pub(crate) fn tool_status(name: &str, allowed: bool, result: &Result<String>, ok: bool) -> ToolStatus {
    if !allowed || (name == "ask_question" && result.is_ok() && !ok) {
        ToolStatus::Blocked
    } else if result.as_ref().is_err_and(|e| {
        e.is::<crate::tools::ShellTimeout>() || e.is::<crate::mcp::ToolCallTimeout>()
    }) {
        ToolStatus::Unknown
    } else if ok {
        ToolStatus::Succeeded
    } else if matches!(name, "shell" | "background_run") && result.as_ref().is_ok_and(|s| partial_command(s)) {
        ToolStatus::Partial
    } else {
        ToolStatus::Failed
    }
}

#[derive(Default)]
pub(crate) struct RunningAgents {
    pub(crate) history: Vec<Snapshot>,
    pub(crate) queued: usize,
    pub(crate) completed: usize,
    pub(crate) next_id: u64,
    pub(crate) titles: BTreeMap<u64, AgentActivity>,
}

pub(crate) struct AgentActivity {
    pub(crate) role: String,
    pub(crate) model: String,
    pub(crate) tools_done: usize,
    pub(crate) status: &'static str,
    pub(crate) tail: String,
    pub(crate) stop: Arc<Notify>,
    /// Sticky: a targeted cancel stays observed even after every waiter woke up.
    pub(crate) cancelled: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) title: String,
    pub(crate) started: Instant,
    pub(crate) tools: BTreeMap<String, String>,
}

// Own the queue entry before the future can be dropped, including before its first poll.
pub(crate) struct QueuedAgent<'a>(pub(crate) &'a std::sync::Mutex<RunningAgents>);

impl Drop for QueuedAgent<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.queued = state.queued.saturating_sub(1);
    }
}

pub(crate) struct RunningAgent<'a> {
    pub(crate) registry: &'a std::sync::Mutex<RunningAgents>,
    pub(crate) stop: Arc<Notify>,
    pub(crate) cancelled: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) id: u64,
}

impl Drop for RunningAgent<'_> {
    fn drop(&mut self) {
        let mut state = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mut a) = state.titles.remove(&self.id) {
            if a.status == "running" {
                a.status = "cancelled";
            }
            if state.history.len() == 64 {
                state.history.remove(0);
            }
            state.history.push(a.snapshot(self.id));
        }
    }
}

/// The model, effort and client selected together at a request boundary.
#[derive(Clone)]
pub(crate) struct RequestSnapshot {
    pub(crate) model: Model,
    pub(crate) effort: crate::Effort,
    pub(crate) explicit_off: bool,
}

impl RequestSnapshot {
    pub(crate) fn capture(mut model: Model, effort: crate::Effort, explicit_off: bool) -> Self {
        model.effort = effort;
        model.explicit_off = explicit_off;
        Self { model, effort, explicit_off }
    }
    pub(crate) fn model(&self) -> Model {
        let mut model = self.model.clone();
        model.effort = self.effort;
        model.explicit_off = self.explicit_off;
        model
    }
    /// Whether both snapshots select the same endpoint, credential and client. Effort is
    /// deliberately excluded: the running engine decides its own effort (`/boost`).
    pub(crate) fn same_model(&self, other: &RequestSnapshot) -> bool {
        self.model.name == other.model.name
            && self.model.base == other.model.base
            && self.model.key == other.model.key
            && self.model.profile == other.model.profile
    }
}

#[derive(Clone)]
pub struct Engine {
    pub(crate) structured_tasks: bool,
    pub(crate) policy: crate::scheduler::Policy,
    pub(crate) requests: Arc<crate::scheduler::Gate>,
    pub(crate) providers: Arc<std::sync::Mutex<HashMap<String, Arc<crate::scheduler::Gate>>>>,
    pub(crate) agent_slots: Arc<crate::scheduler::Gate>,
    pub(crate) budget: Option<crate::scheduler::Budget>,
    pub(crate) routed: Option<Arc<Model>>,
    pub(crate) role: Option<String>,
    pub(crate) background: Arc<background::Tasks>,
    pub(crate) verification: verification::Config,
    pub(crate) vision: Option<Arc<Model>>,
    pub(crate) review: Option<Arc<Model>>,
    pub(crate) local: Option<Local>,
    pub(crate) approvals: Option<mpsc::Sender<Approval>>,
    pub(crate) questions: Option<mpsc::Sender<Question>>,
    /// Whether only the read tools are available: always `permissions.mode == Plan`.
    pub(crate) plan: bool,
    pub(crate) accept_edits: bool,
    pub(crate) permissions: Permissions,
    /// Whether `self.inner.session_policy` should scope session-level permissions to one session.
    pub(crate) use_session_policy: bool,
    pub(crate) effort: crate::Effort,
        pub(crate) continue_budget: Arc<AtomicBool>,
pub(crate) explicit_off: bool,
    pub(crate) thinking: bool,
    pub(crate) isolated_workspace: bool,
    /// A writable subagent's temporary worktree does not carry the parent's local rules.
    pub(crate) parent_rule_root: Option<std::path::PathBuf>,
    pub(crate) inner: Arc<Inner>,
    pub(crate) tools: Option<Tools>,
    pub(crate) commit: Option<Arc<AtomicU8>>,
    pub(crate) cancel: Arc<Notify>,
    pub(crate) steering: SteeringChannel,
    /// Model selected for the next request boundary, shared by clones and by a
    /// replacement engine built from `/models` while a turn is still running.
    pub(crate) handoff: Arc<std::sync::Mutex<Option<RequestSnapshot>>>,
    pub(crate) running_agents: Option<Arc<std::sync::Mutex<RunningAgents>>>,
    pub(crate) running_id: Option<u64>,
    /// This engine's peer name in the session mailbox: the parent's default, or the
    /// subagent run ID (`sub-N`) for a delegated child.
    pub(crate) peer: Option<String>,
    /// The session whose mailbox a delegated child addresses: its parent's track, since
    /// the child has no stored conversation of its own.
    pub(crate) peer_session: Option<String>,
    /// The parent's authoritative workspace binding for a delegated child's mailbox, so
    /// the child and parent/terminal cleanup address the same mailbox identity even
    /// when the child works in an isolated worktree.
    pub(crate) peer_workspace: Option<String>,
    /// Where a child's worker publishes the model it actually finished on (after any
    /// runtime fallback) so the completion audit names the real model.
    pub(crate) active_model: Option<Arc<std::sync::Mutex<Option<String>>>>,
    pub(crate) swarm_role: Option<(String, Arc<crate::model::Model>)>,
    pub(crate) status: Option<mpsc::Sender<String>>,
    pub(crate) compact_bytes: usize,
    pub(crate) max_tool_calls: usize,
    pub(crate) explicit_tool_limit: bool,
    pub(crate) cost_limit: u64,
    pub(crate) cost_in_per_ktok: u64,
    pub(crate) cost_out_per_ktok: u64,
    pub(crate) turn_timeout: Option<Duration>,
    pub(crate) default_requests: bool,
    pub(crate) outer_fallback: bool,
    pub(crate) max_read_calls: Option<usize>,
    pub(crate) agents: usize,
    /// `-f` files for the first turn; shared by every clone and drained once.
    pub(crate) files: Arc<std::sync::Mutex<Vec<String>>>,
    /// Tool lifecycle hooks, shared by every clone of this engine.
    pub(crate) hooks: Arc<Hooks>,
    /// The custom agent whose prompt and effort replace the defaults, shared by every clone.
    pub(crate) agent: Option<Arc<Agent>>,
    pub(crate) child_budget: Option<Arc<delegation::CallBudget>>,
}

#[derive(Clone)]
pub(crate) enum SessionPolicy {
    Active {
        session: Option<String>,
        override_permissions: Permissions,
        base_permissions: Permissions,
    },
    Cleared {
        base_permissions: Permissions,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct FileDelta {
    pub(crate) retry_irregular: bool,
    pub(crate) before: Option<Vec<u8>>,
    pub(crate) after: Option<Vec<u8>>,
}

pub(crate) type TurnCheckpoint = BTreeMap<String, FileDelta>;

#[derive(Default)]
pub(crate) struct SessionCheckpoints {
    pub(crate) active: Option<TurnCheckpoint>,
    pub(crate) undo: Vec<TurnCheckpoint>,
    pub(crate) redo: Vec<TurnCheckpoint>,
}

pub(crate) struct Inner {
    pub(crate) mcp: crate::mcp::RegistryCache,
    pub(crate) approval_slot: Mutex<()>,
    pub(crate) prompt_next_shell: std::sync::Mutex<HashSet<String>>,
    pub(crate) grants: std::sync::Mutex<HashSet<(String, String)>>,
    /// Write approvals the dispatcher already collected for an exact `delegate`/`orchestrate`
    /// call; `delegate` consumes them so the same capability is never approved twice.
    pub(crate) carried_delegation_approvals: std::sync::Mutex<HashSet<String>>,
    pub(crate) unsandboxed_sessions: std::sync::Mutex<HashSet<String>>,
    pub(crate) session_policy: std::sync::Mutex<Option<SessionPolicy>>,
    /// A tightening preset requested while a turn was busy, applied at the next tool
    /// authorization boundary inside that turn.
    pub(crate) pending_preset: std::sync::Mutex<Option<(crate::permissions::Preset, Permissions)>>,
    /// The permissions of the preset applied at the last boundary; read before any session
    /// policy until the session settings catch up.
    pub(crate) midturn_override: std::sync::Mutex<Option<Permissions>>,
    /// The preset applied at the last boundary, handed once to the session settings.
    pub(crate) applied_preset: std::sync::Mutex<Option<(crate::permissions::Preset, Permissions)>>,
    pub(crate) usage: Mutex<Usage>,
    /// Actual prompt token count of the most recent model call in the active session
    /// (current context window occupancy, NOT cumulative across turns).
    pub(crate) last_context_tokens: std::sync::atomic::AtomicU64,
    pub(crate) model: Model,
    pub(crate) store: Store,
    pub(crate) tool_slots: Semaphore,
    pub(crate) build_slots: Semaphore,
    pub(crate) git_slots: Semaphore,
    pub(crate) sessions: Mutex<HashMap<String, Weak<Mutex<()>>>>,
    /// Files the file tools read or wrote, per session, for `/open`.
    pub(crate) touched: Mutex<HashMap<String, BTreeSet<String>>>,
    /// Per-session file checkpoints for `/undo` and `/redo`.
    pub(crate) checkpoints: std::sync::Mutex<HashMap<String, SessionCheckpoints>>,
    /// Per-session frozen system prompt so multi-turn sessions keep a byte-identical
    /// KV cache prefix across turns even when files are created or edited.
    pub(crate) system_prompts: std::sync::Mutex<HashMap<String, String>>,
    /// Per-session persistent KV-cache prefix guard across turns.
    pub(crate) kv_cache_guards: std::sync::Mutex<HashMap<String, lyon_ai::KvCachePrefixGuard>>,
    /// The one wakeup ticker this engine runs, bound to the session it was started
    /// for (AGY-GAP-07).
    pub(crate) wakeup_loop: std::sync::Mutex<Option<WakeupLoop>>,
    pub(crate) turn_active: std::sync::Mutex<HashMap<String, crate::doctor::TurnDiagnostics>>,
    pub(crate) turn_last: std::sync::Mutex<Vec<(String, crate::doctor::TurnDiagnostics)>>,
}

pub(crate) struct TurnDiagGuard {
    pub(crate) inner: Arc<Inner>,
    pub(crate) session: String,
    pub(crate) started: Instant,
    pub(crate) done: bool,
}

impl Drop for TurnDiagGuard {
    fn drop(&mut self) {
        if !self.done {
            finish_turn_diag(&self.inner, &self.session, "interrupted", "interrupted", self.started);
        }
    }
}

pub(crate) fn finish_turn_diag(inner: &Inner, session: &str, state: &str, stop_reason: &str, started: Instant) {
    let Some(mut diag) = inner.turn_active.lock().unwrap().remove(session) else { return };
    diag.elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    diag.complete(state, stop_reason);
    let mut last = inner.turn_last.lock().unwrap();
    last.retain(|(key, _)| key != session);
    last.push((session.to_owned(), diag));
    if last.len() > 16 {
        let excess = last.len() - 16;
        last.drain(0..excess);
    }
}

pub(crate) fn turn_diag_state(result: &Result<()>, stop_reason: Option<&str>) -> (&'static str, String) {
    match result {
        Err(error) if error.to_string().contains("取消") || error.to_string().contains("cancel") => {
            ("cancelled", "cancelled".to_owned())
        }
        Err(_) => ("error", "error".to_owned()),
        Ok(()) => match stop_reason {
            Some(reason) if reason.contains("stall") || reason == "no_progress" => {
                ("stalled", reason.to_owned())
            }
            Some(reason) if reason.contains("denied") => ("denied", reason.to_owned()),
            Some(reason) => ("completed", reason.to_owned()),
            None => ("completed", "completed".to_owned()),
        },
    }
}

/// A session's running wakeup ticker (AGY-GAP-07): dropping it halts the loop, so the
/// last engine handle going away or a switch to another session stops it for good.
pub(crate) struct WakeupLoop {
    pub(crate) session: String,
    pub(crate) stop: tokio::sync::watch::Sender<bool>,
    pub(crate) task: tokio::task::JoinHandle<()>,
}

impl Drop for WakeupLoop {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

/// How often the wakeup ticker asks the mailbox for due alarms (AGY-GAP-07): a wakeup
/// fires within a tick of its time without polling the file in a tight loop.
pub(crate) const WAKEUP_TICK_MS: u64 = 100;
