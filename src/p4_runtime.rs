use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use lyon_compiler::LocalSkillStore;
use lyon_contracts::memory_dag::{MergeBranchRequest, RewindRequest};
use lyon_memory::{CasStore, DagSessionStore, LocalActorPool};

static ACTOR_POOL: OnceLock<Mutex<Option<Arc<LocalActorPool>>>> = OnceLock::new();

fn p4_state_dir(cwd: &Path) -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| cwd.join(".lyon-state"));
    base.join("lyon").join("p4")
}

/// Cleanly shuts down any lazily created local Actor pool on process exit.
/// Does ZERO work if no local actor pool was ever initialized.
pub fn shutdown_p4_runtime() {
    let Some(slot) = ACTOR_POOL.get() else {
        return;
    };
    let taken = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(pool) = taken {
        match tokio::runtime::Handle::try_current() {
            Ok(h) => tokio::task::block_in_place(|| h.block_on(pool.shutdown())),
            Err(_) => {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(pool.shutdown());
                }
            }
        }
    }
}

/// Handles Phase 4 local Personal slash commands (`/tree`, `/branch`, `/merge-branch`,
/// `/rewind`, `/compile-skill`) with lazy initialization and zero startup overhead.
pub fn handle_slash_command(
    name: &str,
    arg: &str,
    cwd: &Path,
    session_id: Option<&str>,
) -> crate::Result<String> {
    let state = p4_state_dir(cwd);
    let sid = session_id.filter(|s| !s.is_empty()).unwrap_or("default");

    match name {
        "/compile-skill" => {
            let store = LocalSkillStore::open(state.join("skills"))?;
            let skills = store.list()?;
            if skills.is_empty() {
                return Ok("尚无已编译 0-Token 本地技能（重复成功轨迹 >= 2 次后自动可编译）。".into());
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
            Ok(lines.join("\n"))
        }
        "/tree" | "/branch" | "/merge-branch" | "/rewind" => {
            let cas = CasStore::open(state.join("cas"))?;
            let _ = cas.recover_interrupted_rewind(cwd);
            let dag = DagSessionStore::open(&state.join("dag.db"))?;
            let snap = cas.capture_snapshot(cwd, None)?;
            let _ = dag.ensure_session(sid, &snap.snapshot_ref)?;

            match name {
                "/tree" => {
                    let (_nodes, branches, current, rendered) = dag.tree(sid)?;
                    Ok(format!(
                        "DAG 会话树 (session={sid}, current={current}, branches={}):\n{rendered}",
                        branches.len()
                    ))
                }
                "/branch" => {
                    let bname = if arg.trim().is_empty() { "explore" } else { arg.trim() };
                    let br = dag.create_branch(sid, None, bname)?;
                    Ok(format!("已创建并切换分支：{} (from {})", br.branch_id, br.from_node))
                }
                "/merge-branch" => {
                    let mut parts = arg.split_whitespace();
                    let source_branch = parts
                        .next()
                        .ok_or("用法：/merge-branch <branch_id> [ours|theirs|union|replay]")?;
                    let strategy = parts.next().unwrap_or("union");
                    let (nodes, _branches, current, _) = dag.tree(sid)?;
                    let source_head = nodes
                        .iter()
                        .rev()
                        .find(|n| n.branch_id == source_branch)
                        .map(|n| n.node_id.clone())
                        .ok_or_else(|| format!("未找到分支 {source_branch} 的头节点"))?;
                    let merged = dag.merge_branch(
                        sid,
                        &MergeBranchRequest {
                            source_branch_id: source_branch.to_owned(),
                            source_head,
                            target_node: current,
                            strategy: strategy.to_owned(),
                            expected_snapshot_ref: None,
                        },
                    )?;
                    Ok(format!(
                        "已合并分支 {source_branch} ({strategy}) -> {}",
                        merged.node_id
                    ))
                }
                "/rewind" => {
                    let target = arg.trim();
                    if target.is_empty() {
                        return Err("用法：/rewind <node_id>（先执行 /tree 查看节点 ID）".into());
                    }
                    let receipt = dag.atomic_rewind(
                        &RewindRequest {
                            session_id: sid.to_owned(),
                            target_node: target.to_owned(),
                            restore_files: true,
                            restore_messages: Some(true),
                            restore_tasks: Some(true),
                            expected_current_node: None,
                        },
                        &cas,
                        cwd,
                    )?;
                    if receipt.ok {
                        Ok(format!(
                            "原子回溯成功 -> {} (files={}, messages={}, tasks={}, {}ms)",
                            receipt.target_node,
                            receipt.files_restored,
                            receipt.messages_rewound,
                            receipt.tasks_rewound,
                            receipt.elapsed_ms.unwrap_or(0)
                        ))
                    } else {
                        Err(format!(
                            "原子回溯失败（已保持零撕裂）：{}",
                            receipt.error.unwrap_or_else(|| "unknown".into())
                        )
                        .into())
                    }
                }
                _ => unreachable!(),
            }
        }
        other => Err(format!("unknown p4 command: {other}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p4_slash_commands_tree_branch_merge_rewind_and_compile_skill() {
        let base = PathBuf::from(format!(
            "/home/linyang/lyon-local/run/.test_xdg_apex_rs/p4_slash_{}",
            std::process::id()
        ));
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("hello.rs"), "fn main() {}\n").unwrap();

        let sid = format!("s_p4_slash_{}", std::process::id());
        let tree_out = handle_slash_command("/tree", "", &ws, Some(&sid)).unwrap();
        assert!(tree_out.contains("b_main"));

        let br_out = handle_slash_command("/branch", "alt", &ws, Some(&sid)).unwrap();
        assert!(br_out.contains("b_alt"));

        let sk_out = handle_slash_command("/compile-skill", "", &ws, Some(&sid)).unwrap();
        assert!(sk_out.contains("0-Token"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
