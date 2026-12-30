use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use lyon_compiler::{
    compile_skill, run_skill_with_heal, run_skill_with_ui_heal, LocalSkillStore, RecordedToolCall,
    SelectorRepair, StepExecutor, TrajectoryTrace,
};
use lyon_contracts::memory_dag::{MemoryEntry, MemoryTier, MergeBranchRequest, RewindRequest};
use lyon_contracts::msghub_reme::{CompiledSkill, SkillStep};
use lyon_memory::{
    ensure_path_outside_workspace_before_create, workspace_id_for_root, CasStore, DagSessionStore,
    LocalActorPool, LocalMemoryStore, MemoryScope,
};
use serde_json::{json, Value};

#[allow(clippy::type_complexity)]
static ACTOR_POOL: OnceLock<Mutex<Option<(String, Arc<LocalActorPool>)>>> = OnceLock::new();

/// Computes the canonical per-workspace external state path strictly OUTSIDE `cwd`
/// WITHOUT creating any directories on disk (validates boundary BEFORE any filesystem write!).
pub fn resolve_p4_workspace_state_dir(cwd: &Path) -> io::Result<(String, PathBuf)> {
    let canon_ws = std::fs::canonicalize(cwd)?;
    let ws_id = workspace_id_for_root(&canon_ws)?;
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join(".local/share"))
        })
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join("AppData/Local"))
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot resolve trusted per-user data directory (XDG_DATA_HOME/HOME/LOCALAPPDATA unset); refusing workspace fallback",
            )
        })?;
    let state = base.join("lyon").join("p4").join("workspaces").join(&ws_id);
    // Validate strictly BEFORE creating any directory so rejected paths never pollute workspace!
    let _ = ensure_path_outside_workspace_before_create(&state, &canon_ws)?;
    Ok((ws_id, state))
}

/// Validates and creates the per-workspace external state directory strictly OUTSIDE `cwd`.
pub fn p4_workspace_state_dir(cwd: &Path) -> io::Result<(String, PathBuf)> {
    let (ws_id, state) = resolve_p4_workspace_state_dir(cwd)?;
    let canon_ws = std::fs::canonicalize(cwd)?;
    std::fs::create_dir_all(&state)?;
    let canon_state = std::fs::canonicalize(&state)?;
    if canon_state == canon_ws || canon_state.starts_with(&canon_ws) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing P4 state directory inside workspace: state={} workspace={}",
                canon_state.display(),
                canon_ws.display()
            ),
        ));
    }
    Ok((ws_id, canon_state))
}

/// Lazily initializes (or returns) the per-workspace local Actor pool on first demand.
/// Zero startup cost if never invoked; automatically shut down by `shutdown_p4_runtime()`.
pub fn get_or_init_actor_pool(cwd: &Path) -> io::Result<Arc<LocalActorPool>> {
    let (ws_id, state) = p4_workspace_state_dir(cwd)?;
    let slot = ACTOR_POOL.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ref existing_ws, ref pool)) = *guard {
        if existing_ws == &ws_id {
            return Ok(Arc::clone(pool));
        }
        let prev = Arc::clone(pool);
        *guard = None;
        drop(guard);
        shutdown_pool_blocking(prev);
        let pool = Arc::new(LocalActorPool::open(&state.join("actor_wal.db"), 4)?);
        let mut guard2 = slot.lock().unwrap_or_else(|e| e.into_inner());
        *guard2 = Some((ws_id, Arc::clone(&pool)));
        return Ok(pool);
    }
    let pool = Arc::new(LocalActorPool::open(&state.join("actor_wal.db"), 4)?);
    *guard = Some((ws_id, Arc::clone(&pool)));
    Ok(pool)
}

/// Cleanly shuts down any lazily created local Actor pool asynchronously on the owning Tokio
/// runtime (zero deadlock on both multi-threaded and `Builder::new_current_thread()` runtimes!).
pub async fn shutdown_p4_runtime_async() {
    let Some(slot) = ACTOR_POOL.get() else {
        return;
    };
    let taken = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((_ws_id, pool)) = taken {
        pool.shutdown().await;
    }
}

/// Shuts down a `LocalActorPool` safely from synchronous exit paths (`Drop` / `fn main`).
/// For async / current-thread Tokio callers, call `shutdown_p4_runtime_async().await` directly.
fn shutdown_pool_blocking(pool: Arc<LocalActorPool>) {
    const SYNC_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                h.block_on(async {
                    let _ = tokio::time::timeout(SYNC_SHUTDOWN_TIMEOUT, pool.shutdown()).await;
                });
            });
        }
        Ok(h) => {
            // Inside a current-thread Tokio runtime: schedule shutdown directly on the owning
            // runtime (NEVER block an OS thread waiting on tasks owned by this blocked thread!).
            h.spawn(async move {
                pool.shutdown().await;
            });
        }
        Err(_) => {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(async {
                    let _ = tokio::time::timeout(SYNC_SHUTDOWN_TIMEOUT, pool.shutdown()).await;
                });
            }
        }
    }
}

/// Cleanly shuts down any lazily created local Actor pool on synchronous process exit.
/// Does ZERO work if no local actor pool was ever initialized.
pub fn shutdown_p4_runtime() {
    let Some(slot) = ACTOR_POOL.get() else {
        return;
    };
    let taken = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((_ws_id, pool)) = taken {
        shutdown_pool_blocking(pool);
    }
}

/// Persists a completed successful trajectory trace into the workspace-isolated trajectory log
/// so `/compile-skill` can compile repeated identical trajectories into 0-Token local skills.
pub fn record_trajectory(cwd: &Path, trace: &TrajectoryTrace) -> io::Result<()> {
    use std::io::Write;
    let (_ws_id, state) = p4_workspace_state_dir(cwd)?;
    let log_path = state.join("trajectories.jsonl");
    let line = serde_json::to_string(trace)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&log_path)?;
    writeln!(f, "{line}")?;
    f.sync_all()?;
    Ok(())
}

fn load_recorded_trajectories(state: &Path) -> io::Result<Vec<TrajectoryTrace>> {
    let log_path = state.join("trajectories.jsonl");
    if !log_path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(&log_path)?;
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let trace: TrajectoryTrace = serde_json::from_str(trimmed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        out.push(trace);
    }
    Ok(out)
}

/// Extracts tool-call trajectories from real Lyon session messages (`assistant.tool_calls` + `tool` results)
/// so `/compile-skill` can also compile directly from real session history!
fn extract_session_trajectories(session_id: &str, messages: &[Value]) -> Vec<TrajectoryTrace> {
    let mut traces = Vec::new();
    let mut current_calls: Vec<RecordedToolCall> = Vec::new();
    let mut pending_by_id: std::collections::HashMap<String, (String, Value)> =
        std::collections::HashMap::new();
    let mut seq = 0usize;

    for msg in messages {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        match role {
            "user" => {
                if !current_calls.is_empty() {
                    seq += 1;
                    traces.push(TrajectoryTrace {
                        trace_id: format!("tr_{session_id}_{seq}"),
                        name: format!("session_{session_id}_turn_{seq}"),
                        success: true,
                        calls: std::mem::take(&mut current_calls),
                        source_record_id: None,
                    });
                }
                pending_by_id.clear();
            }
            "assistant" => {
                if let Some(calls) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                    for c in calls {
                        let cid = c.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        let tname = c
                            .pointer("/function/name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();
                        let args_val = c
                            .pointer("/function/arguments")
                            .and_then(|v| v.as_str())
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .unwrap_or(Value::Null);
                        if !cid.is_empty() && !tname.is_empty() {
                            pending_by_id.insert(cid, (tname, args_val));
                        }
                    }
                }
            }
            "tool" => {
                let cid = msg
                    .get("tool_call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if let Some((tname, args_val)) = pending_by_id.remove(cid) {
                    let out_val = msg.get("content").cloned().unwrap_or(Value::Null);
                    current_calls.push(RecordedToolCall {
                        tool: tname,
                        input: args_val,
                        output: out_val,
                        verify_rule: None,
                        budget_ms: Some(100),
                    });
                }
            }
            _ => {}
        }
    }
    if !current_calls.is_empty() {
        seq += 1;
        traces.push(TrajectoryTrace {
            trace_id: format!("tr_{session_id}_{seq}"),
            name: format!("session_{session_id}_turn_{seq}"),
            success: true,
            calls: current_calls,
            source_record_id: None,
        });
    }
    traces
}

/// Deterministic 0-Token step executor: replays a compiled skill's recorded tool call against
/// the local filesystem, confined strictly inside the workspace root.
struct LocalToolReplayExecutor<'a> {
    cwd: &'a Path,
    allow_write: bool,
}

impl LocalToolReplayExecutor<'_> {
    fn confined(&self, raw: &str) -> io::Result<PathBuf> {
        let canon_ws = std::fs::canonicalize(self.cwd)?;
        let joined = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            canon_ws.join(raw)
        };
        let canon = std::fs::canonicalize(&joined).unwrap_or_else(|_| joined.clone());
        if !canon.starts_with(&canon_ws) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("path escapes workspace: {raw}"),
            ));
        }
        Ok(canon)
    }
}

impl StepExecutor for LocalToolReplayExecutor<'_> {
    fn execute(&mut self, tool: &str, input: &Value) -> io::Result<Value> {
        let raw = input.get("path").and_then(Value::as_str).unwrap_or("");
        match tool {
            "read_file" | "read" | "view_file" => {
                let p = self.confined(raw)?;
                Ok(Value::String(std::fs::read_to_string(p)?))
            }
            "write_file" | "write" => {
                if !self.allow_write {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "read-only mode: deterministic skill replay refuses to write files",
                    ));
                }
                let p = self.confined(raw)?;
                let content = input.get("content").and_then(Value::as_str).unwrap_or("");
                std::fs::write(&p, content)?;
                Ok(json!({ "ok": true, "path": raw, "bytes": content.len(), "non_empty": true }))
            }
            "list_dir" | "ls" | "glob" => {
                let p = self.confined(raw)?;
                let mut entries: Vec<String> = std::fs::read_dir(&p)?
                    .filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect();
                entries.sort();
                Ok(json!({ "entries": entries }))
            }
            other if crate::ui_skill::is_ui_tool(other) => {
                if !self.allow_write && !crate::ui_skill::is_read_only_ui_tool(other) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "read-only mode: deterministic skill replay refuses UI actions",
                    ));
                }
                crate::ui_skill::execute_ui_tool(self.cwd, other, input)
            }
            other => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("no deterministic local executor for tool `{other}`"),
            )),
        }
    }
}

/// Bounded workspace scan that powers the single-step selector repair: finds a file that drifted
/// to a new location inside the workspace after a UI/refactor change. Candidates that resolve to
/// the already-failing relative path `skip` are ignored (the runner already verified that selector).
fn locate_workspace_file(cwd: &Path, needle: &str, skip: &str) -> io::Result<Option<String>> {
    let canon_ws = std::fs::canonicalize(cwd)?;
    let mut queue = std::collections::VecDeque::from([canon_ws.clone()]);
    let mut seen = 0usize;
    while let Some(dir) = queue.pop_front() {
        for entry in std::fs::read_dir(&dir)?.flatten() {
            seen += 1;
            if seen > 20_000 {
                return Ok(None);
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), ".git" | "target" | "node_modules") {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                queue.push_back(path);
            } else if name == needle
                && let Ok(rel) = path.strip_prefix(&canon_ws)
            {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if rel == skip {
                    continue;
                }
                return Ok(Some(rel));
            }
        }
    }
    Ok(None)
}

/// Single-step selector repair for `/run-skill`: re-resolves ONLY the drifted step's `path`
/// selector when the file moved inside the workspace (version bump + CAS are the runner's job).
fn local_selector_repair(
    cwd: &Path,
) -> impl FnMut(&CompiledSkill, &SkillStep, &str) -> io::Result<Value> + '_ {
    move |_skill: &CompiledSkill, step: &SkillStep, reason: &str| {
        let Some(raw) = step.input.get("path").and_then(Value::as_str) else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "no local selector repair for step `{}` (verify drift: {reason})",
                    step.step_id
                ),
            ));
        };
        let needle = Path::new(raw)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(raw)
            .to_owned();
        let found = locate_workspace_file(cwd, &needle, raw)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "selector drift on step `{}`: no workspace file named `{needle}`",
                    step.step_id
                ),
            )
        })?;
        let mut patched = step.input.clone();
        patched["path"] = Value::String(found);
        Ok(patched)
    }
}

/// Replays `skill_id` with real local tool dispatch + single-step self-heal (0 LLM tokens).
fn run_local_skill(cwd: &Path, skill_id: &str, allow_write: bool) -> crate::Result<String> {
    let (_ws_id, state) = resolve_p4_workspace_state_dir(cwd)?;
    let skills_dir = state.join("skills");
    if !skills_dir.exists() {
        return Err("尚无已编译 0-Token 本地技能（先使用 `/compile-skill <name>` 编译）。".into());
    }
    let store = LocalSkillStore::open(&skills_dir)?;
    let mut exec = LocalToolReplayExecutor { cwd, allow_write };
    // UI skills repair drifted selectors by anchor scoring on the UPDATED UI snapshot; file
    // skills keep the workspace path re-resolution repair.
    let has_ui_steps = store
        .load(skill_id)?
        .steps
        .iter()
        .any(|s| crate::ui_skill::is_ui_tool(&s.tool));
    let report = if has_ui_steps {
        let mut snapshot = |step: &SkillStep| crate::ui_skill::load_ui_snapshot(cwd, &step.input);
        run_skill_with_ui_heal(skill_id, &store, &mut exec, &mut snapshot)?
    } else {
        let mut heal = local_selector_repair(cwd);
        let repair: &mut SelectorRepair<'_> = &mut heal;
        run_skill_with_heal(skill_id, &store, &mut exec, repair)?
    };
    Ok(format!(
        "0-Token 本地技能回放完成：skill={} steps={} self_healed={} hot_updated={} elapsed_us={}",
        skill_id,
        report.outputs.len(),
        report.self_healed_steps.len(),
        report.hot_updated,
        report.elapsed_us
    ))
}

/// Personal-memory scope: session-scoped tiers (L0/L1) require a non-empty session id, so CLI
/// calls outside a chat session use the stable per-workspace `personal` pseudo-session.
fn memory_sid(session_id: Option<&str>) -> String {
    session_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("personal")
        .to_owned()
}

fn memory_scope(ws_id: &str, sid: &str) -> MemoryScope {
    MemoryScope {
        session_id: Some(sid.to_owned()),
        workspace_id: Some(ws_id.to_owned()),
        project_id: None,
    }
}

/// Candidate scopes consulted by `status`/`query`: the live session scope plus the workspace
/// `personal` scope (deduped) so entries written outside a chat session remain visible.
fn memory_scope_sids(session_id: Option<&str>) -> Vec<String> {
    let sid = memory_sid(session_id);
    if sid == "personal" {
        vec![sid]
    } else {
        vec![sid, "personal".to_owned()]
    }
}

fn recall_memory_merged(
    store: &LocalMemoryStore,
    ws_id: &str,
    session_id: Option<&str>,
    query: Option<&str>,
    include_dirty: bool,
    limit: usize,
) -> io::Result<Vec<(MemoryEntry, bool)>> {
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::new();
    for sid in memory_scope_sids(session_id) {
        for (entry, dirty) in store.recall_scoped(
            None,
            &memory_scope(ws_id, &sid),
            query,
            include_dirty,
            limit,
        )? {
            if seen.insert(entry.entry_id.clone()) {
                merged.push((entry, dirty));
            }
        }
    }
    merged.truncate(limit);
    Ok(merged)
}

fn parse_memory_tier(raw: &str) -> Option<MemoryTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "l0" | "l0_working" | "working" => Some(MemoryTier::L0Working),
        "l1" | "l1_session" | "session" => Some(MemoryTier::L1Session),
        "l2" | "l2_project" | "project" => Some(MemoryTier::L2Project),
        "l3" | "l3_user" | "user" => Some(MemoryTier::L3User),
        _ => None,
    }
}

/// Real L0–L3 personal memory command surface (`/memory status|query|add|promote`).
fn handle_memory_command(
    arg: &str,
    cwd: &Path,
    session_id: Option<&str>,
    allow_write: bool,
) -> crate::Result<String> {
    let (ws_id, state) = resolve_p4_workspace_state_dir(cwd)?;
    let db = state.join("memory.db");
    let trimmed = arg.trim();
    let (sub, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((s, r)) => (s, r.trim()),
        None => (trimmed, ""),
    };
    let sid = memory_sid(session_id);
    let scope = memory_scope(&ws_id, &sid);
    match sub {
        "add" => {
            if !allow_write {
                return Err("当前权限或模式禁止写入个人记忆库".into());
            }
            let (key, content) = rest
                .split_once(char::is_whitespace)
                .ok_or("用法：/memory add <key> <content>")?;
            let store = LocalMemoryStore::open(&db)?;
            let entry = MemoryEntry {
                entry_id: format!("mem_{}_{}", &ws_id[..ws_id.len().min(8)], key),
                tier: MemoryTier::L1Session,
                key: key.to_owned(),
                content: content.trim().to_owned(),
                node_id: None,
                project_id: None,
                updated_at_ms: None,
                embedding: None,
            };
            store.put_scoped(&entry, &scope, Some(cwd), &[])?;
            Ok(format!("已写入个人记忆：{} (L1Session)", entry.entry_id))
        }
        "promote" => {
            if !allow_write {
                return Err("当前权限或模式禁止提升个人记忆层级".into());
            }
            let (entry_id, tier_raw) = rest
                .split_once(char::is_whitespace)
                .ok_or("用法：/memory promote <entry_id> <L1|L2|L3>")?;
            let target = parse_memory_tier(tier_raw)
                .ok_or("未知记忆层级（支持 L0|L1|L2|L3）")?;
            let store = LocalMemoryStore::open(&db)?;
            let mut found: Option<(MemoryEntry, MemoryScope)> = None;
            for cand in memory_scope_sids(session_id) {
                let cand_scope = memory_scope(&ws_id, &cand);
                if let Some((entry, _)) = store
                    .recall_scoped(None, &cand_scope, None, true, 1000)?
                    .into_iter()
                    .find(|(e, _)| e.entry_id == entry_id.trim())
                {
                    found = Some((entry, cand_scope));
                    break;
                }
            }
            let (mut entry, entry_scope) =
                found.ok_or_else(|| format!("未找到记忆条目：{entry_id}"))?;
            let from = entry.tier.as_str().to_owned();
            entry.tier = target;
            store.put_scoped(&entry, &entry_scope, Some(cwd), &[])?;
            Ok(format!(
                "已提升记忆 {}：{} -> {}",
                entry.entry_id,
                from,
                entry.tier.as_str()
            ))
        }
        "" | "status" => {
            if !db.exists() {
                return Ok(format!("L0-L3 个人记忆库尚未初始化 (ws={ws_id})"));
            }
            let store = LocalMemoryStore::open(&db)?;
            let rows = recall_memory_merged(&store, &ws_id, session_id, None, false, 500)?;
            let (mut l0, mut l1, mut l2, mut l3, mut dirty) = (0, 0, 0, 0, 0);
            for (e, d) in &rows {
                if *d {
                    dirty += 1;
                }
                match e.tier {
                    MemoryTier::L0Working => l0 += 1,
                    MemoryTier::L1Session => l1 += 1,
                    MemoryTier::L2Project => l2 += 1,
                    MemoryTier::L3User => l3 += 1,
                }
            }
            Ok(format!(
                "个人记忆库 (ws={ws_id})：total={} L0={l0} L1={l1} L2={l2} L3={l3} dirty={dirty} db={}",
                rows.len(),
                db.display()
            ))
        }
        "query" => {
            if rest.is_empty() {
                return Err("用法：/memory query <关键词>".into());
            }
            if !db.exists() {
                return Ok(format!("未命中任何 L0-L3 记忆：`{rest}`"));
            }
            let store = LocalMemoryStore::open(&db)?;
            let rows = recall_memory_merged(&store, &ws_id, session_id, Some(rest), false, 20)?;
            if rows.is_empty() {
                return Ok(format!("未命中任何 L0-L3 记忆：`{rest}`"));
            }
            let mut lines = vec![format!("记忆命中 {} 条：", rows.len())];
            for (e, dirty) in rows {
                lines.push(format!(
                    "- [{}] {} :: {}{} ({})",
                    e.tier.as_str(),
                    e.entry_id,
                    e.content.chars().take(120).collect::<String>(),
                    if dirty { " [stale]" } else { "" },
                    e.key
                ));
            }
            Ok(lines.join("\n"))
        }
        other => Err(format!(
            "未知 /memory 子命令 `{other}`（支持：status|query|add|promote）"
        )
        .into()),
    }
}

/// Real local actor work, executed INSIDE a `LocalActorPool` actor task.
fn actor_work(op: &str, rest: &str, cwd: &Path, allow_write: bool) -> io::Result<String> {
    match op {
        "ls" | "list" => {
            let dir = if rest.is_empty() {
                cwd.to_path_buf()
            } else {
                cwd.join(rest)
            };
            let mut names: Vec<String> = std::fs::read_dir(&dir)?
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            Ok(format!("{} entries: {}", names.len(), names.join(", ")))
        }
        "read" => {
            if rest.is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "read requires a path"));
            }
            let mut exec = LocalToolReplayExecutor { cwd, allow_write };
            let out = exec.execute("read_file", &json!({ "path": rest }))?;
            let text = out.as_str().unwrap_or_default().to_owned();
            Ok(format!(
                "{} bytes: {}",
                text.len(),
                text.chars().take(200).collect::<String>()
            ))
        }
        "grep" => {
            if rest.is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "grep requires a needle"));
            }
            let mut hits = Vec::new();
            let mut stack = vec![cwd.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir)?.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if matches!(name.as_str(), ".git" | "target" | "node_modules") {
                        continue;
                    }
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if let Ok(text) = std::fs::read_to_string(&path)
                        && text.contains(rest)
                    {
                        hits.push(
                            path.strip_prefix(cwd)
                                .unwrap_or(&path)
                                .to_string_lossy()
                                .replace('\\', "/"),
                        );
                        if hits.len() >= 20 {
                            break;
                        }
                    }
                }
            }
            Ok(format!("{} files contain `{rest}`: {}", hits.len(), hits.join(", ")))
        }
        "skill" => run_local_skill(cwd, rest, allow_write)
            .map_err(|e| io::Error::other(format!("skill replay failed: {e}"))),
        other => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unknown actor op `{other}` (supported: ls|read|grep|skill)"),
        )),
    }
}

/// Spawns a REAL actor on the per-workspace `LocalActorPool`, dispatches real local work inside
/// it and returns the actor's real execution result. Safe from sync and async callers alike.
fn dispatch_actor_blocking(
    actor_id: &str,
    op: &str,
    rest: &str,
    cwd: &Path,
    allow_write: bool,
) -> crate::Result<String> {
    let pool = get_or_init_actor_pool(cwd)?;
    let actor_id = actor_id.to_owned();
    let (op, rest, cwd) = (op.to_owned(), rest.to_owned(), cwd.to_path_buf());
    let join = std::thread::spawn(move || -> io::Result<String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(async move {
            let work_cwd = cwd.clone();
            pool.spawn_actor(actor_id.clone(), work_cwd.clone(), move |_h| async move {
                actor_work(&op, &rest, &work_cwd, allow_write)
            })
            .await?;
            pool.join_actor(&actor_id).await
        })
    });
    match join.join() {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(format!("本地 Actor 执行失败：{e}").into()),
        Err(_) => Err("本地 Actor 线程异常退出".into()),
    }
}

/// Full Phase 4 slash command handler enforcing:
/// - Strict workspace boundary check BEFORE creating any directory
/// - Strict read-only enforcement (zero writes in read-only mode across ALL commands!)
/// - Continuous `WorkspaceLock` spanning recovery -> snapshot -> sync -> file apply -> unified SQLite commit
/// - Single atomic SQLite `ATTACH` commit spanning `dag.db` + `sessions.db` messages & tasks
/// - Safe CAS persistence on `/compile-skill` (`Some(0)` on explicit `NotFound`, `Some(prev)` on update)
pub fn handle_slash_command_with_store(
    name: &str,
    arg: &str,
    cwd: &Path,
    session_id: Option<&str>,
    allow_write: bool,
    store: Option<&crate::store::Store>,
) -> crate::Result<String> {
    let sid = session_id.filter(|s| !s.is_empty()).unwrap_or("default");

    match name {
        "/compile-skill" => {
            let trimmed = arg.trim();
            if trimmed.is_empty() || trimmed == "list" {
                let (_ws_id, state) = resolve_p4_workspace_state_dir(cwd)?;
                let skills_dir = state.join("skills");
                if !skills_dir.exists() {
                    return Ok(
                        "尚无已编译 0-Token 本地技能（使用 `/compile-skill <name>` 从重复成功轨迹编译）。"
                            .into(),
                    );
                }
                let skill_store = LocalSkillStore::open(&skills_dir)?;
                let skills = skill_store.list()?;
                if skills.is_empty() {
                    return Ok(
                        "尚无已编译 0-Token 本地技能（使用 `/compile-skill <name>` 从重复成功轨迹编译）。"
                            .into(),
                    );
                }
                let mut lines = Vec::with_capacity(skills.len() + 1);
                lines.push(format!("已编译 0-Token 本地技能 ({})：", skills.len()));
                for sk in skills {
                    lines.push(format!(
                        "- {} ({}, v{}, {} steps, token_cost={})",
                        sk.skill_id,
                        sk.name,
                        sk.version.unwrap_or(1),
                        sk.steps.len(),
                        sk.token_cost
                    ));
                }
                return Ok(lines.join("\n"));
            }

            if !allow_write {
                return Err("当前权限或模式禁止编译并写入本地技能".into());
            }
            let (_ws_id, state) = p4_workspace_state_dir(cwd)?;
            let skill_store = LocalSkillStore::open(state.join("skills"))?;

            if let Some(json_arg) = trimmed.strip_prefix("record ") {
                let trace: TrajectoryTrace = serde_json::from_str(json_arg.trim())?;
                record_trajectory(cwd, &trace)?;
                return Ok(format!(
                    "已记录轨迹：{} ({} calls)",
                    trace.trace_id,
                    trace.calls.len()
                ));
            }
            let skill_name = trimmed.strip_prefix("compile ").unwrap_or(trimmed).trim();
            if skill_name.is_empty() {
                return Err("用法：/compile-skill [list | record <json> | <skill_name>]".into());
            }

            let mut traces = load_recorded_trajectories(&state)?;
            if let (Some(st), Some(real_sid)) = (store, session_id) {
                // Propagate store read errors fail-closed (never silently swallow!)
                let msgs = st.snapshot_session_messages(real_sid)?;
                traces.extend(extract_session_trajectories(real_sid, &msgs));
            }
            let compiled = compile_skill(skill_name, &traces, 2, "n_fallback")?;
            let mut to_save = compiled.clone();
            match skill_store.load(&compiled.skill_id) {
                Ok(existing) => {
                    let prev = existing.version.unwrap_or(1);
                    to_save.version = Some(prev.saturating_add(1));
                    skill_store.save_cas(&to_save, Some(prev))?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    // Fail closed on concurrent creation (`expected_prev_version = Some(0)`!)
                    skill_store.save_cas(&to_save, Some(0))?;
                }
                Err(e) => return Err(e.into()),
            }
            Ok(format!(
                "已编译并持久化 0-Token 本地技能：{} ({}, v{}, {} steps, token_cost=0)",
                to_save.skill_id,
                to_save.name,
                to_save.version.unwrap_or(1),
                to_save.steps.len()
            ))
        }
        "/tree" => {
            // Strictly read-only ALWAYS (even when `allow_write == true`): NEVER creates state
            // dirs, NEVER captures CAS snapshots, NEVER initializes or syncs DAG, NEVER mutates disk!
            let (ws_id, state_path) = resolve_p4_workspace_state_dir(cwd)?;
            let cas_dir = state_path.join("cas");
            let pending_warning = if cas_dir.exists() {
                let jpath = cas_dir.join("journals").join(format!("{ws_id}.journal.json"));
                if jpath.exists() {
                    let raw = std::fs::read(&jpath)?;
                    let j: lyon_memory::RewindJournal = serde_json::from_slice(&raw)?;
                    format!(
                        "\n[WARNING] 检测到未完成的原子回溯日志 (tx_id={}, phase={})；`/tree` 为严格只读命令未修改任何文件，请执行 `/rewind recover`。",
                        j.tx_id, j.phase
                    )
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            let db_path = store
                .map(|st| st.db_path().to_path_buf())
                .unwrap_or_else(|| state_path.join("dag.db"));
            if !db_path.exists() {
                return Ok(format!(
                    "DAG 会话树 (ws={ws_id}, session={sid})：尚未初始化（`/tree` 严格只读，未写入磁盘）。{pending_warning}"
                ));
            }
            let dag = DagSessionStore::open_read_only(&db_path)?;
            match dag.tree(sid) {
                Ok((_nodes, branches, current, rendered)) => Ok(format!(
                    "DAG 会话树 (ws={ws_id}, session={sid}, current={current}, branches={}):\n{rendered}{pending_warning}",
                    branches.len()
                )),
                Err(_) => Ok(format!(
                    "DAG 会话树 (ws={ws_id}, session={sid})：当前会话尚未建立 DAG 节点（使用 `/branch` 初始化）。{pending_warning}"
                )),
            }
        }
        "/branch" | "/merge-branch" | "/rewind" => {
            if !allow_write {
                return Err(format!("当前权限或模式禁止执行写操作命令 {name}").into());
            }
            let (ws_id, state) = p4_workspace_state_dir(cwd)?;
            let cas = CasStore::open_for_workspace(state.join("cas"), cwd)?;
            let dag_db_path = store
                .map(|st| st.db_path().to_path_buf())
                .unwrap_or_else(|| state.join("dag.db"));
            let dag = DagSessionStore::open(&dag_db_path)?;

            // Acquire ONE continuous per-workspace exclusive lock spanning recovery, snapshot capture,
            // DAG sync, file apply, unified SQLite commit, and rollback (zero unlocked gap!).
            let lock = cas.lock_workspace(cwd)?;

            if name == "/rewind" {
                let recovered = cas.recover_interrupted_rewind_with_lock(&lock, cwd, |tx_id| {
                    dag.is_rewind_tx_committed(tx_id)
                })?;
                if arg.trim() == "recover" {
                    return Ok(if recovered {
                        "已完成中断回溯事务的原子恢复。".into()
                    } else {
                        "当前工作区无待恢复的中断回溯日志。".into()
                    });
                }
            } else if let Some(j) = cas.pending_journal_for_workspace(cwd)? {
                return Err(format!(
                    "检测到未完成的原子回溯日志 (tx_id={})；请先执行 `/rewind recover`。",
                    j.tx_id
                )
                .into());
            }

            let snap = cas.capture_snapshot(cwd, None)?;
            let _ = dag.ensure_session_for_workspace(sid, &ws_id, &snap.snapshot_ref)?;
            if let (Some(st), Some(real_sid)) = (store, session_id) {
                let msgs = st.snapshot_session_messages(real_sid)?;
                let tasks_json = crate::engine::latest_tasks(&msgs)
                    .and_then(|v| serde_json::to_string(&v).ok());
                let _ = dag.sync_external_messages(
                    sid,
                    &ws_id,
                    &snap.snapshot_ref,
                    &msgs,
                    tasks_json.as_deref(),
                )?;
            }

            match name {
                "/branch" => {
                    let bname = if arg.trim().is_empty() { "explore" } else { arg.trim() };
                    let br = dag.create_branch(sid, None, bname)?;
                    drop(lock);
                    Ok(format!("已创建并切换分支：{} (from {})", br.branch_id, br.from_node))
                }
                "/merge-branch" => {
                    let mut parts = arg.split_whitespace();
                    let source_branch = parts
                        .next()
                        .ok_or("用法：/merge-branch <branch_id> [ours|theirs|union|replay]")?;
                    let strategy = parts.next().unwrap_or("union");
                    let source_head = dag.branch_head(sid, source_branch)?;
                    let (nodes, branches, current, _) = dag.tree(sid)?;
                    let active_branch = branches
                        .iter()
                        .find(|b| b.active == Some(true))
                        .map(|b| b.branch_id.clone())
                        .ok_or("未找到活动分支")?;
                    let target_head = dag.branch_head(sid, &active_branch)?;
                    if target_head != current {
                        return Err(format!(
                            "活动分支头节点不一致 ({target_head} != {current})，拒绝合并"
                        )
                        .into());
                    }
                    let expected_snap = nodes
                        .iter()
                        .find(|n| n.node_id == target_head)
                        .map(|n| n.snapshot_ref.clone());
                    let merged = dag.merge_branch_with_cas_locked(
                        &lock,
                        sid,
                        &MergeBranchRequest {
                            source_branch_id: source_branch.to_owned(),
                            source_head,
                            target_node: target_head,
                            strategy: strategy.to_owned(),
                            expected_snapshot_ref: expected_snap,
                        },
                        &cas,
                        cwd,
                    )?;
                    drop(lock);
                    Ok(format!(
                        "已合并分支 {source_branch} -> {} (node={}, strategy={strategy})",
                        merged.branch_id, merged.node_id
                    ))
                }
                "/rewind" => {
                    let target = arg.trim();
                    if target.is_empty() {
                        return Err("用法：/rewind <node_id | recover>".into());
                    }
                    let req = RewindRequest {
                        session_id: sid.to_owned(),
                        target_node: target.to_owned(),
                        restore_files: true,
                        restore_messages: Some(true),
                        restore_tasks: Some(true),
                        expected_current_node: None,
                    };
                    let receipt = if let (Some(st), Some(real_sid)) = (store, session_id) {
                        // Hold Store mutex while single-DB `dag` (opened on `st.db_path()`) commits
                        // `dag_*` + `messages` + `sessions` in ONE single-DB crash-atomic WAL tx!
                        st.with_locked_db_path(real_sid, |_single_db| {
                            dag.atomic_rewind_with_lock(lock, &req, &cas, cwd, None, false)
                                .map_err(Into::into)
                        })?
                    } else {
                        dag.atomic_rewind_with_lock(lock, &req, &cas, cwd, None, false)?
                    };
                    if !receipt.ok {
                        return Err(receipt
                            .error
                            .unwrap_or_else(|| "原子回溯失败".into())
                            .into());
                    }
                    Ok(format!(
                        "原子回溯成功：target={}, files_restored={}, messages_rewound={}, tasks_rewound={}, elapsed={}ms",
                        receipt.target_node,
                        receipt.files_restored,
                        receipt.messages_rewound,
                        receipt.tasks_rewound,
                        receipt.elapsed_ms.unwrap_or(0)
                    ))
                }
                _ => unreachable!(),
            }
        }
        "/run-skill" => {
            let trimmed = arg.trim();
            if trimmed.is_empty() {
                return Err("用法：/run-skill <skill-id>".into());
            }
            let (skill_id, skill_arg) = match trimmed.split_once(char::is_whitespace) {
                Some((id, rest)) => (id, rest.trim()),
                None => (trimmed, ""),
            };
            if skill_arg.is_empty() {
                run_local_skill(cwd, skill_id, allow_write)
            } else {
                // `/run-skill <actor_id> <skill_id>` dispatches the replay through a real actor.
                dispatch_actor_blocking(skill_id, "skill", skill_arg, cwd, allow_write)
            }
        }
        "/memory" => handle_memory_command(arg, cwd, session_id, allow_write),
        "/actors" => {
            if !allow_write {
                return Err("当前权限或模式禁止管理本地 Actor 池".into());
            }
            let trimmed = arg.trim();
            let (sub, rest) = match trimmed.split_once(char::is_whitespace) {
                Some((s, r)) => (s, r.trim()),
                None => (trimmed, ""),
            };
            if sub == "shutdown" {
                shutdown_p4_runtime();
                return Ok("本地 Actor 池已优雅关闭。".into());
            }
            let (ws_id, _) = resolve_p4_workspace_state_dir(cwd)?;
            let pool = get_or_init_actor_pool(cwd)?;
            if sub.is_empty() || sub == "status" {
                return Ok(format!(
                    "本地 Actor 池就绪 (ws={ws_id}, max_concurrency={})",
                    pool.max_concurrency()
                ));
            }
            // Real dispatch: `/actors <actor_id> [ls|read|grep|skill] [arg]`
            let (op, op_arg) = match rest.split_once(char::is_whitespace) {
                Some((o, a)) => (o, a.trim()),
                None => (rest, ""),
            };
            let op = if op.is_empty() { "ls" } else { op };
            let out = dispatch_actor_blocking(sub, op, op_arg, cwd, allow_write)?;
            Ok(format!(
                "本地 Actor `{sub}` 执行完成 (op={op}, ws={ws_id}): {out}"
            ))
        }
        other => Err(format!("未知 Phase 4 命令：{other}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn p4_runtime_slash_commands_and_r3_hardening() {
        let base = std::env::temp_dir().join(format!("lyon_p4_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("hello.rs"), "fn main() {}\n").unwrap();

        let sid = format!("s_p4_slash_{}", std::process::id());
        // 1. Pure read-only /tree does NOT create state dir when uninitialized
        let tree_ro =
            handle_slash_command_with_store("/tree", "", &ws, Some(&sid), false, None).unwrap();
        assert!(tree_ro.contains("严格只读"));

        // 2. Read-only mode MUST refuse ALL mutating commands (/rewind, /branch, /merge-branch, /compile-skill <name>, /actors)
        for (cmd, arg) in [
            ("/rewind", "n_0000000000"),
            ("/branch", "alt"),
            ("/merge-branch", "b_alt"),
            ("/compile-skill", "my_skill"),
            ("/actors", ""),
        ] {
            assert!(
                handle_slash_command_with_store(cmd, arg, &ws, Some(&sid), false, None).is_err(),
                "read-only mode must refuse mutating command {cmd}"
            );
        }

        // 3. `/tree` is strictly read-only even when `allow_write == true` (creates ZERO dirs/DB!)
        let (_, expected_state) = resolve_p4_workspace_state_dir(&ws).unwrap();
        let tree_ro_even_writable =
            handle_slash_command_with_store("/tree", "", &ws, Some(&sid), true, None).unwrap();
        assert!(tree_ro_even_writable.contains("严格只读"));
        assert!(!expected_state.exists(), "/tree must NEVER create state dir even when allow_write=true");

        // `/branch` initializes DAG, then strictly read-only `/tree` displays b_main + b_alt
        let br_out =
            handle_slash_command_with_store("/branch", "alt", &ws, Some(&sid), true, None).unwrap();
        assert!(br_out.contains("b_alt"));
        let tree_out =
            handle_slash_command_with_store("/tree", "", &ws, Some(&sid), true, None).unwrap();
        assert!(tree_out.contains("b_main"));

        // 4. Real /compile-skill compiles repeated trajectories & persists with CAS (Some(0) -> v1, Some(1) -> v2)
        let t1 = TrajectoryTrace {
            trace_id: "t1".into(),
            name: "echo_test".into(),
            success: true,
            calls: vec![RecordedToolCall {
                tool: "read_file".into(),
                input: json!({"path": "hello.rs"}),
                output: json!("fn main() {}"),
                verify_rule: Some(json!({"op": "contains", "value": "fn main"})),
                budget_ms: Some(50),
            }],
            source_record_id: None,
        };
        let mut t2 = t1.clone();
        t2.trace_id = "t2".into();
        record_trajectory(&ws, &t1).unwrap();
        record_trajectory(&ws, &t2).unwrap();

        let compiled_v1 = handle_slash_command_with_store(
            "/compile-skill",
            "read_hello",
            &ws,
            Some(&sid),
            true,
            None,
        )
        .unwrap();
        assert!(compiled_v1.contains("v1"));
        let compiled_v2 = handle_slash_command_with_store(
            "/compile-skill",
            "read_hello",
            &ws,
            Some(&sid),
            true,
            None,
        )
        .unwrap();
        assert!(compiled_v2.contains("v2"));

        let list_out =
            handle_slash_command_with_store("/compile-skill", "", &ws, Some(&sid), false, None)
                .unwrap();
        assert!(list_out.contains("read_hello"));

        // 5. Current-thread Tokio runtime with a LIVE running actor shuts down cleanly via
        //    `shutdown_p4_runtime_async().await` with ZERO deadlock or panic!
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let pool = get_or_init_actor_pool(&ws).unwrap();
            let ws_c = ws.clone();
            let _h = pool
                .spawn_actor("live_ct_actor", ws_c, |ctx| async move {
                    loop {
                        if ctx.steering.is_cancelled() {
                            return Ok("cancelled".into());
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                shutdown_p4_runtime_async(),
            )
            .await
            .expect("shutdown_p4_runtime_async must not deadlock on current-thread runtime with live actor");
        });

        // 6. Sync shutdown_p4_runtime() from a plain non-Tokio OS thread must NEVER panic ("no reactor running")!
        let _pool_sync = get_or_init_actor_pool(&ws).unwrap();
        std::thread::spawn(|| {
            shutdown_p4_runtime();
        })
        .join()
        .expect("shutdown_p4_runtime from plain non-Tokio OS thread must not panic");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn p4_runtime_read_only_tree_never_mutates_pending_journal() {
        let base = std::env::temp_dir().join(format!("lyon_p4_ro_j_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "state_before").unwrap();

        let (_ws_id, state) = p4_workspace_state_dir(&ws).unwrap();
        let cas = CasStore::open_for_workspace(state.join("cas"), &ws).unwrap();
        let snap1 = cas.capture_snapshot(&ws, None).unwrap();
        std::fs::write(ws.join("a.txt"), "state_after").unwrap();
        let snap2 = cas.capture_snapshot(&ws, None).unwrap();

        let jpath = cas.journal_path_for_workspace(&ws).unwrap();
        let journal = lyon_memory::RewindJournal {
            tx_id: "rw_interrupted_ro_test".into(),
            workspace_id: workspace_id_for_root(&ws).unwrap(),
            workspace_root: std::fs::canonicalize(&ws)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            target_snapshot_ref: snap1.snapshot_ref.clone(),
            rollback_snapshot_ref: snap2.snapshot_ref.clone(),
            phase: "files_applied".into(),
            created_at_ms: lyon_memory::now_ms(),
        };
        std::fs::write(&jpath, serde_json::to_vec(&journal).unwrap()).unwrap();

        // /tree in read-only mode reports warning AND leaves workspace + journal untouched!
        let out = handle_slash_command_with_store("/tree", "", &ws, Some("s_ro"), false, None)
            .unwrap();
        assert!(out.contains("rw_interrupted_ro_test"));
        assert!(jpath.exists(), "read-only /tree must NOT delete pending journal");
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "state_after",
            "read-only /tree must NOT mutate workspace files"
        );

        // /branch in writable mode still refuses while journal is pending instead of mutating files
        assert!(
            handle_slash_command_with_store("/branch", "b2", &ws, Some("s_ro"), true, None)
                .is_err()
        );
        assert!(jpath.exists());

        // Writable `/rewind recover` cleanly recovers and deletes journal
        let rec = handle_slash_command_with_store("/rewind", "recover", &ws, Some("s_ro"), true, None)
            .unwrap();
        assert!(rec.contains("原子恢复"));
        assert!(!jpath.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Item 1-3 wiring: `/run-skill` (real 0-Token replay + single-step self-heal), `/memory`
    /// (real L0-L3 `LocalMemoryStore`) and `/actors` (real `LocalActorPool` dispatch).
    #[test]
    fn p4_runtime_run_skill_memory_and_actors_are_real() {
        let base = std::env::temp_dir().join(format!("lyon_p4_w1b_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("moved")).unwrap();
        std::fs::write(ws.join("a.txt"), "hello-ws\n").unwrap();
        std::fs::write(ws.join("b.txt"), "second-file\n").unwrap();

        // /run-skill before any compiled skill: honest error, no state dir created
        assert!(
            handle_slash_command_with_store("/run-skill", "sk_none", &ws, None, true, None)
                .is_err()
        );

        // Compile a real 2-step skill from two identical successful trajectories.
        let trace = json!({
            "trace_id": "t1",
            "name": "read_two",
            "success": true,
            "calls": [
                { "tool": "read_file", "input": { "path": "a.txt" }, "output": "hello-ws\n" },
                { "tool": "read_file", "input": { "path": "b.txt" }, "output": "second-file\n" }
            ]
        });
        let mut trace2 = trace.clone();
        trace2["trace_id"] = json!("t2");
        for t in [&trace, &trace2] {
            let arg = format!("record {}", serde_json::to_string(t).unwrap());
            handle_slash_command_with_store("/compile-skill", &arg, &ws, None, true, None).unwrap();
        }
        let compiled =
            handle_slash_command_with_store("/compile-skill", "read_two", &ws, None, true, None)
                .unwrap();
        assert!(compiled.contains("编译"), "{compiled}");
        let (_ws_id, state) = resolve_p4_workspace_state_dir(&ws).unwrap();
        let skill_id = LocalSkillStore::open(state.join("skills"))
            .unwrap()
            .list()
            .unwrap()[0]
            .skill_id
            .clone();

        let plain =
            handle_slash_command_with_store("/run-skill", &skill_id, &ws, None, true, None).unwrap();
        assert!(
            plain.contains("0-Token 本地技能回放完成") && plain.contains("steps=2")
                && plain.contains("self_healed=0"),
            "{plain}"
        );

        // Drift step 2: the file moved to `moved/b.txt` -> single-step heal + CAS version bump.
        std::fs::create_dir_all(ws.join("moved")).unwrap();
        std::fs::write(ws.join("moved/b.txt"), "second-file\n").unwrap();
        std::fs::write(ws.join("b.txt"), "drifted\n").unwrap();
        let healed =
            handle_slash_command_with_store("/run-skill", &skill_id, &ws, None, true, None).unwrap();
        assert!(healed.contains("self_healed=1"), "{healed}");
        assert!(healed.contains("hot_updated=true"), "{healed}");
        let store = LocalSkillStore::open(state.join("skills")).unwrap();
        assert_eq!(
            store.load(&skill_id).unwrap().steps[1].input["path"],
            json!("moved/b.txt"),
            "patched selector persisted via CAS"
        );
        assert_eq!(store.load(&skill_id).unwrap().steps[0].input["path"], json!("a.txt"));

        // /memory: real L0-L3 store (status/query/promote) + read-only refusal.
        let empty = handle_slash_command_with_store("/memory", "status", &ws, None, true, None).unwrap();
        assert!(empty.contains("尚未初始化"), "{empty}");
        assert!(!state.join("memory.db").exists(), "read-only /memory status must not create the db");
        let added =
            handle_slash_command_with_store("/memory", "add k1 memory wiring works", &ws, None, true, None)
                .unwrap();
        assert!(added.contains("mem_"), "{added}");
        let status = handle_slash_command_with_store("/memory", "status", &ws, None, true, None).unwrap();
        assert!(status.contains("total=1") && status.contains("L1=1"), "{status}");
        let query =
            handle_slash_command_with_store("/memory", "query wiring", &ws, None, true, None).unwrap();
        assert!(query.contains("memory wiring works"), "{query}");
        let (ws_id, _) = resolve_p4_workspace_state_dir(&ws).unwrap();
        let entry_id = format!("mem_{}_k1", &ws_id[..ws_id.len().min(8)]);
        let promoted =
            handle_slash_command_with_store("/memory", &format!("promote {entry_id} L3"), &ws, None, true, None)
                .unwrap();
        assert!(promoted.contains("L3_user"), "{promoted}");
        assert!(
            handle_slash_command_with_store("/memory", "add k2 ro", &ws, None, false, None).is_err()
        );
        assert!(
            handle_slash_command_with_store("/memory", &format!("promote {entry_id} L0"), &ws, None, false, None)
                .is_err()
        );

        // /actors: REAL spawn + dispatch on the per-workspace LocalActorPool.
        let listed =
            handle_slash_command_with_store("/actors", "a_one ls", &ws, None, true, None).unwrap();
        assert!(listed.contains("a.txt") && listed.contains("执行完成"), "{listed}");
        let read =
            handle_slash_command_with_store("/actors", "a_two read a.txt", &ws, None, true, None)
                .unwrap();
        assert!(read.contains("hello-ws"), "{read}");
        let ready =
            handle_slash_command_with_store("/actors", "status", &ws, None, true, None).unwrap();
        assert!(ready.contains("本地 Actor 池就绪"), "{ready}");
        let grepped =
            handle_slash_command_with_store("/actors", "a_three grep hello-ws", &ws, None, true, None)
                .unwrap();
        assert!(grepped.contains("a.txt"), "{grepped}");
        let gone = handle_slash_command_with_store("/actors", "shutdown", &ws, None, true, None)
            .unwrap();
        assert!(gone.contains("关闭"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
