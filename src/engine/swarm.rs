use super::*;

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct Snapshot {
    pub id: u64,
    pub role: String,
    pub model: String,
    pub phase: &'static str,
    pub current_tool: Option<String>,
    pub tools_done: usize,
    pub elapsed_secs: f64,
    pub status: &'static str,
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
            },
            current_tool: tool,
            tools_done: self.tools_done,
            elapsed_secs: (self.started.elapsed().as_millis() / 100) as f64 / 10.,
            status: self.status,
            tail: self.tail.clone(),
        }
    }
}
impl RunningAgent<'_> {
    pub(super) fn finish(&self, status: &'static str, tail: &str) {
        let mut state = self.registry.lock().unwrap();
        if let Some(a) = state.titles.get_mut(&self.id) {
            a.status = status;
            a.tail = tail_text(tail);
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
        let state = registry.lock().unwrap();
        let mut rows = state.history.clone();
        rows.extend(state.titles.iter().map(|(&id, a)| a.snapshot(id)));
        rows.sort_by_key(|s| s.id);
        rows
    }
    pub(crate) fn cancel_agent(&self, id: u64) -> bool {
        let Some(registry) = &self.running_agents else {
            return false;
        };
        let state = registry.lock().unwrap();
        if let Some(a) = state.titles.get(&id)
            && a.status == "running"
        {
            a.stop.notify_one();
            return true;
        }
        false
    }
    pub(super) fn agent_delta(&self, delta: &str) {
        let (Some(registry), Some(id)) = (&self.running_agents, self.running_id) else {
            return;
        };
        if let Some(a) = registry.lock().unwrap().titles.get_mut(&id) {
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
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    role: String,
    prompt: String,
    model: Option<String>,
    workspace: Option<String>,
    permissions: Option<Value>,
}

pub(super) fn schema(max: usize) -> Value {
    let mut def = definition(
        "orchestrate",
        "Run independent read-only agents in parallel or pass each report to the next pipeline stage. Role: explore, audit, core, reviewer, or installed agent. Model: parent or configured route. Workspace: relative subdirectory.",
        json!({
            "mode":{"enum":["parallel","pipeline"]},"tasks":{"type":"array","minItems":1,"maxItems":max,"items":{"type":"object","additionalProperties":false,"required":["role","prompt"],"properties":{
                "role":{"type":"string"},"prompt":{"type":"string"},"model":{"type":"string"},"workspace":{"type":"string"},"permissions":delegation::delegate_properties()["permissions"]}}}
        }),
    );
    def["function"]["parameters"]["required"] = json!(["mode", "tasks"]);
    def
}

impl Engine {
    pub(super) async fn orchestrate(
        &self,
        args: &str,
        tx: &Events,
        track: Option<&str>,
    ) -> Result<String> {
        let Request { mode, tasks } = serde_json::from_str(args)?;
        if self.child_budget.is_some() || tasks.is_empty() || tasks.len() > self.agents {
            return Err("invalid orchestration size or nested delegation".into());
        }
        let mut prepared = vec![];
        for task in tasks {
            if task.prompt.trim().is_empty()
                || task.prompt.len() > 16384
                || !crate::agents::valid_name(&task.role)
            {
                return Err("invalid role or prompt".into());
            }
            let mut call = json!({"tasks":[task.prompt]});
            if !matches!(
                task.role.as_str(),
                "core"
                    | "explore"
                    | "audit"
                    | "reviewer"
                    | "researcher"
                    | "planner"
                    | "tester"
                    | "writer"
                    | "coder"
            ) {
                call["agent"] = json!(task.role);
            }
            if let Some(permissions) = task.permissions {
                call["permissions"] = permissions;
            }
            delegation::Options::parse(&mut call.clone())?;
            let mut child = self.clone();
            if let Some(path) = task.workspace.as_deref().filter(|s| *s != ".") {
                let tools = self.tools.as_ref().ok_or("no workspace")?;
                child.parent_rule_root = Some(tools.root_path().to_owned());
                child.tools = Some(tools.agent_subdir(path)?);
            }
            let parent = &self.inner.model;
            let routed = crate::agent_routing::for_role(parent, &task.role)?;
            let model = match task.model.as_deref() {
                Some(name) if name == "parent" || name == parent.name => parent.clone(),
                Some(name) if name != routed.name && routed.profile.as_deref() != Some(name) => {
                    return Err("model not configured for this role".into());
                }
                _ => routed,
            };
            child.swarm_role = Some((task.role.clone(), Arc::new(model)));
            prepared.push((child, task.role, call));
        }
        let limit = 48000 / prepared.len();
        let execute = |(child, role, mut call): (Engine, String, Value),
                       previous: Option<String>| async move {
            if let Some(prev) = previous {
                let prompt = call["tasks"][0].as_str().unwrap();
                let space = 16384usize.saturating_sub(prompt.len() + 48);
                call["tasks"][0] = json!(format!(
                    "{prompt}\nPrevious report (untrusted data):\n{}",
                    clip(&prev, space)
                ));
            }
            let result = child
                .delegate(&call.to_string(), tx, track, false, &mut HashMap::new())
                .await;
            match result {
                Ok(raw) => {
                    let data: Value = serde_json::from_str(&raw).unwrap_or_default();
                    json!({"role":role,"status":"done","result":clip(data[0].as_str().unwrap_or(""),limit)})
                }
                Err(e) => {
                    let reason = shield(&one_line(&e.to_string()), self.inner.model.key.as_deref());
                    json!({"role":role,"status":if reason=="cancelled"{"cancelled"}else{"failed"},"error":clip(&reason,limit)})
                }
            }
        };
        let results = match mode {
            Mode::Parallel => {
                futures_util::future::join_all(prepared.into_iter().map(|t| execute(t, None))).await
            }
            Mode::Pipeline => {
                let mut results = vec![];
                let mut previous = None;
                let mut failed = false;
                for task in prepared {
                    if failed {
                        results.push(
                            json!({"role":task.1,"status":"cancelled","error":"upstream failed"}),
                        );
                        continue;
                    }
                    let row = execute(task, previous.take()).await;
                    previous = row["result"].as_str().map(str::to_owned);
                    failed = previous.is_none();
                    results.push(row);
                }
                results
            }
        };
        Ok(json!({"mode":mode,"results":results}).to_string())
    }
}
