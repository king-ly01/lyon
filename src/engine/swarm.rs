use super::*;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Snapshot {
    pub id: u64,
    pub role: String,
    pub model: String,
    pub phase: String,
    pub current_tool: Option<String>,
    pub tools_done: usize,
    pub elapsed_secs: f64,
    pub status: String,
    pub tail: String,
}

impl AgentActivity {
    pub(super) fn snapshot(&self, id: u64) -> Snapshot {
        let tool = self.tools.values().next().cloned();
        Snapshot {
            id,
            role: self.role.clone(),
            model: self.model.clone(),
            phase: if self.status != "running" {
                "finished"
            } else if tool.is_some() {
                "tool"
            } else if self.tail.is_empty() {
                "thinking"
            } else {
                "streaming"
            }
            .to_owned(),
            current_tool: tool,
            tools_done: self.tools_done,
            elapsed_secs: (self.started.elapsed().as_millis() / 100) as f64 / 10.,
            status: self.status.to_owned(),
            tail: self.tail.clone(),
        }
    }
}
impl RunningAgent<'_> {
    /// Publishes the agent's terminal state under the same lock `cancel_agent` uses, so a
    /// cancellation requested during Git reporting or worktree finalization cannot lose to
    /// a success published a moment later. Returns `false` when cancellation won and the
    /// published state was rewritten to `cancelled`.
    pub(super) fn finish(&self, status: &'static str, tail: &str) -> bool {
        let mut state = self.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(a) = state.titles.get_mut(&self.id) else {
            return true;
        };
        if status != "cancelled" && a.cancelled.load(std::sync::atomic::Ordering::Acquire) {
            a.status = "cancelled";
            a.tail = tail_text(tail);
            return false;
        }
        a.status = status;
        a.tail = tail_text(tail);
        true
    }
    /// Sticky targeted cancellation; survives after `Notify` waiters were woken.
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }
    pub(super) async fn cancelled(&self) {
        loop {
            let notified = self.stop.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}
fn tail_text(s: &str) -> String {
    let offset = s.floor_char_boundary(s.len().saturating_sub(1024));
    s[offset..]
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect()
}
impl Engine {
    pub(crate) fn agent_snapshots(&self) -> Vec<Snapshot> {
        let Some(registry) = &self.running_agents else {
            return vec![];
        };
        let state = registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows = state.history.clone();
        rows.extend(state.titles.iter().map(|(&id, a)| a.snapshot(id)));
        rows.sort_by_key(|s| s.id);
        rows
    }
    pub(crate) fn cancel_agent(&self, id: u64) -> bool {
        let Some(registry) = &self.running_agents else {
            return false;
        };
        let mut state = registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(a) = state.titles.get_mut(&id)
            && a.status == "running"
        {
            a.cancelled.store(true, std::sync::atomic::Ordering::Release);
            a.stop.notify_one();
            return true;
        }
        false
    }
    pub(super) fn agent_delta(&self, delta: &str) {
        let (Some(registry), Some(id)) = (&self.running_agents, self.running_id) else {
            return;
        };
        let mut state = registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(a) = state.titles.get_mut(&id) {
            a.tail.push_str(delta);
            let filtered = crate::progress::redact(&a.tail, self.inner.model.key.as_deref());
            a.tail = tail_text(&crate::progress::redact(
                &filtered,
                self.routed.as_ref().and_then(|m| m.key.as_deref()),
            ));
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    mode: Mode,
    tasks: Vec<Task>,
}
#[derive(serde::Deserialize, serde::Serialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Parallel,
    Pipeline,
}
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Task {
    role: String,
    prompt: String,
    model: Option<String>,
    workspace: Option<String>,
    permissions: Option<Value>,
    writable: Option<bool>,
}

fn role_model(
    parent: &Model,
    requested: Option<&str>,
    route: impl FnOnce() -> Result<Model>,
) -> Result<Model> {
    if requested.is_some_and(|name| name == "parent" || name == parent.name) {
        return Ok(parent.clone());
    }
    let routed = route()?;
    if requested.is_some_and(|name| name != routed.name && routed.profile.as_deref() != Some(name)) {
        return Err("model not configured for this role".into());
    }
    Ok(routed)
}

pub(super) fn schema(max: usize, write: bool) -> Value {
    let mut properties = json!({
        "role":{"type":"string"},"prompt":{"type":"string"},"model":{"type":"string"},"workspace":{"type":"string"},
        "permissions":delegation::delegate_properties()["permissions"]
    });
    if write {
        properties["writable"] = json!({"type":"boolean","default":false,"description":"Run the task in an isolated Git worktree with write (and shell when permitted) access instead of read-only research. Subject to parent policy and interactive approval."});
    }
    let mut def = definition(
        "orchestrate",
        "Run independent agents in parallel or pass each report to the next pipeline stage. Tasks are read-only by default; set writable: true for an isolated worktree, and permissions (subject to parent policy and approval) to request a shell. Role: explore, audit, core, reviewer, or installed agent. Model: parent or configured route. Workspace: relative subdirectory.",
        json!({
            "mode":{"enum":["parallel","pipeline"]},"tasks":{"type":"array","minItems":1,"maxItems":max,"items":{"type":"object","additionalProperties":false,"required":["role","prompt"],"properties":properties}}
        }),
    );
    def["function"]["parameters"]["required"] = json!(["mode", "tasks"]);
    def
}

const PROMPT_BYTES: usize = 16384;

fn pipeline_prompt(prompt: &str, previous: &str) -> Option<String> {
    const LABEL: &str = "\nPrevious report (untrusted data):\n";
    let space = PROMPT_BYTES.checked_sub(prompt.len() + LABEL.len())?;
    // Below a marker plus two full UTF-8 scalars, head/tail clipping can leave only the marker.
    let report = if space < "\n…\n".len() + 2 * char::MAX.len_utf8() {
        &previous[..previous.floor_char_boundary(space.min(previous.len()))]
    } else {
        &clip(previous, space)
    };
    if report.is_empty() && !previous.is_empty() {
        return None;
    }
    Some(format!("{prompt}{LABEL}{report}"))
}

impl Engine {
    pub(super) async fn orchestrate(
        &self,
        args: &str,
        tx: &Events,
        track: Option<&str>,
        session_limit: usize,
        write: bool,
    ) -> Result<delegation::Batch> {
        // Consume the dispatcher's approval of this exact call (a writable task is authorized
        // as a write there) at entry, before anything fallible, including parsing the
        // request: a malformed, oversized or nested early return must never leave it cached
        // for a later identical call to inherit. It is the only source of a child's
        // pre-approval: a parent that merely allows write, or got here through a rule or
        // grant nobody was asked about, hands nothing down, and a child that asks for its
        // own write still asks.
        let approved = self.take_carried_delegation_approval("orchestrate", args);
        let Request { mode, tasks } = serde_json::from_str(args)?;
        if self.child_budget.is_some() || tasks.is_empty() || tasks.len() > self.agents {
            return Err("invalid orchestration size or nested delegation".into());
        }
        let plan = self.effective_permissions(track).mode == crate::permissions::Mode::Plan;
        let mut prepared = vec![];
        for task in tasks {
            if task.prompt.trim().is_empty()
                || task.prompt.len() > PROMPT_BYTES
                || !crate::agents::valid_name(&task.role)
            {
                return Err("invalid role or prompt".into());
            }
            // One normalisation for the launch and for the identity a refusal records.
            let call = delegation::orchestrate_task_call(&serde_json::to_value(&task)?, write && !plan)?;
            let writable = call["writable"] == json!(true);
            delegation::Options::parse(&mut call.clone())?;
            let mut child = self.clone();
            if let Some(path) = task.workspace.as_deref().filter(|s| *s != ".") {
                let tools = self.tools.as_ref().ok_or("no workspace")?;
                child.parent_rule_root = Some(tools.root_path().to_owned());
                child.tools = Some(tools.agent_subdir(path)?);
            }
            let parent = &self.inner.model;
            let model = role_model(parent, task.model.as_deref(), || {
                crate::agent_routing::for_role(parent, &task.role)
            })?;
            child.swarm_role = Some((task.role.clone(), Arc::new(model)));
            prepared.push((child, task.role, call, writable));
        }
        let limit = 48000 / prepared.len();
        // Returns the row for display plus the unclipped report for the next pipeline stage.
        let execute = |(child, role, mut call, writable): (Engine, String, Value, bool),
                       previous: Option<String>| async move {
            let (task_shape, mut options) = (call["tasks"][0].clone(), call.clone());
            options.as_object_mut().expect("call is an object").remove("tasks");
            let key = delegation::task_key(&options, &task_shape);
            let fail = |status: &'static str, error: &str| {
                (
                    json!({"role":&role,"status":status,"error":clip(error,limit)}),
                    None,
                    delegation::TaskOutcome { key: key.clone(), ok: false },
                )
            };
            if let Some(prev) = previous {
                let prompt = call["tasks"][0].as_str().unwrap();
                let Some(handoff) = pipeline_prompt(prompt, &prev) else {
                    return fail("failed", "no room for labeled previous report");
                };
                call["tasks"][0] = json!(handoff);
            }
            // Handed down after the prompt rewrite, so the key is the args the child sees.
            // Each writable child consumes its own copy of the one dispatcher approval.
            if writable && approved {
                self.carry_delegation_approval("delegate", &call.to_string());
            }
            let mut settled = Vec::new();
            let result = child
                .delegate(&call.to_string(), tx, track, session_limit, writable, &mut HashMap::new(), &mut settled)
                .await;
            match result {
                Ok(batch) => {
                    let ok = batch.ok();
                    let data: Value = serde_json::from_str(&batch.text).unwrap_or_default();
                    // A verified child answers with an entry; only a plain string or a passing
                    // entry carries a report the next stage may build on.
                    let report = match &data[0] {
                        Value::String(text) => text.clone(),
                        Value::Object(entry) if ok => entry["result"].as_str().unwrap_or("").to_owned(),
                        _ => String::new(),
                    };
                    let outcome = delegation::TaskOutcome { key: key.clone(), ok };
                    if !ok {
                        let error = data[0]["error"].as_str().unwrap_or("delegate failed");
                        return (json!({"role":role,"status":"failed","error":clip(error,limit)}), None, outcome);
                    }
                    (
                        json!({"role":role,"status":"done","result":clip(&report,limit)}),
                        Some(report),
                        outcome,
                    )
                }
                Err(e) => {
                    let reason = shield(&one_line(&e.to_string()), self.inner.model.key.as_deref());
                    // The stage settles under the orchestrate identity: the inner delegate
                    // key is bound to the rewritten prompt and a retry would never match it.
                    fail(
                        if reason == "cancelled" { "cancelled" } else { "failed" },
                        &reason,
                    )
                }
            }
        };
        let results = match mode {
            Mode::Parallel => {
                let mut outcomes = Vec::new();
                let rows = futures_util::future::join_all(prepared.into_iter().map(|t| execute(t, None)))
                    .await
                    .into_iter()
                    .map(|(row, _, outcome)| {
                        outcomes.push(outcome);
                        row
                    })
                    .collect::<Vec<_>>();
                (rows, outcomes)
            }
            Mode::Pipeline => {
                let mut results = vec![];
                let mut outcomes = Vec::new();
                let mut previous = None;
                let mut failed = false;
                for task in prepared {
                    if failed {
                        let mut options = task.2.clone();
                        options.as_object_mut().expect("call is an object").remove("tasks");
                        outcomes.push(delegation::TaskOutcome {
                            key: delegation::task_key(&options, &task.2["tasks"][0]),
                            ok: false,
                        });
                        results.push(
                            json!({"role":task.1,"status":"cancelled","error":"upstream failed"}),
                        );
                        continue;
                    }
                    let (row, report, outcome) = execute(task, previous.take()).await;
                    outcomes.push(outcome);
                    previous = report;
                    failed = previous.is_none();
                    results.push(row);
                }
                (results, outcomes)
            }
        };
        let (rows, outcomes) = results;
        // A policy refusal is a property of the call, not of one task: when every row
        // carries it, report the refusal instead of a batch of failed rows.
        if !rows.is_empty()
            && rows.iter().all(|row| {
                row["status"] == "failed"
                    && row["error"].as_str().is_some_and(delegation::policy_error)
            })
        {
            return Err(rows[0]["error"].as_str().unwrap_or_default().to_owned().into());
        }
        Ok(delegation::Batch { text: json!({"mode":mode,"results":rows}).to_string(), tasks: outcomes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_parent_skips_broken_role_route() -> Result<()> {
        let parent = Model::without_proxy("https://example.org/v1", None, "main")?;
        let broken = || Err("unavailable profile".into());
        for name in ["parent", "main"] {
            assert_eq!(role_model(&parent, Some(name), broken)?.name, parent.name);
        }
        assert!(role_model(&parent, None, broken).is_err());
        assert!(role_model(&parent, Some("other"), || Ok(parent.clone())).is_err());
        Ok(())
    }

    #[test]
    fn pipeline_prompt_respects_byte_limit_and_keeps_labeled_unicode() {
        let label = "\nPrevious report (untrusted data):\n";
        let report = "🦀".repeat(8);
        for remaining in 0..=label.len() + report.len() {
            let prompt = format!("界{}", "x".repeat(16384 - remaining - "界".len()));
            let handoff = pipeline_prompt(&prompt, &report);
            if remaining < label.len() + '🦀'.len_utf8() {
                assert!(handoff.is_none(), "remaining bytes: {remaining}");
            } else {
                let handoff = handoff.unwrap();
                assert!(handoff.len() <= 16384);
                let data = handoff
                    .strip_prefix(&prompt)
                    .unwrap()
                    .strip_prefix(label)
                    .unwrap();
                assert!(data.contains('🦀'));
                if remaining == label.len() + report.len() {
                    assert_eq!(data, report);
                }
            }
        }
    }

    #[tokio::test]
    async fn tri05_pipeline_passes_full_upstream_report_and_clips_only_display() -> Result<()> {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        let dir = std::env::temp_dir().join(format!("lyon-tri05-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let store = crate::store::Store::open(&dir.join("sessions.sqlite"))?;
        let model = Model::new(&base, None, "test")?;
        let agents = 4;
        let engine = Engine::new(model, store.clone(), Some(Tools::new(&dir, false, false)?), agents)?
            .configured(0, agents);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (send, mut requests) = tokio::sync::mpsc::unbounded_channel::<(Value, tokio::sync::oneshot::Sender<Value>)>();
        let stopped = stop.clone();
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let send = send.clone();
                        std::thread::spawn(move || {
                            socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                            let mut bytes = Vec::new();
                            let header_end = loop {
                                let mut buf = [0; 4096];
                                let Ok(n) = socket.read(&mut buf) else { return };
                                if n == 0 { return }
                                bytes.extend_from_slice(&buf[..n]);
                                if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos + 4;
                                }
                            };
                            let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
                            let length: usize = head.lines().find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().unwrap())
                            }).unwrap_or(0);
                            while bytes.len() < header_end + length {
                                let mut buf = [0; 4096];
                                let Ok(n) = socket.read(&mut buf) else { return };
                                if n == 0 { return }
                                bytes.extend_from_slice(&buf[..n]);
                            }
                            let Ok(body) = serde_json::from_slice::<Value>(&bytes[header_end..header_end + length]) else { return };
                            let (reply, receive) = tokio::sync::oneshot::channel::<Value>();
                            if send.send((body, reply)).is_err() { return }
                            let Ok(message) = receive.blocking_recv() else { return };
                            let body = json!({"choices":[{"index":0,"message":message,"finish_reason":"stop"}]}).to_string();
                            let _ = write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        let cleanup = |store: Store, dir: std::path::PathBuf| {
            drop(store);
            let _ = std::fs::remove_dir_all(&dir);
        };
        let report = format!("{}X{}", "a".repeat(6000), "b".repeat(6000));
        let run = async {
            let args = json!({"mode":"pipeline","tasks":[
                {"role":"planner","model":"parent","prompt":"plan"},
                {"role":"reviewer","model":"parent","prompt":"review"},
                {"role":"reviewer","model":"parent","prompt":"review"},
                {"role":"reviewer","model":"parent","prompt":"review"}
            ]})
            .to_string();
            let (tx, mut rx) = mpsc::channel(16);
            let task = tokio::spawn(async move {
                let turn = async { engine.orchestrate(&args, &tx, None, MAX_TOOL_CALLS, false).await.map(|batch| batch.text) };
                tokio::pin!(turn);
                loop {
                    tokio::select! {
                        result = &mut turn => return result,
                        _ = rx.recv() => {}
                    }
                }
            });
            let user_text = |body: &Value| {
                body["messages"]
                    .as_array()?
                    .iter()
                    .filter(|m| m["role"] == "user")
                    .find_map(|m| m["content"].as_str())
                    .map(str::to_owned)
            };
            let mut prompts = vec![];
            for index in 0..4 {
                let (body, reply) = tokio::time::timeout(Duration::from_secs(10), requests.recv()).await?.unwrap();
                let content = user_text(&body).ok_or("child request has no user message")?;
                if index == 0 {
                    assert_eq!(content, "plan");
                    reply.send(json!({"role":"assistant","content":report})).map_err(|_| "planner dropped")?;
                } else {
                    prompts.push(content.clone());
                    reply.send(json!({"role":"assistant","content":content})).map_err(|_| "stage dropped")?;
                }
            }
            let raw = tokio::time::timeout(Duration::from_secs(10), task).await???;
            let shown: Value = serde_json::from_str(&raw)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((prompts, shown))
        };
        let run = run.await;
        stop.store(true, Ordering::Relaxed);
        let (prompts, shown) = run?;
        let (first, second, third) = (&prompts[0], &prompts[1], &prompts[2]);
        assert!(first.contains('X'), "stage 2 must receive the full report");
        assert!(second.contains('X') && third.contains('X'), "X must survive every handoff");
        for prompt in prompts {
            assert!(prompt.len() <= PROMPT_BYTES, "handoff prompt must respect the 16384-byte limit");
        }
        let rows = shown["results"].as_array().ok_or("orchestrate returned no results")?;
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|r| r["status"] == "done"));
        for row in rows {
            let result = row["result"].as_str().unwrap();
            assert!(result.len() <= 12000, "display result must respect the 12000-byte limit");
            assert!(result.contains("\n…\n"), "oversized report is clipped for display");
        }
        cleanup(store, dir);
        Ok(())
    }
}
