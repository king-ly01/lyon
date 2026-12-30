//! Persistent hybrid DAG workflow engine supporting `shell`, `agent`, and `approval` nodes,
//! unified sandbox enforcement, cycle detection, bounded wave concurrency, per-node timeouts,
//! per-node atomic state persistence, and resumable execution.
use crate::Result;
use crate::permissions::{Level, Permissions, rules};
use sha2::{Digest, Sha256};
use crate::tools::Tools;
use crate::sandbox::SandboxPolicy;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use tokio::io::{AsyncRead, AsyncReadExt};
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

pub fn workflows_root() -> Result<PathBuf> {
    let config = crate::platform::config_root()?;
    if !config.is_absolute() { return Err("workflow configuration needs an absolute home directory".into()); }
    Ok(config.join("workflows"))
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

fn dependency_key(id: &str) -> String {
    let suffix: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("LYON_WF_DEP_{suffix}")
}
fn expand_dep_templates(template: &str, deps: &BTreeMap<String, String>) -> String {
    // Scan only the template; dependency output is opaque, never a second template.
    let mut rest = template;
    let mut out = String::with_capacity(rest.len());
    while let Some((prefix, key)) = rest.split_once("{{dep.") {
        out.push_str(prefix);
        let Some((id, tail)) = key.split_once("}}") else {
            out.push_str("{{dep.");
            rest = key;
            break;
        };
        if let Some(value) = deps.get(id) {
            out.push_str(utf8_prefix(value, 4096));
            rest = tail;
        } else {
            out.push_str("{{dep.");
            out.push_str(id);
            out.push_str("}}");
            rest = tail;
        }
    }
    out.push_str(rest);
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
        if n.id.is_empty() || n.id.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("workflow node id must be a single printable word".into());
        }
        if !ids.insert(n.id.clone()) {
            return Err(format!("duplicate workflow node id: {}", n.id).into());
        }
        indegree.insert(n.id.clone(), 0);
        dependents.entry(n.id.clone()).or_default();
    }
    for n in &spec.nodes {
        let mut keys = BTreeSet::new();
        for dep in &n.depends_on {
            if n.kind == NodeKind::Shell && !keys.insert(dependency_key(dep)) {
                return Err(format!("ambiguous dependency environment for '{}'", n.id).into());
            }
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

// Persisting a rewritten command would make resume execute a different workflow.
// Reject credentials in the spec before dispatch, rather than altering the spec.
fn validate_persistence(spec: &WorkflowSpec) -> Result<()> {
    let clean = |value: &str| crate::store::redact_output(value) == value;
    if !clean(&spec.name) || spec.nodes.iter().any(|n| {
        [&n.id, &n.command, &n.prompt, &n.agent, &n.description].iter().any(|v| !clean(v))
            || n.depends_on.iter().any(|v| !clean(v))
    }) {
        return Err("workflow contains a credential; use an external credential reference".into());
    }
    Ok(())
}

pub fn save_run(dir: &Path, state: &WorkflowRunState) -> Result<()> {
    validate_persistence(&state.spec)?;
    let mut nodes_map = Map::new();
    for (id, st) in &state.nodes {
        nodes_map.insert(
            id.clone(),
            json!({
                "status": st.status.as_str(),
                "output": crate::store::redact_output(&st.output),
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
    crate::platform::atomic_config(&run_path(dir, &state.run_id)?, &serde_json::to_vec_pretty(&payload)?)
}

fn run_path(dir: &Path, id: &str) -> Result<PathBuf> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("invalid workflow run ID".into());
    }
    Ok(std::path::absolute(dir)?.join(format!("{id}.json")))
}

pub fn load_run(dir: &Path, run_id: &str) -> Result<WorkflowRunState> {
    let file = crate::platform::open_absolute(&run_path(dir, run_id)?)?;
    let val: Value = serde_json::from_reader(file)?;
    if val["run_id"] != run_id {
        return Err("workflow run ID mismatch".into());
    }
    let spec_val = val.get("spec").ok_or("missing spec in workflow run")?;
    let spec = parse_spec_json(&spec_val.to_string())?;
    let mut nodes = BTreeMap::new();
    if let Some(obj) = val.get("nodes").and_then(Value::as_object) {
        for (id, st) in obj {
            nodes.insert(
                id.clone(),
                NodeRunState {
                    status: NodeStatus::parse(
                        st.get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("pending"),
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
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            && let Ok(run) = load_run(dir, stem) {
                runs.push(run);
            }
    }
    runs.sort_by_key(|run| std::cmp::Reverse(run.updated_ms));
    runs
}

pub(crate) fn access(root: &Path, base: Level, tool: &str, args: Value) -> Result<Level> {
    if base == Level::Deny {
        return Ok(Level::Deny);
    }
    let args = args.to_string();
    // Prefix rules apply to shell nodes by word; only the exact target is ever storable.
    let call = rules::Call::new(tool, &args, rules::target(tool, &args));
    Ok(call.resolve(Some(root))?.unwrap_or(base))
}

fn shell_access(root: &Path, level: Level, node: &WorkflowNode) -> Result<Level> {
    let access = access(root, level, "shell", json!({"command": node.command}))?;
    if access == Level::Deny {
        return Err(format!("工作流节点 {} 被 shell 权限拒绝", node.id).into());
    }
    Ok(access)
}

// Bind a one-shot confirmation to the exact invocation shown before returning to the TUI.
fn confirmation(state: &WorkflowRunState, node: &WorkflowNode) -> String {
    let deps: Vec<_> = node
        .depends_on
        .iter()
        .map(|id| {
            (
                id,
                state.nodes.get(id).map(|s| utf8_prefix(&s.output, 4096)),
            )
        })
        .collect();
    let input = json!([state.workspace, state.run_id, node.id, node.command, deps]);
    format!("{:x}", Sha256::digest(input.to_string()))[..24].to_owned()
}

async fn drain_bounded(mut reader: impl AsyncRead + Unpin) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut cut = false;
    let limit = MAX_NODE_OUTPUT_BYTES + 1024;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok((out, cut));
        }
        let take = limit.saturating_sub(out.len()).min(n);
        cut |= take < n;
        out.extend_from_slice(&buf[..take]);
    }
}

fn run_command_with_timeout(
    mut cmd: tokio::process::Command,
    timeout: Duration,
) -> std::io::Result<(bool, String)> {
    // Each node already runs on its own scoped worker. Bound pipe draining as well
    // as wait(): a descendant may keep stdout open after the shell exits.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        crate::platform::own_group(&mut cmd);
        let mut child = cmd.spawn()?;
        let _group = crate::platform::Group::of(&child)
            .ok_or_else(|| std::io::Error::other("missing workflow process group"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("missing stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| std::io::Error::other("missing stderr"))?;
        let result = tokio::time::timeout(timeout, async {
            tokio::try_join!(drain_bounded(stdout), drain_bounded(stderr), child.wait())
        })
        .await;
        let Ok(output) = result else {
            return Ok((
                false,
                format!("workflow node timed out after {}s", timeout.as_secs()),
            ));
        };
        let ((stdout, stdout_cut), (stderr, stderr_cut), status) = output?;
        let mut text = crate::tools::decode_shell_bytes_cut(&stdout, stdout_cut);
        let err = crate::tools::decode_shell_bytes_cut(&stderr, stderr_cut);
        if !err.trim().is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&err);
        }
        Ok((status.success(), text))
    })
}

pub(crate) fn new_run(spec: WorkflowSpec, cwd: &Path, policy: SandboxPolicy) -> WorkflowRunState {
    let nodes = spec
        .nodes
        .iter()
        .map(|n| {
            (
                n.id.clone(),
                NodeRunState {
                    status: NodeStatus::Pending,
                    output: String::new(),
                    elapsed_ms: 0,
                },
            )
        })
        .collect();
    WorkflowRunState {
        run_id: format!(
            "wf-{}-{}-{}",
            now_ms(),
            std::process::id(),
            crate::platform::serial()
        ),
        name: spec.name.clone(),
        workspace: canonical_ws(cwd),
        sandbox_policy: policy,
        spec,
        nodes,
        updated_ms: now_ms(),
    }
}

// The runner must yield on I/O. Owning its future here lets timeout cancel it
// before state is saved, rather than detaching work from a failed node.
type AgentFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + 'a>>;
type AgentRunner<'a> = dyn Fn(&WorkflowNode, &str) -> AgentFuture<'static> + Sync + 'a;

fn run_agent(node: &WorkflowNode, prompt: &str, runner: &AgentRunner<'_>) -> Result<String> {
    let timeout = Duration::from_secs(node.timeout_secs.clamp(1, MAX_TIMEOUT_SECS));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(timeout, runner(node, prompt))
                .await
                .map_err(|_| format!("agent timed out after {}s", timeout.as_secs()))?
        })
}

/// Check and execute the same snapshot. No approval channel is polled on the terminal thread.
pub(crate) fn execute(
    dir: &Path,
    mut initial: WorkflowRunState,
    cwd: &Path,
    policy: Permissions,
    approval: Option<(&str, Option<&str>)>,
    agent_runner: Option<&AgentRunner<'_>>,
) -> Result<WorkflowRunState> {
    let effective_policy = policy.effective_sandbox().max(initial.sandbox_policy);
    if effective_policy == SandboxPolicy::ReadOnly {
        return Err("plan 或只读模式下仅可查看工作流".into());
    }
    if initial.workspace != canonical_ws(cwd) {
        return Err("refusing cross-workspace workflow execution".into());
    }
    initial.sandbox_policy = effective_policy;
    let spec = &initial.spec;
    validate_persistence(spec)?;
    let waves = topological_waves(spec)?;
    let max_conc = spec.max_concurrency.clamp(1, MAX_CONCURRENCY_LIMIT);
    let node_map: BTreeMap<_, _> = spec
        .nodes
        .iter()
        .cloned()
        .map(|n| (n.id.clone(), n))
        .collect();
    // Reject the whole request before committing a gate or running a sibling.
    for node in &spec.nodes {
        let st = initial
            .nodes
            .get(&node.id)
            .ok_or("missing workflow node state")?;
        if node.kind == NodeKind::Shell && st.status != NodeStatus::Completed {
            shell_access(cwd, policy.shell, node)?;
        }
    }
    let mut approved_shell = None;
    if let Some((id, code)) = approval {
        let node = node_map.get(id).ok_or("unknown workflow node")?;
        if initial.nodes[id].status != NodeStatus::AwaitingApproval {
            return Err("workflow node is not awaiting approval".into());
        }
        match node.kind {
            NodeKind::Approval if code.is_none() => {
                let entry = initial.nodes.get_mut(id).unwrap();
                entry.status = NodeStatus::Completed;
                entry.output = "approved".into();
                initial.updated_ms = now_ms();
                save_run(dir, &initial)?;
            }
            NodeKind::Shell if code == Some(confirmation(&initial, node).as_str()) => {
                approved_shell = Some(id);
            }
            _ => return Err("审批参数无效或命令已变化，请 /workflow resume 后重新核对".into()),
        }
    }
    let tools = Tools::from_absolute(cwd.to_owned(), false, true)?.with_sandbox(effective_policy);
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
            let mut waiting = BTreeSet::new();
            for node in chunk {
                if node.kind == NodeKind::Shell
                    && shell_access(cwd, policy.shell, node)? == Level::Ask
                    && approved_shell != Some(node.id.as_str())
                {
                    waiting.insert(node.id.as_str());
                }
            }
            std::thread::scope(|s| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|node| {
                        let shared_ref = &shared;
                        let halted_ref = &wave_halted;
                        let save_err_ref = &save_err;
                        let tools = &tools;
                        let dep_ref = &dep_outputs;
                        let needs_approval = waiting.contains(node.id.as_str());
                        s.spawn(move || {
                            let start = Instant::now();
                            let mut node_state = match node.kind {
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
                                    let declared = node.depends_on.iter()
                                        .filter_map(|id| dep_ref.get(id).map(|v| (id.clone(), v.clone())))
                                        .collect();
                                    let rendered_prompt = expand_dep_templates(&node.prompt, &declared);
                                    match agent_runner {
                                        Some(runner) => match run_agent(node, &rendered_prompt, runner) {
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
                                NodeKind::Shell if needs_approval => NodeRunState {
                                    status: NodeStatus::AwaitingApproval,
                                    output: String::new(),
                                    elapsed_ms: 0,
                                },
                                NodeKind::Shell => {
                                    let cmd_res = tools.shell_command(&node.command);
                                    match cmd_res {
                                        Ok(mut cmd) => {
                                            for dep in &node.depends_on {
                                                if let Some(val) = dep_ref.get(dep) {
                                                    let key = dependency_key(dep);
                                                    let value = val.replace('\0', "\u{fffd}");
                                                    cmd.env(key, utf8_prefix(&value, 4096));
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

                            node_state.output = crate::store::redact_output(&node_state.output);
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
                    if h.join().is_err() {
                        let mut slot = save_err.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(
                                "workflow node thread panicked; aborting remaining waves".to_string(),
                            );
                        }
                    }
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
            " · 待审批：{}",
            awaiting
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut out = format!(
        "Workflow {} [run_id: {} · sandbox: {}] · {}/{} 完成{suffix}\n",
        state.name.escape_debug(),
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
        if st.status == NodeStatus::AwaitingApproval
            && let Some(node) = state.spec.nodes.iter().find(|n| n.id == *id)
        {
            let approve = format!("/workflow approve {} {id}", state.run_id);
            if node.kind == NodeKind::Shell {
                let command =
                    crate::progress::safe_text(&node.command.escape_debug().to_string(), None);
                out.push_str(&format!(
                    "    shell: {command}\n    仅批准本次执行：{approve} {}\n",
                    confirmation(state, node)
                ));
            } else {
                out.push_str(&format!("    {approve}\n"));
            }
        }
    }
    out.trim_end().to_string()
}
#[cfg(test)]
#[path = "workflow/tests/mod.rs"]
mod tests;

#[cfg(test)]
#[test]
fn batch45_literal() {
    assert_eq!(
        expand_dep_templates(
            "{{dep.a}}",
            &BTreeMap::from([
                ("a".into(), "{{dep.b}}".into()),
                ("b".into(), "unexpected".into())
            ])
        ),
        "{{dep.b}}"
    );
}
