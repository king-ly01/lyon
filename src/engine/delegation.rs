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
        cap.shell = Level::Deny;
    }
    Ok(cap)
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
}

impl Outcome {
    pub(super) fn mark_unevaluated(&mut self, options: &Options) {
        if options.has_checks() && self.verified.is_none() {
            self.verified = Some(Verdict::Unverified("not evaluated".into()).verified(options));
        }
    }

    pub(super) fn status(&self) -> &'static str {
        if self.timed_out {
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
            .map(|verified| verified.passed && self.error.is_none() && !self.timed_out)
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
    let work = Box::pin(engine.run_messages(messages, &sink, None, Some(tx), track));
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

pub(super) fn manage_task_definition(full: bool) -> Value {
    if !full {
        return json!({"type":"function","function":{"name":"manage_task","description":"List this session's subagent records: id, status, limits and a retained worktree, when any. Read-only.","parameters":{"type":"object","properties":{"action":{"type":"string","enum":["subagents"]}},"required":["action"],"additionalProperties":false}}});
    }
    let mut checks = assertions::schema();
    checks["description"] = json!(
        "Verify a stopped task. All checks must pass, including at least one artifact check (file_exists, file_size, non_empty, sha256, regex or json_field). exit_code, process_running and window_title are read-only signals and cannot establish business_verified alone."
    );
    json!({"type":"function","function":{"name":"manage_task","description":"List, inspect, wait or kill this session's tasks; list its subagents. Prefer wait over repeated status polling: wait blocks until the task settles (30s default, up to 600s); omit task_id to wait for whichever running task finishes first, or set task_id=all to wait for all currently running tasks. Zero seconds checks immediately. Timeout does not cancel. Waiting, list and status do not consume the tool budget. For a stopped task, verify either compares path (up to 64 MiB) against an independently expected sha256, or evaluates checks on the artifacts. A match or an exit code does not prove provenance or business completion.","parameters":{"type":"object","properties":{"action":{"type":"string","enum":["list","status","wait","kill","verify","subagents"]},"task_id":{"type":"string"},"timeout_secs":{"type":"integer","minimum":0,"maximum":600},"path":{"type":"string"},"sha256":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"},"checks":checks},"required":["action"],"additionalProperties":false}}})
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
        let readonly = cap(base, None, None, false).unwrap();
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
        let writable = cap(base, None, Some(&lifted), true).unwrap();
        assert_eq!(writable.shell, Level::Ask);
        assert_eq!(writable.write, Level::Ask, "Ask is never promoted");
        assert_eq!(writable.web, Level::Deny);
        let denied = strict_change(&json!({"write":"deny"})).unwrap();
        assert!(cap(base, None, Some(&denied), true).is_err());
        assert!(
            cap(base, Some(&denied), None, true).is_err(),
            "an agent's cap refuses a writable run too"
        );
        let sandboxed = strict_change(&json!({"sandbox":"read-only"})).unwrap();
        assert!(cap(base, None, Some(&sandboxed), true).is_err());
        assert!(cap(base, None, Some(&sandboxed), false).is_ok());
        let asking = Permissions {
            write: Level::Ask,
            ..base
        };
        let writable = cap(asking, None, None, true).unwrap();
        assert_eq!(writable.write, Level::Ask);
        assert_eq!(
            cap(
                asking,
                None,
                Some(&strict_change(&json!({"write":"ask"})).unwrap()),
                true
            )
            .unwrap()
            .write,
            Level::Ask
        );
        assert_eq!(
            cap(
                asking,
                Some(&strict_change(&json!({"write":"deny"})).unwrap()),
                None,
                true
            )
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
                true
            )
            .unwrap()
            .read
                == Level::Deny
        );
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
        };
        assert_eq!(passed.status(), "verified");
        assert_eq!(passed.passed(), Some(true));
        let entry = passed.entry(Some("branch: lyon-1\nworktree: /t\ndone".into()));
        assert_eq!(
            entry,
            json!({
                "verification": "PASS", "verify_passed": true, "verify_rounds": 2, "business_verified": true,
                "results": [{"kind":"non_empty","path":"a","passed":true,"detail":"non-empty"}],
                "result": "branch: lyon-1\nworktree: /t\ndone", "error": null
            })
        );

        let failed_report = json!({"business_verified":true,"passed":false,"results":[
            {"kind":"non_empty","path":"a","passed":true,"detail":"non-empty"},
            {"kind":"json_field","path":"p","passed":false,"detail":"field differed"}
        ]});
        let failed = Outcome {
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
        let full = manage_task_definition(true);
        assert_eq!(
            full["function"]["parameters"]["properties"]["action"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            6
        );
        assert!(full["function"]["parameters"]["properties"]["checks"].is_object());
        let listing = manage_task_definition(false);
        assert_eq!(
            listing["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["subagents"])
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
