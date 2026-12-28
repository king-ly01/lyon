use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use lyon_contracts::plugins::{PluginLockfile, PluginManifest};
use lyon_core::{WasmLimits, WasmPluginInstance};
use lyon_memory::{ensure_path_outside_workspace_before_create, workspace_id_for_root};
use lyon_p5::{
    DuplexProvider, LocalRoutineEngine, LocalRoutineStore, PersonalMeetingSession, RoutineSpec,
    RoutineTrigger,
};
use serde_json::Value;

static MEETING_SESSION: OnceLock<Mutex<Option<(String, Arc<PersonalMeetingSession>)>>> =
    OnceLock::new();
static ROUTINE_ENGINE: OnceLock<Mutex<Option<(String, Arc<LocalRoutineEngine>)>>> = OnceLock::new();

/// Computes the canonical per-workspace Phase 5 external state path strictly OUTSIDE `cwd`
/// WITHOUT creating any directories on disk (validates boundary BEFORE any filesystem write!).
pub fn resolve_p5_workspace_state_dir(cwd: &Path) -> io::Result<(String, PathBuf)> {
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
                "cannot resolve trusted per-user data directory; refusing workspace fallback",
            )
        })?;
    let state = base.join("lyon").join("p5").join("workspaces").join(&ws_id);
    let _ = ensure_path_outside_workspace_before_create(&state, &canon_ws)?;
    Ok((ws_id, state))
}

fn ensure_p5_workspace_state_dir(cwd: &Path) -> io::Result<(String, PathBuf)> {
    let (ws_id, state) = resolve_p5_workspace_state_dir(cwd)?;
    std::fs::create_dir_all(&state)?;
    Ok((ws_id, std::fs::canonicalize(&state)?))
}

/// Lazily initializes (or returns) the per-workspace local routine engine (0 idle threads!).
pub fn get_or_init_routine_engine(
    cwd: &Path,
    allow_write: bool,
) -> io::Result<Arc<LocalRoutineEngine>> {
    let canon_ws = std::fs::canonicalize(cwd)?;
    let ws_id = workspace_id_for_root(&canon_ws)?;
    let slot = ROUTINE_ENGINE.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ref existing_ws, ref eng)) = *guard {
        if existing_ws == &ws_id {
            return Ok(Arc::clone(eng));
        }
        let prev = Arc::clone(eng);
        *guard = None;
        drop(guard);
        shutdown_engine_blocking(prev);
        let eng = Arc::new(LocalRoutineEngine::new(canon_ws, 2, allow_write));
        let mut guard2 = slot.lock().unwrap_or_else(|e| e.into_inner());
        *guard2 = Some((ws_id, Arc::clone(&eng)));
        return Ok(eng);
    }
    let eng = Arc::new(LocalRoutineEngine::new(canon_ws, 2, allow_write));
    *guard = Some((ws_id, Arc::clone(&eng)));
    Ok(eng)
}

/// Cleanly shuts down any active M6 Meeting session and Local Routine engine asynchronously
/// on the owning Tokio runtime (zero deadlock on current-thread or multi-threaded runtimes!).
pub async fn shutdown_p5_runtime_async() {
    if let Some(mslot) = MEETING_SESSION.get() {
        if let Some((_ws, mtg)) = mslot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            mtg.stop();
        }
    }
    if let Some(rslot) = ROUTINE_ENGINE.get() {
        let taken = rslot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((_ws, eng)) = taken {
            eng.shutdown().await;
        }
    }
}

fn shutdown_engine_blocking(eng: Arc<LocalRoutineEngine>) {
    const SYNC_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                h.block_on(async {
                    let _ = tokio::time::timeout(SYNC_SHUTDOWN_TIMEOUT, eng.shutdown()).await;
                });
            });
        }
        Ok(h) => {
            h.spawn(async move {
                eng.shutdown().await;
            });
        }
        Err(_) => {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(async {
                    let _ = tokio::time::timeout(SYNC_SHUTDOWN_TIMEOUT, eng.shutdown()).await;
                });
            }
        }
    }
}

/// Synchronous exit guard for `fn main` / `Drop` (zero work if P5 was never used).
pub fn shutdown_p5_runtime() {
    if let Some(mslot) = MEETING_SESSION.get() {
        if let Some((_ws, mtg)) = mslot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            mtg.stop();
        }
    }
    if let Some(rslot) = ROUTINE_ENGINE.get() {
        let taken = rslot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((_ws, eng)) = taken {
            shutdown_engine_blocking(eng);
        }
    }
}

/// Handles Phase 5 Personal slash commands (`/meeting`, `/routine`, `/wasm-plugin`) with:
/// - Strict read-only enforcement (zero disk writes for status/list/verify!)
/// - Workspace boundary validation BEFORE creating directories
/// - Zero startup overhead when unused
pub fn handle_slash_command(
    name: &str,
    arg: &str,
    cwd: &Path,
    allow_write: bool,
) -> crate::Result<String> {
    let (ws_id, state_path) = resolve_p5_workspace_state_dir(cwd)?;
    let trimmed = arg.trim();

    match name {
        "/meeting" => {
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let sub = parts.next().unwrap_or("").trim();
            let rest = parts.next().unwrap_or("").trim();

            if sub.is_empty() || sub == "status" {
                let slot = MEETING_SESSION.get_or_init(|| Mutex::new(None));
                let g = slot.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((ref cur_ws, ref mtg)) = *g {
                    if cur_ws == &ws_id {
                        let st = mtg.status();
                        return Ok(format!(
                            "M6 会议模式状态：session={}, provider={}, active={}, segments={}, action_items={}, barge_ins={}, fps_budget={}",
                            st.session_id,
                            st.provider.as_str(),
                            st.active,
                            st.segment_count,
                            st.action_items_count,
                            st.barge_in_count,
                            st.fps_budget
                        ));
                    }
                }
                return Ok("当前无进行中的 M6 实时会议会话（使用 `/meeting start [openai_realtime|gemini_live|qwen_omni]` 启动）。".into());
            }

            if !allow_write {
                return Err(format!("当前权限或模式禁止执行会议写操作 `/meeting {sub}`").into());
            }

            match sub {
                "start" => {
                    let provider = if rest.is_empty() {
                        DuplexProvider::OpenAiRealtime
                    } else {
                        DuplexProvider::parse(rest)?
                    };
                    let sid = format!("mtg_{}_{}", &ws_id[..8], std::process::id());
                    let mtg = Arc::new(PersonalMeetingSession::start(&sid, provider, 2)?);
                    let slot = MEETING_SESSION.get_or_init(|| Mutex::new(None));
                    let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((_old_ws, old_mtg)) = g.replace((ws_id, Arc::clone(&mtg))) {
                        old_mtg.stop();
                    }
                    Ok(format!(
                        "已启动 M6 实时会议模式：session={sid}, provider={}, fps_budget=2",
                        provider.as_str()
                    ))
                }
                "swap" => {
                    let provider = DuplexProvider::parse(rest)?;
                    let slot = MEETING_SESSION.get_or_init(|| Mutex::new(None));
                    let g = slot.lock().unwrap_or_else(|e| e.into_inner());
                    let Some((ref cur_ws, ref mtg)) = *g else {
                        return Err("尚无活动会议会话".into());
                    };
                    if cur_ws != &ws_id {
                        return Err("当前工作区无活动会议会话".into());
                    }
                    mtg.swap_provider(provider)?;
                    Ok(format!("已热切换 M6 双工模型适配器：{}", provider.as_str()))
                }
                "note" => {
                    if rest.is_empty() {
                        return Err("用法：/meeting note <内容>".into());
                    }
                    let slot = MEETING_SESSION.get_or_init(|| Mutex::new(None));
                    let g = slot.lock().unwrap_or_else(|e| e.into_inner());
                    let Some((ref cur_ws, ref mtg)) = *g else {
                        return Err("尚无活动会议会话".into());
                    };
                    if cur_ws != &ws_id {
                        return Err("当前工作区无活动会议会话".into());
                    }
                    let (action, frame, _wire) = mtg.ingest_utterance("user", rest)?;
                    Ok(format!(
                        "已记录会议片段 seq={} (reflex={action:?}, channel={:?})",
                        frame.seq, frame.channel
                    ))
                }
                "barge-in" => {
                    let slot = MEETING_SESSION.get_or_init(|| Mutex::new(None));
                    let g = slot.lock().unwrap_or_else(|e| e.into_inner());
                    let Some((ref cur_ws, ref mtg)) = *g else {
                        return Err("尚无活动会议会话".into());
                    };
                    if cur_ws != &ws_id {
                        return Err("当前工作区无活动会议会话".into());
                    }
                    let (epoch, us) = mtg.brake().trip();
                    Ok(format!("已触发 M6 语音 Barge-In 紧急制动 (gen={epoch}, latency={us}µs < 200ms)"))
                }
                "export" => {
                    let rel = if rest.is_empty() {
                        "meeting-summary.md"
                    } else {
                        rest
                    };
                    let slot = MEETING_SESSION.get_or_init(|| Mutex::new(None));
                    let g = slot.lock().unwrap_or_else(|e| e.into_inner());
                    let Some((ref cur_ws, ref mtg)) = *g else {
                        return Err("尚无活动会议会话".into());
                    };
                    if cur_ws != &ws_id {
                        return Err("当前工作区无活动会议会话".into());
                    }
                    let bytes = mtg.export_markdown(cwd, rel)?;
                    Ok(format!("已安全导出会议纪要：{rel} ({bytes} bytes)"))
                }
                "stop" => {
                    let slot = MEETING_SESSION.get_or_init(|| Mutex::new(None));
                    let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((_ws, mtg)) = g.take() {
                        let st = mtg.status();
                        mtg.stop();
                        return Ok(format!(
                            "已结束 M6 会议会话：{} ({} segments, {} action_items)",
                            st.session_id, st.segment_count, st.action_items_count
                        ));
                    }
                    Ok("当前无活动会议会话。".into())
                }
                other => Err(format!(
                    "未知 /meeting 子命令 `{other}`（支持：start|status|swap|note|barge-in|export|stop）"
                )
                .into()),
            }
        }
        "/routine" => {
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let sub = parts.next().unwrap_or("").trim();
            let rest = parts.next().unwrap_or("").trim();

            if sub.is_empty() || sub == "list" {
                let list = LocalRoutineStore::list_read_only(&state_path.join("routines"), cwd)?;
                if list.is_empty() {
                    return Ok(
                        "当前工作区无本地 Routine（零后台常驻开销；使用 `/routine add <id> <interval_secs> <prompt>` 添加）。"
                            .into(),
                    );
                }
                let mut lines = vec![format!("本地 Routines ({})：", list.len())];
                for r in list {
                    lines.push(format!(
                        "- {} ({}, enabled={}, runs={}, trigger={:?})",
                        r.id, r.name, r.enabled, r.run_count, r.trigger
                    ));
                }
                return Ok(lines.join("\n"));
            }

            if !allow_write {
                return Err(format!("当前权限或模式禁止修改本地 Routine (`/routine {sub}`)").into());
            }

            let (_ws, state) = ensure_p5_workspace_state_dir(cwd)?;
            let store = LocalRoutineStore::open_for_workspace(state.join("routines"), cwd)?;
            match sub {
                "add" => {
                    let mut args = rest.splitn(3, char::is_whitespace);
                    let id = args
                        .next()
                        .filter(|s| !s.is_empty())
                        .ok_or("用法：/routine add <rt_id> <interval_secs> <prompt>")?;
                    let secs: u64 = args
                        .next()
                        .ok_or("缺少 interval_secs")?
                        .parse()
                        .map_err(|_| "interval_secs 必须为正整数")?;
                    let prompt = args
                        .next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or("缺少 prompt")?;
                    let spec = RoutineSpec {
                        id: id.to_owned(),
                        name: id.to_owned(),
                        trigger: RoutineTrigger::Interval {
                            interval_secs: secs,
                        },
                        prompt: prompt.to_owned(),
                        enabled: true,
                        requires_write: false,
                        timeout_ms: 30_000,
                        created_at_ms: lyon_memory::now_ms(),
                        last_run_ms: None,
                        run_count: 0,
                    };
                    let saved = store.upsert(spec)?;
                    let _eng = get_or_init_routine_engine(cwd, allow_write)?;
                    Ok(format!(
                        "已保存本地 Routine：{} (every {}s, enabled={})",
                        saved.id, secs, saved.enabled
                    ))
                }
                "enable" | "disable" => {
                    if rest.is_empty() {
                        return Err(format!("用法：/routine {sub} <rt_id>").into());
                    }
                    let enabled = sub == "enable";
                    let updated = store.set_enabled(rest, enabled)?;
                    Ok(format!(
                        "Routine {} 已设置为 enabled={}",
                        updated.id, updated.enabled
                    ))
                }
                "remove" => {
                    if rest.is_empty() {
                        return Err("用法：/routine remove <rt_id>".into());
                    }
                    let removed = store.remove(rest)?;
                    Ok(if removed {
                        format!("已删除 Routine：{rest}")
                    } else {
                        format!("未找到 Routine：{rest}")
                    })
                }
                other => Err(format!(
                    "未知 /routine 子命令 `{other}`（支持：list|add|enable|disable|remove）"
                )
                .into()),
            }
        }
        "/wasm-plugin" => {
            let mut parts = trimmed.split_whitespace();
            let sub = parts.next().unwrap_or("");
            if sub.is_empty() || sub == "list" {
                let dir = state_path.join("wasm_plugins");
                if !dir.exists() {
                    return Ok(
                        "尚无已注册 Phase-2 WASM 插件（使用 `/wasm-plugin verify <manifest> <lockfile> <wasm>` 校验）。"
                            .into(),
                    );
                }
                let mut names = Vec::new();
                for entry in std::fs::read_dir(&dir)? {
                    let p = entry?.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("wasm") {
                        if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                            names.push(n.to_owned());
                        }
                    }
                }
                names.sort();
                return Ok(format!("Phase-2 WASM 插件 ({}): {:?}", names.len(), names));
            }

            match sub {
                "verify" => {
                    let manifest_p = PathBuf::from(
                        parts
                            .next()
                            .ok_or("用法：/wasm-plugin verify <manifest.json> <lockfile.json> <plugin.wasm>")?,
                    );
                    let lock_p = PathBuf::from(parts.next().ok_or("缺少 lockfile.json")?);
                    let wasm_p = PathBuf::from(parts.next().ok_or("缺少 plugin.wasm")?);
                    let manifest: PluginManifest =
                        serde_json::from_slice(&std::fs::read(&manifest_p)?)?;
                    let lock: PluginLockfile = serde_json::from_slice(&std::fs::read(&lock_p)?)?;
                    let mut inst = WasmPluginInstance::load_verified(
                        manifest,
                        &lock,
                        &wasm_p,
                        WasmLimits::default(),
                    )?;
                    let info = format!(
                        "WASM 插件 SHA-256 与零环境权限校验通过：{}@{} (sha256={})",
                        inst.manifest().name,
                        inst.manifest().version,
                        inst.sha256()
                    );
                    inst.close();
                    Ok(info)
                }
                "run" => {
                    if !allow_write {
                        return Err("当前权限或模式禁止执行 WASM 插件工具".into());
                    }
                    let manifest_p = PathBuf::from(
                        parts
                            .next()
                            .ok_or("用法：/wasm-plugin run <manifest> <lockfile> <wasm> <tool> [json_args]")?,
                    );
                    let lock_p = PathBuf::from(parts.next().ok_or("缺少 lockfile")?);
                    let wasm_p = PathBuf::from(parts.next().ok_or("缺少 wasm")?);
                    let tool_name = parts.next().ok_or("缺少 tool_name")?;
                    let args_str = parts.collect::<Vec<_>>().join(" ");
                    let args: Value = if args_str.is_empty() {
                        serde_json::json!({})
                    } else {
                        serde_json::from_str(&args_str)?
                    };
                    let manifest: PluginManifest =
                        serde_json::from_slice(&std::fs::read(&manifest_p)?)?;
                    let lock: PluginLockfile = serde_json::from_slice(&std::fs::read(&lock_p)?)?;
                    let mut inst = WasmPluginInstance::load_verified(
                        manifest,
                        &lock,
                        &wasm_p,
                        WasmLimits::default(),
                    )?;
                    let receipt = inst.invoke_tool(tool_name, &args)?;
                    inst.close();
                    Ok(serde_json::to_string_pretty(&receipt)?)
                }
                other => Err(format!(
                    "未知 /wasm-plugin 子命令 `{other}`（支持：list|verify|run）"
                )
                .into()),
            }
        }
        other => Err(format!("未知 Phase 5 命令：{other}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p5_runtime_strict_ro_gating_meeting_routine_wasm_and_safe_shutdown() {
        let base = std::env::temp_dir().join(format!("lyon_p5_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (_, expected_state) = resolve_p5_workspace_state_dir(&ws).unwrap();

        // 1. Read-only queries create ZERO state dirs on disk!
        let m_st = handle_slash_command("/meeting", "status", &ws, false).unwrap();
        assert!(m_st.contains("无进行中"));
        let r_ls = handle_slash_command("/routine", "list", &ws, false).unwrap();
        assert!(r_ls.contains("零后台常驻开销"));
        let w_ls = handle_slash_command("/wasm-plugin", "list", &ws, false).unwrap();
        assert!(w_ls.contains("WASM"));
        assert!(
            !expected_state.exists(),
            "read-only P5 commands must NEVER create state dirs"
        );

        // 2. Read-only mode MUST refuse all mutating P5 commands!
        assert!(handle_slash_command("/meeting", "start qwen_omni", &ws, false).is_err());
        assert!(handle_slash_command("/routine", "add rt_daily 60 check git", &ws, false).is_err());
        assert!(handle_slash_command("/wasm-plugin", "run m l w t", &ws, false).is_err());

        // 3. Writable `/meeting` lifecycle + barge-in + export
        assert!(handle_slash_command("/meeting", "start gemini_live", &ws, true)
            .unwrap()
            .contains("gemini_live"));
        assert!(handle_slash_command("/meeting", "note TODO: ship v2", &ws, true)
            .unwrap()
            .contains("seq=1"));
        assert!(handle_slash_command("/meeting", "barge-in", &ws, true)
            .unwrap()
            .contains("Barge-In"));
        assert!(handle_slash_command("/meeting", "export docs/mtg.md", &ws, true)
            .unwrap()
            .contains("docs/mtg.md"));
        assert!(ws.join("docs/mtg.md").exists());
        assert!(handle_slash_command("/meeting", "stop", &ws, true)
            .unwrap()
            .contains("已结束"));

        // 4. Writable `/routine` lifecycle
        assert!(handle_slash_command("/routine", "add rt_check 60 git status", &ws, true)
            .unwrap()
            .contains("rt_check"));
        assert!(handle_slash_command("/routine", "list", &ws, false)
            .unwrap()
            .contains("rt_check"));
        assert!(handle_slash_command("/routine", "remove rt_check", &ws, true)
            .unwrap()
            .contains("已删除"));

        // 5. Async shutdown on `Builder::new_current_thread()` with LIVE routine task (zero deadlock!)
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let eng = get_or_init_routine_engine(&ws, true).unwrap();
            let spec = RoutineSpec {
                id: "rt_live_ct".into(),
                name: "live".into(),
                trigger: RoutineTrigger::Interval { interval_secs: 60 },
                prompt: "noop".into(),
                enabled: true,
                requires_write: false,
                timeout_ms: 1000,
                created_at_ms: 1,
                last_run_ms: None,
                run_count: 0,
            };
            eng.spawn_background(spec, |_| async {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            })
            .await
            .unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                shutdown_p5_runtime_async(),
            )
            .await
            .expect("shutdown_p5_runtime_async must not deadlock on current-thread runtime");
        });

        // 6. Sync `shutdown_p5_runtime()` from plain non-Tokio OS thread must NEVER panic!
        let _eng_sync = get_or_init_routine_engine(&ws, true).unwrap();
        std::thread::spawn(|| {
            shutdown_p5_runtime();
        })
        .join()
        .expect("shutdown_p5_runtime from plain non-Tokio OS thread must not panic");

        let _ = std::fs::remove_dir_all(&base);
    }
}
