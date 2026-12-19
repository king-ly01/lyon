//! Persistent hybrid DAG workflow engine supporting `shell`, `agent`, and `approval` nodes,
//! unified sandbox enforcement, cycle detection, bounded wave concurrency, per-node timeouts,
//! per-node atomic state persistence, and resumable execution.
use crate::Result;
use crate::platform::Dir;
use crate::sandbox::SandboxPolicy;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_NODE_OUTPUT_BYTES: usize = 64 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 3600;
const DEFAULT_MAX_CONCURRENCY: usize = 4;
const MAX_CONCURRENCY_LIMIT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Shell,
    Agent,
    Approval,
}

impl NodeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Agent => "agent",
            Self::Approval => "approval",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "shell" => Ok(Self::Shell),
            "agent" | "llm" => Ok(Self::Agent),
            "approval" | "gate" => Ok(Self::Approval),
            other => Err(format!("unsupported workflow node kind: {other}").into()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct WorkflowSpec {
    pub name: String,
    pub max_concurrency: usize,
    pub nodes: Vec<WorkflowNode>,
}

#[derive(Clone, Debug)]
pub struct WorkflowNode {
    pub id: String,
    pub kind: NodeKind,
    pub depends_on: Vec<String>,
    pub command: String,
    pub prompt: String,
    pub agent: String,
    pub timeout_secs: u64,
    pub description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeStatus {
    Pending,
    Completed,
    Failed,
    AwaitingApproval,
}

impl NodeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::AwaitingApproval => "awaiting_approval",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "awaiting_approval" => Self::AwaitingApproval,
            _ => Self::Pending,
        }
    }
}

#[derive(Clone, Debug)]
pub struct NodeRunState {
    pub status: NodeStatus,
    pub output: String,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug)]
pub struct WorkflowRunState {
    pub run_id: String,
    pub name: String,
    pub workspace: String,
    pub sandbox_policy: SandboxPolicy,
    pub spec: WorkflowSpec,
    pub nodes: BTreeMap<String, NodeRunState>,
    pub updated_ms: u64,
}

pub fn workflows_root() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("lyon-rust").join("workflows");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join("lyon-rust")
                .join("workflows");
        }
    }
    PathBuf::from(".lyon").join("workflows")
}

fn canonical_ws(p: &Path) -> String {
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .display()
        .to_string()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_policy(raw: &str) -> SandboxPolicy {
    match raw {
        "off" => SandboxPolicy::Off,
        "read-only" => SandboxPolicy::ReadOnly,
        _ => SandboxPolicy::WorkspaceWrite,
    }
}

fn utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn truncate_output(s: &str) -> String {
    if s.len() <= MAX_NODE_OUTPUT_BYTES {
        return s.to_string();
    }
    format!("{}...[truncated]", utf8_prefix(s, MAX_NODE_OUTPUT_BYTES))
}

fn expand_dep_templates(template: &str, deps: &BTreeMap<String, String>) -> String {
    let mut out = template.to_string();
    for (id, val) in deps {
        let placeholder = format!("{{{{dep.{id}}}}}");
        if out.contains(&placeholder) {
            out = out.replace(&placeholder, utf8_prefix(val, 4096));
        }
    }
    out
}

pub fn parse_spec_json(raw: &str) -> Result<WorkflowSpec> {
    let val: Value = serde_json::from_str(raw)?;
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unnamed-workflow")
        .to_string();
    let max_concurrency = val
        .get("max_concurrency")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_CONCURRENCY_LIMIT))
        .unwrap_or(DEFAULT_MAX_CONCURRENCY);
    let arr = val
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or("workflow JSON must contain a 'nodes' array")?;
    let mut nodes = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or("workflow node missing 'id'")?
            .to_string();
        let kind = NodeKind::parse(item.get("kind").and_then(Value::as_str).unwrap_or("shell"))?;
        let command = item
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let prompt = item
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let agent = item
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let timeout_secs = item
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .map(|t| t.clamp(1, MAX_TIMEOUT_SECS))
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if kind == NodeKind::Shell && command.trim().is_empty() {
            return Err(format!("shell workflow node '{id}' missing 'command'").into());
        }
        if kind == NodeKind::Agent && prompt.trim().is_empty() {
            return Err(format!("agent workflow node '{id}' missing 'prompt'").into());
        }
        let depends_on = item
            .get("depends_on")
            .and_then(Value::as_array)
            .map(|deps| {
                deps.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        nodes.push(WorkflowNode {
            id,
            kind,
            depends_on,
            command,
            prompt,
            agent,
            timeout_secs,
            description,
        });
    }
    Ok(WorkflowSpec {
        name,
        max_concurrency,
        nodes,
    })
}

fn spec_to_value(spec: &WorkflowSpec) -> Value {
    let nodes: Vec<Value> = spec
        .nodes
        .iter()
        .map(|n| {
            json!({
                "id": n.id,
                "kind": n.kind.as_str(),
                "depends_on": n.depends_on,
                "command": n.command,
                "prompt": n.prompt,
                "agent": n.agent,
                "timeout_secs": n.timeout_secs,
                "description": n.description,
            })
        })
        .collect();
    json!({
        "name": spec.name,
        "max_concurrency": spec.max_concurrency,
        "nodes": nodes
    })
}

/// Validates DAG structure and returns topological execution waves.
pub fn topological_waves(spec: &WorkflowSpec) -> Result<Vec<Vec<String>>> {
    if spec.nodes.is_empty() {
        return Err("workflow has no nodes".into());
    }
    let mut ids = BTreeSet::new();
    let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for n in &spec.nodes {
        if n.id.trim().is_empty() {
            return Err("workflow node id cannot be empty".into());
        }
        if !ids.insert(n.id.clone()) {
            return Err(format!("duplicate workflow node id: {}", n.id).into());
        }
        indegree.insert(n.id.clone(), 0);
        dependents.entry(n.id.clone()).or_default();
    }
    for n in &spec.nodes {
        for dep in &n.depends_on {
            if !ids.contains(dep) {
                return Err(format!("node '{}' depends on unknown node '{dep}'", n.id).into());
            }
            *indegree.get_mut(&n.id).unwrap() += 1;
            dependents.entry(dep.clone()).or_default().push(n.id.clone());
        }
    }

    let mut queue: VecDeque<String> = indegree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut waves = Vec::new();
    let mut visited = 0usize;

    while !queue.is_empty() {
        let mut wave = Vec::with_capacity(queue.len());
        while let Some(id) = queue.pop_front() {
            wave.push(id);
        }
        wave.sort();
        visited += wave.len();
        let mut next = Vec::new();
        for id in &wave {
            if let Some(children) = dependents.get(id) {
                for child in children {
                    let deg = indegree.get_mut(child).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        next.push(child.clone());
                    }
                }
            }
        }
        next.sort();
        for id in next {
            queue.push_back(id);
        }
        waves.push(wave);
    }

    if visited != spec.nodes.len() {
        return Err("workflow cycle detected".into());
    }
    Ok(waves)
}

pub fn save_run(dir: &Path, state: &WorkflowRunState) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut nodes_map = Map::new();
    for (id, st) in &state.nodes {
        nodes_map.insert(
            id.clone(),
            json!({
                "status": st.status.as_str(),
                "output": st.output,
                "elapsed_ms": st.elapsed_ms,
            }),
        );
    }
    let payload = json!({
        "run_id": state.run_id,
        "name": state.name,
        "workspace": state.workspace,
        "sandbox_policy": state.sandbox_policy.label(),
        "spec": spec_to_value(&state.spec),
        "nodes": nodes_map,
        "updated_ms": state.updated_ms,
    });
    let path = dir.join(format!("{}.json", state.run_id));
    let tmp = dir.join(format!("{}.json.tmp", state.run_id));
    fs::write(&tmp, serde_json::to_string_pretty(&payload)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

pub fn load_run(dir: &Path, run_id: &str) -> Result<WorkflowRunState> {
    let path = dir.join(format!("{run_id}.json"));
    let raw = fs::read_to_string(&path)?;
    let val: Value = serde_json::from_str(&raw)?;
    let spec_val = val.get("spec").ok_or("missing spec in workflow run")?;
    let spec = parse_spec_json(&spec_val.to_string())?;
    let mut nodes = BTreeMap::new();
    if let Some(obj) = val.get("nodes").and_then(Value::as_object) {
        for (id, st) in obj {
            nodes.insert(
                id.clone(),
                NodeRunState {
                    status: NodeStatus::parse(
                        st.get("status").and_then(Value::as_str).unwrap_or("pending"),
                    ),
                    output: st
                        .get("output")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    elapsed_ms: st.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0),
                },
            );
        }
    }
    Ok(WorkflowRunState {
        run_id: val
            .get("run_id")
            .and_then(Value::as_str)
            .unwrap_or(run_id)
            .to_string(),
        name: val
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&spec.name)
            .to_string(),
        workspace: val
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        sandbox_policy: parse_policy(
            val.get("sandbox_policy")
                .and_then(Value::as_str)
                .unwrap_or("workspace-write"),
        ),
        spec,
        nodes,
        updated_ms: val.get("updated_ms").and_then(Value::as_u64).unwrap_or(0),
    })
}

pub fn list_runs(dir: &Path) -> Vec<WorkflowRunState> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut runs = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            if let Ok(run) = load_run(dir, stem) {
                runs.push(run);
            }
        }
    }
    runs.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
    runs
}

/// Marks an `AwaitingApproval` node as approved (`Completed`) and persists state.
pub fn approve_node(
    dir: &Path,
    run_id: &str,
    node_id: &str,
    expected_cwd: &Path,
) -> Result<WorkflowRunState> {
    let mut state = load_run(dir, run_id)?;
    let want_ws = canonical_ws(expected_cwd);
    if !state.workspace.is_empty() && state.workspace != want_ws {
        return Err(format!(
            "workflow '{}' belongs to workspace '{}'; refusing cross-workspace approve from '{}'",
            run_id, state.workspace, want_ws
        )
        .into());
    }
    let Some(entry) = state.nodes.get_mut(node_id) else {
        return Err(format!("workflow node '{node_id}' not found in run '{run_id}'").into());
    };
    if entry.status != NodeStatus::AwaitingApproval {
        return Err(format!(
            "workflow node '{node_id}' is not awaiting approval (status: {})",
            entry.status.as_str()
        )
        .into());
    }
    entry.status = NodeStatus::Completed;
    entry.output = "approved".to_string();
    state.updated_ms = now_ms();
    save_run(dir, &state)?;
    Ok(state)
}

fn drain_bounded<R: Read>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        if out.len() < limit {
            let take = (limit - out.len()).min(n);
            out.extend_from_slice(&buf[..take]);
        }
    }
    out
}

fn run_command_with_timeout(
    mut cmd: std::process::Command,
    timeout: Duration,
) -> std::io::Result<(bool, String)> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let limit = MAX_NODE_OUTPUT_BYTES + 1024;
    let out_handle = child
        .stdout
        .take()
        .map(|r| std::thread::spawn(move || drain_bounded(r, limit)));
    let err_handle = child
        .stderr
        .take()
        .map(|r| std::thread::spawn(move || drain_bounded(r, limit)));

    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            let stdout = out_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            let stderr = err_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            let mut text = String::from_utf8_lossy(&stdout).to_string();
            let err = String::from_utf8_lossy(&stderr);
            if !err.trim().is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&err);
            }
            return Ok((status.success(), text));
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Ok((
                false,
                format!("workflow node timed out after {}s", timeout.as_secs()),
            ));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

pub fn execute_or_resume(
    dir: &Path,
    run_id: &str,
    spec: WorkflowSpec,
    cwd: &Path,
    policy: SandboxPolicy,
) -> Result<WorkflowRunState> {
    execute_or_resume_with_runner(dir, run_id, spec, cwd, policy, None)
}

/// Executes a hybrid DAG (`shell`, `agent`, `approval`) under `policy`, respecting
/// `spec.max_concurrency`, per-node `timeout_secs`, and per-node atomic persistence.
pub fn execute_or_resume_with_runner(
    dir: &Path,
    run_id: &str,
    spec: WorkflowSpec,
    cwd: &Path,
    policy: SandboxPolicy,
    agent_runner: Option<&(dyn Fn(&WorkflowNode, &str) -> Result<String> + Sync)>,
) -> Result<WorkflowRunState> {
    let waves = topological_waves(&spec)?;
    let pinned_dir = Dir::open_absolute(cwd)?;
    let max_conc = spec.max_concurrency.clamp(1, MAX_CONCURRENCY_LIMIT);
    let node_map: BTreeMap<String, WorkflowNode> = spec
        .nodes
        .iter()
        .cloned()
        .map(|n| (n.id.clone(), n))
        .collect();

    let mut initial = load_run(dir, run_id).unwrap_or_else(|_| {
        let mut nodes = BTreeMap::new();
        for n in &spec.nodes {
            nodes.insert(
                n.id.clone(),
                NodeRunState {
                    status: NodeStatus::Pending,
                    output: String::new(),
                    elapsed_ms: 0,
                },
            );
        }
        WorkflowRunState {
            run_id: run_id.to_string(),
            name: spec.name.clone(),
            workspace: canonical_ws(cwd),
            sandbox_policy: policy,
            spec: spec.clone(),
            nodes,
            updated_ms: now_ms(),
        }
    });

    // Never escalate permissions on resume: always enforce the stricter policy.
    let effective_policy = std::cmp::max(policy, initial.sandbox_policy);
    initial.sandbox_policy = effective_policy;
    let want_ws = canonical_ws(cwd);
    if initial.workspace.is_empty() {
        initial.workspace = want_ws;
    } else if initial.workspace != want_ws {
        return Err(format!(
            "workflow '{}' belongs to workspace '{}'; refusing cross-workspace resume from '{}'",
            run_id, initial.workspace, want_ws
        )
        .into());
    }

    let shared = Mutex::new(initial);

    for wave in waves {
        let (to_run, dep_outputs): (Vec<WorkflowNode>, BTreeMap<String, String>) = {
            let guard = shared.lock().unwrap();
            let pending = wave
                .iter()
                .filter(|id| {
                    guard
                        .nodes
                        .get(*id)
                        .map(|s| s.status != NodeStatus::Completed)
                        .unwrap_or(true)
                })
                .filter_map(|id| node_map.get(id).cloned())
                .collect();
            let outputs = guard
                .nodes
                .iter()
                .filter(|(_, s)| s.status == NodeStatus::Completed)
                .map(|(k, s)| (k.clone(), s.output.clone()))
                .collect();
            (pending, outputs)
        };

        if to_run.is_empty() {
            continue;
        }

        let wave_halted = Mutex::new(false);
        let save_err: Mutex<Option<String>> = Mutex::new(None);

        for chunk in to_run.chunks(max_conc) {
            std::thread::scope(|s| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|node| {
                        let shared_ref = &shared;
                        let halted_ref = &wave_halted;
                        let save_err_ref = &save_err;
                        let pinned_ref = &pinned_dir;
                        let dep_ref = &dep_outputs;
                        s.spawn(move || {
                            let start = Instant::now();
                            let node_state = match node.kind {
                                NodeKind::Approval => NodeRunState {
                                    status: NodeStatus::AwaitingApproval,
                                    output: if node.description.is_empty() {
                                        "awaiting manual approval".to_string()
                                    } else {
                                        node.description.clone()
                                    },
                                    elapsed_ms: 0,
                                },
                                NodeKind::Agent => {
                                    let rendered_prompt =
                                        expand_dep_templates(&node.prompt, dep_ref);
                                    match agent_runner {
                                        Some(runner) => match runner(node, &rendered_prompt) {
                                            Ok(out) => NodeRunState {
                                                status: NodeStatus::Completed,
                                                output: truncate_output(out.trim()),
                                                elapsed_ms: start.elapsed().as_millis() as u64,
                                            },
                                            Err(e) => NodeRunState {
                                                status: NodeStatus::Failed,
                                                output: e.to_string(),
                                                elapsed_ms: start.elapsed().as_millis() as u64,
                                            },
                                        },
                                        None => NodeRunState {
                                            status: NodeStatus::Failed,
                                            output: "agent runner unavailable (no active model configured)".to_string(),
                                            elapsed_ms: start.elapsed().as_millis() as u64,
                                        },
                                    }
                                }
                                NodeKind::Shell => {
                                    let cmd_res = effective_policy.shell(
                                        &node.command,
                                        (cwd, pinned_ref),
                                        std::iter::empty(),
                                    );
                                    match cmd_res {
                                        Ok(mut cmd) => {
                                            for dep in &node.depends_on {
                                                if let Some(val) = dep_ref.get(dep) {
                                                    let key = format!(
                                                        "LYON_WF_DEP_{}",
                                                        dep.chars()
                                                            .map(|c| if c.is_ascii_alphanumeric() {
                                                                c.to_ascii_uppercase()
                                                            } else {
                                                                '_'
                                                            })
                                                            .collect::<String>()
                                                    );
                                                    cmd.env(key, utf8_prefix(val, 4096));
                                                }
                                            }
                                            let timeout = Duration::from_secs(
                                                node.timeout_secs.clamp(1, MAX_TIMEOUT_SECS),
                                            );
                                            match run_command_with_timeout(cmd, timeout) {
                                                Ok((ok, text)) => NodeRunState {
                                                    status: if ok {
                                                        NodeStatus::Completed
                                                    } else {
                                                        NodeStatus::Failed
                                                    },
                                                    output: truncate_output(text.trim()),
                                                    elapsed_ms: start.elapsed().as_millis() as u64,
                                                },
                                                Err(e) => NodeRunState {
                                                    status: NodeStatus::Failed,
                                                    output: e.to_string(),
                                                    elapsed_ms: start.elapsed().as_millis() as u64,
                                                },
                                            }
                                        }
                                        Err(e) => NodeRunState {
                                            status: NodeStatus::Failed,
                                            output: e.to_string(),
                                            elapsed_ms: start.elapsed().as_millis() as u64,
                                        },
                                    }
                                }
                            };

                            if matches!(
                                node_state.status,
                                NodeStatus::Failed | NodeStatus::AwaitingApproval
                            ) {
                                *halted_ref.lock().unwrap() = true;
                            }
                            let mut guard = shared_ref.lock().unwrap();
                            guard.nodes.insert(node.id.clone(), node_state);
                            guard.updated_ms = now_ms();
                            if let Err(e) = save_run(dir, &guard) {
                                let mut slot = save_err_ref.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(format!("failed to persist workflow state: {e}"));
                                }
                            }
                        })
                    })
                    .collect();
                for h in handles {
                    let _ = h.join();
                }
            });
            if save_err.lock().unwrap().is_some() {
                break;
            }
        }

        if let Some(msg) = save_err.into_inner().unwrap() {
            return Err(msg.into());
        }
        if *wave_halted.lock().unwrap() {
            return Ok(shared.into_inner().unwrap());
        }
    }
    Ok(shared.into_inner().unwrap())
}

pub fn format_run(state: &WorkflowRunState) -> String {
    let done = state
        .nodes
        .values()
        .filter(|n| n.status == NodeStatus::Completed)
        .count();
    let failed = state
        .nodes
        .values()
        .filter(|n| n.status == NodeStatus::Failed)
        .count();
    let awaiting: Vec<&String> = state
        .nodes
        .iter()
        .filter(|(_, n)| n.status == NodeStatus::AwaitingApproval)
        .map(|(id, _)| id)
        .collect();
    let mut suffix = String::new();
    if failed > 0 {
        suffix.push_str(&format!(
            " · {failed} 失败（可用 /workflow resume {} 恢复）",
            state.run_id
        ));
    }
    if !awaiting.is_empty() {
        suffix.push_str(&format!(
            " · 待审批：{}（用 /workflow approve {} <node_id> 放行）",
            awaiting
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            state.run_id
        ));
    }
    let mut out = format!(
        "Workflow {} [run_id: {} · sandbox: {}] · {}/{} 完成{suffix}\n",
        state.name,
        state.run_id,
        state.sandbox_policy.label(),
        done,
        state.nodes.len(),
    );
    for (id, st) in &state.nodes {
        let icon = match st.status {
            NodeStatus::Completed => "✓",
            NodeStatus::Failed => "✗",
            NodeStatus::AwaitingApproval => "⏸",
            NodeStatus::Pending => "○",
        };
        out.push_str(&format!("  {icon} {id} ({}ms)\n", st.elapsed_ms));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_node(id: &str, deps: Vec<&str>, command: &str) -> WorkflowNode {
        WorkflowNode {
            id: id.into(),
            kind: NodeKind::Shell,
            depends_on: deps.into_iter().map(ToOwned::to_owned).collect(),
            command: command.into(),
            prompt: String::new(),
            agent: String::new(),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            description: String::new(),
        }
    }

    #[test]
    fn dag_rejects_cycles_and_resumes_skipping_completed_nodes() -> Result<()> {
        let cyclic = WorkflowSpec {
            name: "cycle".into(),
            max_concurrency: 4,
            nodes: vec![
                shell_node("a", vec!["b"], "echo a"),
                shell_node("b", vec!["a"], "echo b"),
            ],
        };
        assert!(topological_waves(&cyclic).is_err());

        let base = std::env::temp_dir().join(format!("lyon-wf-test-{}", now_ms()));
        let dir = base.join("runs");
        let work = base.join("work");
        fs::create_dir_all(&work)?;
        let marker = work.join("step1.count");
        let spec = WorkflowSpec {
            name: "build-and-test".into(),
            max_concurrency: 2,
            nodes: vec![
                shell_node("step1", vec![], &format!("printf x >> {}", marker.display())),
                shell_node("step2", vec!["step1"], "test -f ready.flag"),
            ],
        };
        let r1 = execute_or_resume(&dir, "run-1", spec.clone(), &work, SandboxPolicy::Off)?;
        assert_eq!(r1.nodes["step1"].status, NodeStatus::Completed);
        assert_eq!(r1.nodes["step2"].status, NodeStatus::Failed);
        assert_eq!(fs::read_to_string(&marker)?, "x");

        fs::write(work.join("ready.flag"), "ok")?;
        let r2 = execute_or_resume(&dir, "run-1", spec, &work, SandboxPolicy::Off)?;
        assert_eq!(r2.nodes["step1"].status, NodeStatus::Completed);
        assert_eq!(r2.nodes["step2"].status, NodeStatus::Completed);
        assert_eq!(fs::read_to_string(&marker)?, "x");

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn workflow_respects_read_only_sandbox() -> Result<()> {
        if !SandboxPolicy::landlock_available() {
            return Ok(());
        }
        let base = std::env::temp_dir().join(format!("lyon-wf-ro-{}", now_ms()));
        let dir = base.join("runs");
        let work = base.join("work");
        fs::create_dir_all(&work)?;
        let spec = WorkflowSpec {
            name: "ro-check".into(),
            max_concurrency: 2,
            nodes: vec![shell_node("write_attempt", vec![], "touch blocked.txt")],
        };
        let r = execute_or_resume(&dir, "ro-1", spec, &work, SandboxPolicy::ReadOnly)?;
        assert_eq!(r.nodes["write_attempt"].status, NodeStatus::Failed);
        assert!(!work.join("blocked.txt").exists());
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn workflow_utf8_dep_truncation_and_save_error_reporting() -> Result<()> {
        let chinese = "中".repeat(2000);
        let pref = utf8_prefix(&chinese, 4096);
        assert!(pref.len() <= 4096);
        assert!(std::str::from_utf8(pref.as_bytes()).is_ok());

        let base = std::env::temp_dir().join(format!("lyon-wf-edge-{}", now_ms()));
        let dir = base.join("runs");
        let work = base.join("work");
        fs::create_dir_all(&work)?;
        let spec = WorkflowSpec {
            name: "utf8-dep".into(),
            max_concurrency: 2,
            nodes: vec![
                shell_node("up", vec![], r#"python3 -c 'print("中"*2000)'"#),
                shell_node("down", vec!["up"], r#"test -n "$LYON_WF_DEP_UP""#),
            ],
        };
        let r = execute_or_resume(&dir, "utf8-1", spec, &work, SandboxPolicy::Off)?;
        assert_eq!(r.nodes["up"].status, NodeStatus::Completed);
        assert_eq!(r.nodes["down"].status, NodeStatus::Completed);

        let bad_dir = base.join("not-a-dir");
        fs::write(&bad_dir, "file")?;
        let spec2 = WorkflowSpec {
            name: "save-err".into(),
            max_concurrency: 1,
            nodes: vec![shell_node("n1", vec![], "echo ok")],
        };
        assert!(execute_or_resume(&bad_dir, "err-1", spec2, &work, SandboxPolicy::Off).is_err());
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn hybrid_dag_supports_agent_approval_and_timeout() -> Result<()> {
        let base = std::env::temp_dir().join(format!("lyon-wf-hybrid-{}", now_ms()));
        let dir = base.join("runs");
        let work = base.join("work");
        fs::create_dir_all(&work)?;

        let spec = WorkflowSpec {
            name: "hybrid-pipeline".into(),
            max_concurrency: 2,
            nodes: vec![
                shell_node("gather", vec![], "echo hello-dag"),
                WorkflowNode {
                    id: "review".into(),
                    kind: NodeKind::Agent,
                    depends_on: vec!["gather".into()],
                    command: String::new(),
                    prompt: "Review output: {{dep.gather}}".into(),
                    agent: "reviewer".into(),
                    timeout_secs: 30,
                    description: "agent review".into(),
                },
                WorkflowNode {
                    id: "gate".into(),
                    kind: NodeKind::Approval,
                    depends_on: vec!["review".into()],
                    command: String::new(),
                    prompt: String::new(),
                    agent: String::new(),
                    timeout_secs: 30,
                    description: "approve deploy".into(),
                },
                shell_node("deploy", vec!["gate"], "echo deployed"),
            ],
        };

        let runner = |node: &WorkflowNode, prompt: &str| -> Result<String> {
            assert_eq!(node.agent, "reviewer");
            assert_eq!(prompt, "Review output: hello-dag");
            Ok("LGTM".into())
        };

        let r1 = execute_or_resume_with_runner(
            &dir,
            "hyb-1",
            spec.clone(),
            &work,
            SandboxPolicy::Off,
            Some(&runner),
        )?;
        assert_eq!(r1.nodes["gather"].status, NodeStatus::Completed);
        assert_eq!(r1.nodes["review"].status, NodeStatus::Completed);
        assert_eq!(r1.nodes["review"].output, "LGTM");
        assert_eq!(r1.nodes["gate"].status, NodeStatus::AwaitingApproval);
        assert_eq!(r1.nodes["deploy"].status, NodeStatus::Pending);

        // Approve gate and resume
        approve_node(&dir, "hyb-1", "gate", &work)?;
        let r2 = execute_or_resume_with_runner(
            &dir,
            "hyb-1",
            spec,
            &work,
            SandboxPolicy::Off,
            Some(&runner),
        )?;
        assert_eq!(r2.nodes["deploy"].status, NodeStatus::Completed);
        assert_eq!(r2.nodes["deploy"].output, "deployed");

        // Timeout test
        let mut slow = shell_node("slow", vec![], "sleep 5");
        slow.timeout_secs = 1;
        let t_spec = WorkflowSpec {
            name: "timeout-check".into(),
            max_concurrency: 1,
            nodes: vec![slow],
        };
        let rt = execute_or_resume(&dir, "to-1", t_spec, &work, SandboxPolicy::Off)?;
        assert_eq!(rt.nodes["slow"].status, NodeStatus::Failed);
        assert!(rt.nodes["slow"].output.contains("timed out"));

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn workflow_refuses_cross_workspace_and_drains_large_output() -> Result<()> {
        let base = std::env::temp_dir().join(format!("lyon-wf-p0-{}", now_ms()));
        let dir = base.join("runs");
        let ws_a = base.join("ws_a");
        let ws_b = base.join("ws_b");
        fs::create_dir_all(&ws_a)?;
        fs::create_dir_all(&ws_b)?;

        // 1. Cross-workspace resume & approve must be refused
        let spec = WorkflowSpec {
            name: "ws-bound".into(),
            max_concurrency: 1,
            nodes: vec![WorkflowNode {
                id: "gate".into(),
                kind: NodeKind::Approval,
                depends_on: vec![],
                command: String::new(),
                prompt: String::new(),
                agent: String::new(),
                timeout_secs: 10,
                description: "gate".into(),
            }],
        };
        let r1 = execute_or_resume(&dir, "ws-1", spec.clone(), &ws_a, SandboxPolicy::Off)?;
        assert_eq!(r1.nodes["gate"].status, NodeStatus::AwaitingApproval);
        assert!(approve_node(&dir, "ws-1", "gate", &ws_b).is_err());
        assert!(execute_or_resume(&dir, "ws-1", spec, &ws_b, SandboxPolicy::Off).is_err());

        // 2. Large output (>150 KiB, well above 64 KiB OS pipe buffer) must NOT deadlock
        let big_spec = WorkflowSpec {
            name: "big-out".into(),
            max_concurrency: 1,
            nodes: vec![shell_node("flood", vec![], r#"python3 -c 'print("A"*160000)'"#)],
        };
        let mut big_node = big_spec.nodes[0].clone();
        big_node.timeout_secs = 5;
        let r2 = execute_or_resume(
            &dir,
            "big-1",
            WorkflowSpec {
                name: "big-out".into(),
                max_concurrency: 1,
                nodes: vec![big_node],
            },
            &ws_a,
            SandboxPolicy::Off,
        )?;
        assert_eq!(r2.nodes["flood"].status, NodeStatus::Completed);
        assert!(r2.nodes["flood"].output.ends_with("...[truncated]"));

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
