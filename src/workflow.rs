//! Persistent DAG workflow engine with unified sandbox enforcement, cycle detection,
//! parallel topological waves, per-node atomic state persistence, and resumable execution.
use crate::Result;
use crate::platform::Dir;
use crate::sandbox::SandboxPolicy;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

const MAX_NODE_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct WorkflowSpec {
    pub name: String,
    pub nodes: Vec<WorkflowNode>,
}

#[derive(Clone, Debug)]
pub struct WorkflowNode {
    pub id: String,
    pub depends_on: Vec<String>,
    pub command: String,
    pub description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeStatus {
    Pending,
    Completed,
    Failed,
}

impl NodeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "completed" => Self::Completed,
            "failed" => Self::Failed,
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

fn truncate_output(s: &str) -> String {
    if s.len() <= MAX_NODE_OUTPUT_BYTES {
        return s.to_string();
    }
    let mut end = MAX_NODE_OUTPUT_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[truncated]", &s[..end])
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


pub fn parse_spec_json(raw: &str) -> Result<WorkflowSpec> {
    let val: Value = serde_json::from_str(raw)?;
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unnamed-workflow")
        .to_string();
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
        let command = item
            .get("command")
            .and_then(Value::as_str)
            .ok_or("workflow node missing 'command'")?
            .to_string();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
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
            depends_on,
            command,
            description,
        });
    }
    Ok(WorkflowSpec { name, nodes })
}

fn spec_to_value(spec: &WorkflowSpec) -> Value {
    let nodes: Vec<Value> = spec
        .nodes
        .iter()
        .map(|n| {
            json!({
                "id": n.id,
                "depends_on": n.depends_on,
                "command": n.command,
                "description": n.description,
            })
        })
        .collect();
    json!({ "name": spec.name, "nodes": nodes })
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

/// Executes a workflow DAG under `policy` (never bypassing the active sandbox!),
/// persisting each node's state atomically upon completion so mid-wave crashes
/// do not lose completed sibling nodes.
pub fn execute_or_resume(
    dir: &Path,
    run_id: &str,
    spec: WorkflowSpec,
    cwd: &Path,
    policy: SandboxPolicy,
) -> Result<WorkflowRunState> {
    let waves = topological_waves(&spec)?;
    let pinned_dir = Dir::open_absolute(cwd)?;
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
            workspace: cwd.display().to_string(),
            sandbox_policy: policy,
            spec: spec.clone(),
            nodes,
            updated_ms: now_ms(),
        }
    });

    // Never escalate permissions on resume: always enforce the stricter of current vs saved policy.
    let effective_policy = std::cmp::max(policy, initial.sandbox_policy);
    initial.sandbox_policy = effective_policy;
    if initial.workspace.is_empty() {
        initial.workspace = cwd.display().to_string();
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

        let wave_failed = Mutex::new(false);
        let save_err: Mutex<Option<String>> = Mutex::new(None);
        std::thread::scope(|s| {
            let handles: Vec<_> = to_run
                .iter()
                .map(|node| {
                    let shared_ref = &shared;
                    let failed_ref = &wave_failed;
                    let save_err_ref = &save_err;
                    let pinned_ref = &pinned_dir;
                    let dep_ref = &dep_outputs;
                    s.spawn(move || {
                        let start = Instant::now();
                        let cmd_res = effective_policy.shell(
                            &node.command,
                            (cwd, pinned_ref),
                            std::iter::empty(),
                        );
                        let node_state = match cmd_res {
                            Ok(mut cmd) => {
                                // Pass upstream dependency outputs via bounded env vars.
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
                                let res = cmd.output();
                                let elapsed_ms = start.elapsed().as_millis() as u64;
                                match res {
                                    Ok(out) => {
                                        let mut text =
                                            String::from_utf8_lossy(&out.stdout).to_string();
                                        let err = String::from_utf8_lossy(&out.stderr);
                                        if !err.trim().is_empty() {
                                            if !text.is_empty() {
                                                text.push('\n');
                                            }
                                            text.push_str(&err);
                                        }
                                        let status = if out.status.success() {
                                            NodeStatus::Completed
                                        } else {
                                            NodeStatus::Failed
                                        };
                                        NodeRunState {
                                            status,
                                            output: truncate_output(text.trim()),
                                            elapsed_ms,
                                        }
                                    }
                                    Err(e) => NodeRunState {
                                        status: NodeStatus::Failed,
                                        output: e.to_string(),
                                        elapsed_ms,
                                    },
                                }
                            }
                            Err(e) => NodeRunState {
                                status: NodeStatus::Failed,
                                output: e.to_string(),
                                elapsed_ms: start.elapsed().as_millis() as u64,
                            },
                        };

                        if node_state.status == NodeStatus::Failed {
                            *failed_ref.lock().unwrap() = true;
                        }
                        // Node-level atomic persistence immediately upon completion.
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

        if let Some(msg) = save_err.into_inner().unwrap() {
            return Err(msg.into());
        }
        if *wave_failed.lock().unwrap() {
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
    let mut out = format!(
        "Workflow {} [run_id: {} · sandbox: {}] · {}/{} 完成{}\n",
        state.name,
        state.run_id,
        state.sandbox_policy.label(),
        done,
        state.nodes.len(),
        if failed > 0 {
            format!(" · {failed} 失败（可用 /workflow resume {} 恢复）", state.run_id)
        } else {
            String::new()
        }
    );
    for (id, st) in &state.nodes {
        let icon = match st.status {
            NodeStatus::Completed => "✓",
            NodeStatus::Failed => "✗",
            NodeStatus::Pending => "○",
        };
        out.push_str(&format!("  {icon} {id} ({}ms)\n", st.elapsed_ms));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dag_rejects_cycles_and_resumes_skipping_completed_nodes() -> Result<()> {
        let cyclic = WorkflowSpec {
            name: "cycle".into(),
            nodes: vec![
                WorkflowNode {
                    id: "a".into(),
                    depends_on: vec!["b".into()],
                    command: "echo a".into(),
                    description: String::new(),
                },
                WorkflowNode {
                    id: "b".into(),
                    depends_on: vec!["a".into()],
                    command: "echo b".into(),
                    description: String::new(),
                },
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
            nodes: vec![
                WorkflowNode {
                    id: "step1".into(),
                    depends_on: vec![],
                    command: format!("printf x >> {}", marker.display()),
                    description: "first".into(),
                },
                WorkflowNode {
                    id: "step2".into(),
                    depends_on: vec!["step1".into()],
                    command: "test -f ready.flag".into(),
                    description: "fails until ready.flag exists".into(),
                },
            ],
        };
        let r1 = execute_or_resume(&dir, "run-1", spec.clone(), &work, SandboxPolicy::Off)?;
        assert_eq!(r1.nodes["step1"].status, NodeStatus::Completed);
        assert_eq!(r1.nodes["step2"].status, NodeStatus::Failed);
        assert_eq!(fs::read_to_string(&marker)?, "x");

        // Fix condition and resume: step1 must NOT re-run!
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
            nodes: vec![WorkflowNode {
                id: "write_attempt".into(),
                depends_on: vec![],
                command: "touch blocked.txt".into(),
                description: "must fail under read-only".into(),
            }],
        };
        let r = execute_or_resume(&dir, "ro-1", spec, &work, SandboxPolicy::ReadOnly)?;
        assert_eq!(
            r.nodes["write_attempt"].status,
            NodeStatus::Failed,
            "workflow must not write files under read-only sandbox"
        );
        assert!(!work.join("blocked.txt").exists());
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn workflow_utf8_dep_truncation_and_save_error_reporting() -> Result<()> {
        // 2000 Chinese chars = 6000 UTF-8 bytes; 4096 is mid-character!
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
            nodes: vec![
                WorkflowNode {
                    id: "up".into(),
                    depends_on: vec![],
                    command: r#"python3 -c 'print("中"*2000)'"#.into(),
                    description: String::new(),
                },
                WorkflowNode {
                    id: "down".into(),
                    depends_on: vec!["up".into()],
                    command: r#"test -n "$LYON_WF_DEP_UP""#.into(),
                    description: String::new(),
                },
            ],
        };
        let r = execute_or_resume(&dir, "utf8-1", spec, &work, SandboxPolicy::Off)?;
        assert_eq!(r.nodes["up"].status, NodeStatus::Completed);
        assert_eq!(r.nodes["down"].status, NodeStatus::Completed);

        // Save error must propagate when state path is not a writable directory (e.g. a regular file).
        let bad_dir = base.join("not-a-dir");
        fs::write(&bad_dir, "file")?;
        let spec2 = WorkflowSpec {
            name: "save-err".into(),
            nodes: vec![WorkflowNode {
                id: "n1".into(),
                depends_on: vec![],
                command: "echo ok".into(),
                description: String::new(),
            }],
        };
        assert!(execute_or_resume(&bad_dir, "err-1", spec2, &work, SandboxPolicy::Off).is_err());
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
