use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use lyon_contracts::plugins::{PluginLockfile, PluginManifest};
use lyon_core::{WasmLimits, WasmPluginInstance};
use lyon_desktop_client::ManagedDesktopClient;
use lyon_memory::{ensure_path_outside_workspace_before_create, workspace_id_for_root};
use lyon_p5::{
    DuplexProvider, LocalAssetStore, LocalHiddenBotEngine, LocalHiddenBotStore,
    LocalRoutineEngine, LocalRoutineStore, PersonalMeetingSession, ReflexAction, RoutineCallback,
    RoutineRunReceipt, RoutineSpec, RoutineTrigger, MAX_BARGE_IN_CANCEL_MS,
};
use serde_json::Value;

mod personal;

/// #14: Workspace-isolated M6 meeting sessions keyed by canonical `workspace_id`.
static MEETING_SESSIONS: OnceLock<Mutex<HashMap<String, Arc<PersonalMeetingSession>>>> =
    OnceLock::new();
/// Workspace-isolated Routine engines keyed by canonical `workspace_id`.
static ROUTINE_ENGINES: OnceLock<Mutex<HashMap<String, Arc<LocalRoutineEngine>>>> =
    OnceLock::new();
/// Workspace-isolated Hidden Bot engines keyed by canonical `workspace_id`.
static BOT_ENGINES: OnceLock<Mutex<HashMap<String, Arc<LocalHiddenBotEngine>>>> = OnceLock::new();
/// Workspace-isolated agent engines reused by Routine / Hidden-Bot trigger fires.
type TurnEngineMap = HashMap<String, (bool, Arc<crate::engine::Engine>)>;
static TURN_ENGINES: OnceLock<Mutex<TurnEngineMap>> = OnceLock::new();

fn turn_engines() -> &'static Mutex<TurnEngineMap> {
    TURN_ENGINES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Background-turn models by canonical workspace. Production always resolves the
/// user's profile; a test points one temporary workspace at a loopback model without
/// touching process-wide configuration.
static TURN_MODELS: OnceLock<Mutex<HashMap<PathBuf, crate::model::Model>>> = OnceLock::new();

fn turn_models() -> &'static Mutex<HashMap<PathBuf, crate::model::Model>> {
    TURN_MODELS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) fn set_turn_model(workspace: &Path, model: Option<crate::model::Model>) {
    let mut models = turn_models().lock().unwrap_or_else(|e| e.into_inner());
    match model {
        Some(model) => {
            models.insert(workspace.to_path_buf(), model);
        }
        None => {
            models.remove(workspace);
        }
    }
}

/// The real agent engine for `cwd`: one per workspace (and write mode), wired to the
/// configured provider, the shared session store and the workspace tool set.
fn workspace_engine(cwd: &Path, allow_write: bool) -> crate::Result<Arc<crate::engine::Engine>> {
    let canon = std::fs::canonicalize(cwd)?;
    let ws_id = workspace_id_for_root(&canon)?;
    let mut guard = turn_engines().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((write, engine)) = guard.get(&ws_id)
        && *write == allow_write
    {
        return Ok(Arc::clone(engine));
    }
    let model = match turn_models().lock().unwrap_or_else(|e| e.into_inner()).get(&canon).cloned() {
        Some(model) => model,
        None => crate::profiles::selection(false)?
            .startup()?
            .ok_or("no model profile configured for background turns")?,
    };
    let dir = crate::platform::data_root()?;
    std::fs::create_dir_all(&dir)?;
    let store = crate::store::Store::open(&dir.join("sessions.db"))?.in_directory(&canon)?;
    let tools = crate::tools::Tools::new(&canon, allow_write, true)?;
    let engine = crate::engine::Engine::new(model, store, Some(tools.clone()), 2)?.local(tools);
    let engine = Arc::new(engine);
    guard.insert(ws_id, (allow_write, Arc::clone(&engine)));
    Ok(engine)
}

fn meetings_map() -> &'static Mutex<HashMap<String, Arc<PersonalMeetingSession>>> {
    MEETING_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn engines_map() -> &'static Mutex<HashMap<String, Arc<LocalRoutineEngine>>> {
    ROUTINE_ENGINES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn bot_engines_map() -> &'static Mutex<HashMap<String, Arc<LocalHiddenBotEngine>>> {
    BOT_ENGINES.get_or_init(|| Mutex::new(HashMap::new()))
}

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
    let mut guard = engines_map().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(eng) = guard.get(&ws_id)
        && eng.allow_write() == allow_write {
            return Ok(Arc::clone(eng));
        }
    let eng = Arc::new(LocalRoutineEngine::new(canon_ws, 2, allow_write));
    guard.insert(ws_id, Arc::clone(&eng));
    Ok(eng)
}

/// Shuts down ONLY the routine engine belonging to `cwd`'s canonical workspace (#14).
/// Never touches any other workspace's routine engine OR any workspace's active meeting session!
pub async fn shutdown_workspace_routine_engine_async(cwd: &Path) -> io::Result<bool> {
    let canon_ws = std::fs::canonicalize(cwd)?;
    let ws_id = workspace_id_for_root(&canon_ws)?;
    let taken = engines_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&ws_id);
    let bot = bot_engines_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&ws_id);
    let bot_present = bot.is_some();
    if let Some(bot) = bot {
        bot.shutdown().await;
    }
    if let Some(eng) = taken {
        eng.shutdown().await;
        Ok(true)
    } else {
        Ok(bot_present)
    }
}

/// Cleanly shuts down ALL workspace M6 Meeting sessions and Local Routine engines asynchronously
/// on the owning Tokio runtime (cancellation-safe, zero deadlock!).
#[cfg_attr(not(test), allow(dead_code))]
pub async fn shutdown_p5_runtime_async() {
    if let Some(mslot) = MEETING_SESSIONS.get() {
        let drained: Vec<Arc<PersonalMeetingSession>> = mslot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        for mtg in drained {
            mtg.stop();
        }
    }
    if let Some(rslot) = ROUTINE_ENGINES.get() {
        let drained: Vec<Arc<LocalRoutineEngine>> = rslot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        for eng in drained {
            eng.shutdown().await;
        }
    }
    if let Some(bslot) = BOT_ENGINES.get() {
        let drained: Vec<Arc<LocalHiddenBotEngine>> = bslot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        for eng in drained {
            eng.shutdown().await;
        }
    }
}

fn shutdown_engines_blocking(engines: Vec<Arc<LocalRoutineEngine>>) {
    const SYNC_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
    if engines.is_empty() {
        return;
    }
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                h.block_on(async {
                    for eng in engines {
                        let _ = tokio::time::timeout(SYNC_SHUTDOWN_TIMEOUT, eng.shutdown()).await;
                    }
                });
            });
        }
        Ok(h) => {
            h.spawn(async move {
                for eng in engines {
                    eng.shutdown().await;
                }
            });
        }
        Err(_) => {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(async {
                    for eng in engines {
                        let _ = tokio::time::timeout(SYNC_SHUTDOWN_TIMEOUT, eng.shutdown()).await;
                    }
                });
            }
        }
    }
}

/// Synchronous exit guard for `fn main` / `Drop` (zero work if P5 was never used).
pub fn shutdown_p5_runtime() {
    if let Some(mslot) = MEETING_SESSIONS.get() {
        let drained: Vec<Arc<PersonalMeetingSession>> = mslot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        for mtg in drained {
            mtg.stop();
        }
    }
    if let Some(rslot) = ROUTINE_ENGINES.get() {
        let drained: Vec<Arc<LocalRoutineEngine>> = rslot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        shutdown_engines_blocking(drained);
    }
    if let Some(bslot) = BOT_ENGINES.get() {
        let drained: Vec<Arc<LocalRoutineEngine>> = bslot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| Arc::clone(v.routine_engine()))
            .collect();
        shutdown_engines_blocking(drained);
    }
}

/// Lazily initializes (or returns) the per-workspace Hidden Bot engine (0 idle threads!).
pub fn get_or_init_bot_engine(
    cwd: &Path,
    allow_write: bool,
) -> io::Result<Arc<LocalHiddenBotEngine>> {
    let canon_ws = std::fs::canonicalize(cwd)?;
    let ws_id = workspace_id_for_root(&canon_ws)?;
    let (_id, state) = ensure_p5_workspace_state_dir(cwd)?;
    let mut guard = bot_engines_map().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(eng) = guard.get(&ws_id)
        && eng.routine_engine().allow_write() == allow_write
    {
        return Ok(Arc::clone(eng));
    }
    if let Some(prev) = guard.remove(&ws_id) {
        shutdown_engines_blocking(vec![Arc::clone(prev.routine_engine())]);
    }
    let store = LocalHiddenBotStore::open_for_workspace(state.join("hidden_bots"), cwd)?;
    let eng = Arc::new(LocalHiddenBotEngine::new(canon_ws, store, 2, allow_write));
    guard.insert(ws_id, Arc::clone(&eng));
    Ok(eng)
}

/// Real engine-dispatch callback shared by scheduled **Routines** and **Hidden Bots**:
/// every trigger fire (interval / file-watch / webhook / desktop event) executes a genuine
/// `Engine::run_turn` in its workspace, appends the outcome to the activity timeline, and
/// persists the run receipt (`{ws}.routine_results.json`).
fn make_dispatch_callback(
    kind: &'static str,
    routine_store: LocalRoutineStore,
    asset_store: LocalAssetStore,
    workspace: PathBuf,
    allow_write: bool,
) -> RoutineCallback {
    Arc::new(move |spec: RoutineSpec| {
        let routine_store = routine_store.clone();
        let asset_store = asset_store.clone();
        let workspace = workspace.clone();
        Box::pin(async move {
            dispatch_fire(kind, &routine_store, &asset_store, &workspace, allow_write, &spec).await
        })
    })
}

async fn dispatch_fire(
    kind: &'static str,
    routine_store: &LocalRoutineStore,
    asset_store: &LocalAssetStore,
    workspace: &Path,
    allow_write: bool,
    spec: &RoutineSpec,
) -> io::Result<String> {
    let started = std::time::Instant::now();
    let session = background_session_id(workspace, kind, &spec.id)?;
    let outcome: io::Result<crate::engine::TurnSummary> =
        match workspace_engine(workspace, allow_write).map_err(io::Error::other) {
            Ok(engine) => {
                let title = format!("{kind} `{}`", spec.id);
                engine.ensure_session(&session, &title).await.map_err(io::Error::other)?;
                engine.run_turn(&session, &spec.prompt).await.map_err(io::Error::other)
            }
        Err(error) => Err(error),
    };
    let (ok, output, error) = match &outcome {
        Ok(summary) => (
            true,
            format!(
                "{kind} `{}` fired ({:?}): {} (requests={}, tools={}, tokens={})",
                spec.id,
                spec.trigger,
                summary.text,
                summary.requests,
                summary.tool_calls,
                summary.total_tokens
            ),
            None,
        ),
        Err(error) => (
            false,
            format!("{kind} `{}` fired ({:?}) failed: {error}", spec.id, spec.trigger),
            Some(error.to_string()),
        ),
    };
    asset_store.record_activity(kind, &output)?;
    routine_store.save_last_result(&RoutineRunReceipt {
        routine_id: spec.id.clone(),
        ok,
        output: output.clone(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        error,
    })?;
    if kind == "routine" {
        routine_store.record_run(&spec.id)?;
    }
    outcome.map(|_| output)
}

/// Deterministic background session id, scoped to the workspace that owns the routine or
/// hidden bot. The session store is shared and keyed by `(id, cwd)`, so two workspaces
/// scheduling the same routine id must never derive the same session row.
fn background_session_id(workspace: &Path, kind: &str, id: &str) -> io::Result<String> {
    let canon = std::fs::canonicalize(workspace)?;
    let ws_id = workspace_id_for_root(&canon)?;
    let tag: String = ws_id.chars().take(16).collect();
    Ok(format!("{kind}-{tag}-{id}"))
}

/// Async Phase 5 Personal slash command handler wiring:
/// - Real `ManagedDesktopClient` forwarding for `/meeting note` & `/meeting barge-in` (`<200ms` hard deadline)
/// - Workspace-isolated meeting sessions (`HashMap<workspace_id, ...>`)
/// - Real on-demand trigger scheduling & cancellation for `/routine add|enable|disable|remove|run`
///   (dropping active background tasks back to 0 when the last enabled routine stops!)
/// - Strictly read-only status/list/verify queries creating zero disk state
pub async fn handle_slash_command_async(
    name: &str,
    arg: &str,
    cwd: &Path,
    allow_write: bool,
    desktop_client: Option<Arc<ManagedDesktopClient>>,
) -> crate::Result<String> {
    let name = match name {
        "/bots" | "/hidden-bots" => "/hidden-bot",
        other => other,
    };
    let (ws_id, state_path) = resolve_p5_workspace_state_dir(cwd)?;
    let trimmed = arg.trim();

    match name {
        "/meeting" => {
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let sub = parts.next().unwrap_or("").trim();
            let rest = parts.next().unwrap_or("").trim();

            if sub.is_empty() || sub == "status" {
                let mtg = meetings_map()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&ws_id)
                    .cloned();
                if let Some(mtg) = mtg {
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
                return Ok("当前工作区无进行中的 M6 实时会议会话（使用 `/meeting start [openai_realtime|gemini_live|qwen_omni]` 启动）。".into());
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
                    // Only replaces THIS workspace's slot; other workspaces are completely isolated!
                    let old = meetings_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(ws_id, Arc::clone(&mtg));
                    if let Some(prev) = old {
                        prev.stop();
                    }
                    Ok(format!(
                        "已启动 M6 实时会议模式：session={sid}, provider={}, fps_budget=2",
                        provider.as_str()
                    ))
                }
                "swap" => {
                    let provider = DuplexProvider::parse(rest)?;
                    let mtg = meetings_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&ws_id)
                        .cloned()
                        .ok_or("当前工作区无活动会议会话")?;
                    mtg.swap_provider(provider)?;
                    Ok(format!("已热切换 M6 双工模型适配器：{}", provider.as_str()))
                }
                "note" => {
                    if rest.is_empty() {
                        return Err("用法：/meeting note <内容>".into());
                    }
                    let mtg = meetings_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&ws_id)
                        .cloned()
                        .ok_or("当前工作区无活动会议会话")?;
                    let (action, frame, wire) = mtg.ingest_utterance("user", rest)?;
                    let wire_provider = wire
                        .get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");

                    // #9 + #10: Forward validated frame to live `lyon-desktopd` when connected!
                    let remote_status = if let Some(ref client) = desktop_client {
                        match &action {
                            ReflexAction::BargeIn { matched } => {
                                let (_bf, us, resp) =
                                    mtg.trigger_barge_in(matched, Some(client.as_ref())).await?;
                                format!("desktopd_barge_in=ok({us}µs, resp={})", resp.unwrap_or(Value::Null))
                            }
                            _ => {
                                let resp = mtg
                                    .forward_frame_to_desktopd(
                                        &frame,
                                        client.as_ref(),
                                        Duration::from_millis(u64::from(MAX_BARGE_IN_CANCEL_MS)),
                                    )
                                    .await?;
                                format!("desktopd_duplex=ok(decision={})", resp["decision"])
                            }
                        }
                    } else {
                        "desktopd=local_only".into()
                    };
                    if let Some(eng) = engines_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&ws_id)
                        .cloned()
                    {
                        let _ = eng.dispatch_desktop_event("meeting", rest);
                    }
                    Ok(format!(
                        "已记录会议片段 seq={} (provider={wire_provider}, reflex={action:?}, channel={:?}, {remote_status})",
                        frame.seq, frame.channel
                    ))
                }
                "barge-in" => {
                    let mtg = meetings_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&ws_id)
                        .cloned()
                        .ok_or("当前工作区无活动会议会话")?;
                    // #9 + #10: Invoke real `trigger_barge_in` with hard <200ms absolute deadline!
                    let (frame, elapsed_us, remote) = mtg
                        .trigger_barge_in("user_slash_barge_in", desktop_client.as_deref())
                        .await?;
                    let remote_note = match remote {
                        Some(r) => format!(", desktopd_cancel={}", r["cancel_active"]),
                        None => ", desktopd=local_only".into(),
                    };
                    Ok(format!(
                        "已触发 M6 语音 Barge-In 紧急制动 (seq={}, latency={elapsed_us}µs < 200ms{remote_note})",
                        frame.seq
                    ))
                }
                "export" => {
                    let rel = if rest.is_empty() {
                        "meeting-summary.md"
                    } else {
                        rest
                    };
                    let mtg = meetings_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&ws_id)
                        .cloned()
                        .ok_or("当前工作区无活动会议会话")?;
                    let bytes = mtg.export_markdown(cwd, rel)?;
                    Ok(format!("已安全导出会议纪要：{rel} ({bytes} bytes)"))
                }
                "stop" => {
                    // Only removes THIS workspace's meeting session!
                    let taken = meetings_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&ws_id);
                    if let Some(mtg) = taken {
                        let st = mtg.status();
                        mtg.stop();
                        return Ok(format!(
                            "已结束 M6 会议会话：{} ({} segments, {} action_items)",
                            st.session_id, st.segment_count, st.action_items_count
                        ));
                    }
                    Ok("当前工作区无活动会议会话。".into())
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
                let engine = engines_map()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&ws_id)
                    .cloned();
                let active_bg = match engine {
                    Some(eng) => eng.active_task_count().await,
                    None => 0,
                };
                if list.is_empty() {
                    return Ok(format!(
                        "当前工作区无本地 Routine（active_bg={active_bg}，零后台常驻开销；使用 `/routine add <rt_id> <interval_secs> <prompt>` 添加）。"
                    ));
                }
                let mut lines = vec![format!("本地 Routines ({}, active_bg={active_bg})：", list.len())];
                for r in list {
                    lines.push(format!(
                        "- {} ({}, enabled={}, runs={}, trigger={:?})",
                        r.id, r.name, r.enabled, r.run_count, r.trigger
                    ));
                }
                return Ok(lines.join("\n"));
            }

            if !allow_write {
                return Err(format!("当前权限或模式禁止修改或运行本地 Routine (`/routine {sub}`)").into());
            }

            let (_ws, state) = ensure_p5_workspace_state_dir(cwd)?;
            let store = LocalRoutineStore::open_for_workspace(state.join("routines"), cwd)?;
            match sub {
                "add" => {
                    // Supports ALL 3 personal trigger types:
                    //   /routine add <rt_id> <interval_secs> <prompt>
                    //   /routine add <rt_id> interval <secs> <prompt>
                    //   /routine add <rt_id> watch <rel_path[,rel_path2]> <prompt>
                    //   /routine add <rt_id> desktop <surface> <contains_text> <prompt>
                    let mut args = rest.splitn(3, char::is_whitespace);
                    let id = args
                        .next()
                        .filter(|s| !s.is_empty())
                        .ok_or("用法：/routine add <rt_id> <interval <secs>|watch <paths>|desktop <surface> <text>> <prompt>")?;
                    let kind_or_secs = args
                        .next()
                        .filter(|s| !s.is_empty())
                        .ok_or("缺少触发类型或间隔秒数")?;
                    let tail = args
                        .next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or("缺少触发参数或 prompt")?;

                    let (trigger, prompt) = match kind_or_secs {
                        "interval" => {
                            let mut p2 = tail.splitn(2, char::is_whitespace);
                            let secs: u64 = p2
                                .next()
                                .ok_or("缺少 interval secs")?
                                .parse()
                                .map_err(|_| "interval_secs 必须为正整数")?;
                            let pr = p2.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少 prompt")?;
                            (RoutineTrigger::Interval { interval_secs: secs }, pr.to_owned())
                        }
                        "watch" => {
                            let mut p2 = tail.splitn(2, char::is_whitespace);
                            let paths_raw = p2.next().filter(|s| !s.is_empty()).ok_or("缺少 watch 路径")?;
                            let pr = p2.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少 prompt")?;
                            let rel_paths: Vec<String> = paths_raw
                                .split(',')
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .collect();
                            (RoutineTrigger::FileWatch { rel_paths }, pr.to_owned())
                        }
                        "desktop" => {
                            let mut p3 = tail.splitn(3, char::is_whitespace);
                            let surface = p3.next().filter(|s| !s.is_empty()).ok_or("缺少 desktop surface")?;
                            let contains = p3.next().filter(|s| !s.is_empty()).ok_or("缺少 contains_text")?;
                            let pr = p3.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少 prompt")?;
                            (
                                RoutineTrigger::DesktopEvent {
                                    surface: surface.to_owned(),
                                    contains_text: contains.to_owned(),
                                },
                                pr.to_owned(),
                            )
                        }
                        "webhook" => {
                            let mut p2 = tail.splitn(2, char::is_whitespace);
                            let token = p2.next().filter(|s| !s.is_empty()).ok_or("缺少 webhook token")?;
                            let pr = p2.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少 prompt")?;
                            (RoutineTrigger::Webhook { token: token.to_owned() }, pr.to_owned())
                        }
                        secs_str => {
                            let secs: u64 = secs_str
                                .parse()
                                .map_err(|_| "触发器须为 interval|watch|desktop|webhook 或正整数秒数")?;
                            (RoutineTrigger::Interval { interval_secs: secs }, tail.to_owned())
                        }
                    };

                    let spec = RoutineSpec {
                        id: id.to_owned(),
                        name: id.to_owned(),
                        trigger: trigger.clone(),
                        prompt,
                        enabled: true,
                        requires_write: false,
                        timeout_ms: 30_000,
                        created_at_ms: lyon_memory::now_ms(),
                        last_run_ms: None,
                        run_count: 0,
                    };
                    let saved = store.upsert(spec)?;
                    let eng = get_or_init_routine_engine(cwd, allow_write)?;
                    let assets = LocalAssetStore::open_for_workspace(state.join("assets"), cwd)?;
                    let cb = make_dispatch_callback(
                        "routine",
                        store.clone(),
                        assets,
                        cwd.to_path_buf(),
                        allow_write,
                    );
                    eng.schedule_routine(saved.clone(), cb).await?;
                    let active = eng.active_task_count().await;
                    Ok(format!(
                        "已保存并启动本地 Routine：{} (trigger={trigger:?}, enabled={}, active_bg={active})",
                        saved.id, saved.enabled
                    ))
                }
                "event" => {
                    let mut p2 = rest.splitn(2, char::is_whitespace);
                    let surface = p2
                        .next()
                        .filter(|s| !s.is_empty())
                        .ok_or("用法：/routine event <surface> <observed_text>")?;
                    let text = p2
                        .next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or("缺少 observed_text")?;
                    let receivers = if let Some(eng) = engines_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&ws_id)
                        .cloned()
                    {
                        eng.dispatch_desktop_event(surface, text)
                    } else {
                        0
                    };
                    Ok(format!(
                        "已派发桌面事件 (surface={surface}, subscribers={receivers})"
                    ))
                }
                "enable" | "disable" => {
                    if rest.is_empty() {
                        return Err(format!("用法：/routine {sub} <rt_id>").into());
                    }
                    let enabled = sub == "enable";
                    let updated = store.set_enabled(rest, enabled)?;
                    let eng = get_or_init_routine_engine(cwd, allow_write)?;
                    if enabled {
                        let assets = LocalAssetStore::open_for_workspace(state.join("assets"), cwd)?;
                        let cb = make_dispatch_callback(
                            "routine",
                            store.clone(),
                            assets,
                            cwd.to_path_buf(),
                            allow_write,
                        );
                        eng.schedule_routine(updated.clone(), cb).await?;
                    } else {
                        let _ = eng.cancel_routine(&updated.id).await;
                    }
                    let active = eng.active_task_count().await;
                    Ok(format!(
                        "Routine {} 已设置为 enabled={} (active_bg={active})",
                        updated.id, updated.enabled
                    ))
                }
                "run" => {
                    if rest.is_empty() {
                        return Err("用法：/routine run <rt_id>".into());
                    }
                    let spec = store
                        .list()?
                        .into_iter()
                        .find(|r| r.id == rest)
                        .ok_or_else(|| format!("未找到 Routine：{rest}"))?;
                    let eng = get_or_init_routine_engine(cwd, allow_write)?;
                    let assets = LocalAssetStore::open_for_workspace(state.join("assets"), cwd)?;
                    let cb = make_dispatch_callback(
                        "routine",
                        store.clone(),
                        assets,
                        cwd.to_path_buf(),
                        allow_write,
                    );
                    let receipt = eng
                        .run_once(&spec, cwd, allow_write, move |s| cb(s))
                        .await?;
                    if !receipt.ok {
                        return Err(receipt.error.unwrap_or_else(|| "routine run failed".into()).into());
                    }
                    Ok(format!(
                        "已立即执行 Routine {} ({}ms): {}",
                        receipt.routine_id, receipt.elapsed_ms, receipt.output
                    ))
                }
                "remove" => {
                    if rest.is_empty() {
                        return Err("用法：/routine remove <rt_id>".into());
                    }
                    let removed = store.remove(rest)?;
                    let engine = engines_map()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&ws_id)
                        .cloned();
                    if let Some(eng) = engine {
                        let _ = eng.cancel_routine(rest).await;
                    }
                    Ok(if removed {
                        format!("已停止并删除 Routine：{rest}")
                    } else {
                        format!("未找到 Routine：{rest}")
                    })
                }
                "shutdown" => {
                    let stopped = shutdown_workspace_routine_engine_async(cwd).await?;
                    Ok(if stopped {
                        "当前工作区本地 Routine 引擎已优雅关闭 (active_bg=0)。".into()
                    } else {
                        "当前工作区无运行中的本地 Routine 引擎。".into()
                    })
                }
                other => Err(format!(
                    "未知 /routine 子命令 `{other}`（支持：list|add|enable|disable|run|remove|shutdown）"
                )
                .into()),
            }
        }
        "/hidden-bot" | "/activity" | "/library" => {
            personal::handle(name, trimmed, cwd, &state_path, allow_write).await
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
                    if p.extension().and_then(|e| e.to_str()) == Some("wasm")
                        && let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                            names.push(n.to_owned());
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
    fn p5_runtime_r2_workspace_isolation_real_scheduling_desktopd_barge_in_and_shutdown() {
        let base = std::env::temp_dir().join(format!("lyon_p5_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws_a = base.join("ws_a");
        let ws_b = base.join("ws_b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let (_, expected_state_a) = resolve_p5_workspace_state_dir(&ws_a).unwrap();

            // 1. Read-only queries create ZERO state dirs on disk!
            assert!(
                handle_slash_command_async("/meeting", "status", &ws_a, false, None)
                    .await
                    .unwrap()
                    .contains("无进行中")
            );
            assert!(
                handle_slash_command_async("/routine", "list", &ws_a, false, None)
                    .await
                    .unwrap()
                    .contains("active_bg=0")
            );
            assert!(
                !expected_state_a.exists(),
                "read-only P5 commands must NEVER create state dirs"
            );

            // 2. Read-only mode MUST refuse all mutating P5 commands!
            assert!(handle_slash_command_async("/meeting", "start qwen_omni", &ws_a, false, None).await.is_err());
            assert!(handle_slash_command_async("/routine", "add rt_daily 60 check git", &ws_a, false, None).await.is_err());
            assert!(handle_slash_command_async("/wasm-plugin", "run m l w t", &ws_a, false, None).await.is_err());

            // 3. #14: Workspace-isolated meeting sessions (ws_b start/stop NEVER touches ws_a!)
            assert!(
                handle_slash_command_async("/meeting", "start gemini_live", &ws_a, true, None)
                    .await
                    .unwrap()
                    .contains("gemini_live")
            );
            assert!(
                handle_slash_command_async("/meeting", "start qwen_omni", &ws_b, true, None)
                    .await
                    .unwrap()
                    .contains("qwen_omni")
            );
            assert!(
                handle_slash_command_async("/meeting", "stop", &ws_b, true, None)
                    .await
                    .unwrap()
                    .contains("已结束")
            );
            assert!(
                handle_slash_command_async("/meeting", "status", &ws_a, false, None)
                    .await
                    .unwrap()
                    .contains("gemini_live"),
                "stopping ws_b must NEVER stop ws_a's active meeting session"
            );

            // 4. #9 + #10: Live ManagedDesktopClient wired into `/meeting note` & `/meeting barge-in`!
            // Portable discovery: LYON_DESKTOPD_BIN, then sibling/PATH/well-known install paths.
            let live_client = if let Some(desktopd_bin) = lyon_desktop_client::discover_desktopd_binary() {
                let sock_dir = base.join("sock");
                std::fs::create_dir_all(&sock_dir).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
                }
                let cfg = lyon_desktop_client::DesktopClientConfig {
                    binary_path: Some(desktopd_bin),
                    socket_path: sock_dir.join("rt_m6.sock"),
                    simulated: true,
                    ..Default::default()
                };
                Some(Arc::new(ManagedDesktopClient::new(cfg)))
            } else {
                None
            };

            let note_out = handle_slash_command_async(
                "/meeting",
                "note TODO: verify desktopd forwarding",
                &ws_a,
                true,
                live_client.clone(),
            )
            .await
            .unwrap();
            assert!(note_out.contains("seq=1"));
            if live_client.is_some() {
                assert!(note_out.contains("desktopd_duplex=ok"));
            }

            let barge_out = handle_slash_command_async(
                "/meeting",
                "barge-in",
                &ws_a,
                true,
                live_client.clone(),
            )
            .await
            .unwrap();
            assert!(barge_out.contains("Barge-In"));
            if live_client.is_some() {
                assert!(barge_out.contains("desktopd_cancel=true"));
            }

            if let Some(c) = live_client {
                let _ = c.shutdown().await;
            }

            assert!(
                handle_slash_command_async("/meeting", "export docs/mtg.md", &ws_a, true, None)
                    .await
                    .unwrap()
                    .contains("docs/mtg.md")
            );
            assert!(ws_a.join("docs/mtg.md").exists());

            // 5. #11: Real on-demand trigger scheduling & cancellation releasing active_bg back to 0!
            let add_out = handle_slash_command_async(
                "/routine",
                "add rt_sched 60 git status",
                &ws_a,
                true,
                None,
            )
            .await
            .unwrap();
            assert!(add_out.contains("active_bg=1"));
            let run_out = handle_slash_command_async("/routine", "run rt_sched", &ws_a, true, None)
                .await
                .unwrap();
            assert!(run_out.contains("rt_sched"));
            let dis_out =
                handle_slash_command_async("/routine", "disable rt_sched", &ws_a, true, None)
                    .await
                    .unwrap();
            assert!(dis_out.contains("active_bg=0"));
            let en_out =
                handle_slash_command_async("/routine", "enable rt_sched", &ws_a, true, None)
                    .await
                    .unwrap();
            assert!(en_out.contains("active_bg=1"));
            assert!(
                handle_slash_command_async("/routine", "remove rt_sched", &ws_a, true, None)
                    .await
                    .unwrap()
                    .contains("已停止并删除")
            );
            assert!(
                handle_slash_command_async("/routine", "list", &ws_a, false, None)
                    .await
                    .unwrap()
                    .contains("active_bg=0")
            );

            // 5b. #11: Register FileWatch + DesktopEvent triggers via CLI and fire via `/routine event`!
            std::fs::write(ws_a.join("watch_me.txt"), "hello").unwrap();
            assert!(
                handle_slash_command_async(
                    "/routine",
                    "add rt_fw watch watch_me.txt check watch_me",
                    &ws_a,
                    true,
                    None,
                )
                .await
                .unwrap()
                .contains("FileWatch")
            );
            assert!(
                handle_slash_command_async(
                    "/routine",
                    "add rt_de desktop WeCom DEPLOY_DONE notify user",
                    &ws_a,
                    true,
                    None,
                )
                .await
                .unwrap()
                .contains("DesktopEvent")
            );
            assert!(
                handle_slash_command_async(
                    "/routine",
                    "event WeCom CI DEPLOY_DONE",
                    &ws_a,
                    true,
                    None,
                )
                .await
                .unwrap()
                .contains("subscribers=")
            );

            // 5c. #14: Workspace-scoped `shutdown_workspace_routine_engine_async(&ws_a)` shuts down ONLY ws_a's
            //     routine engine — leaving ws_a's active meeting session AND ws_b's routine engine untouched!
            assert!(
                handle_slash_command_async(
                    "/routine",
                    "add rt_ws_b 60 keep b alive",
                    &ws_b,
                    true,
                    None,
                )
                .await
                .unwrap()
                .contains("active_bg=1")
            );
            assert!(shutdown_workspace_routine_engine_async(&ws_a).await.unwrap());
            assert!(
                handle_slash_command_async("/meeting", "status", &ws_a, false, None)
                    .await
                    .unwrap()
                    .contains("gemini_live"),
                "workspace routine shutdown must NOT stop active meeting sessions"
            );
            assert!(
                handle_slash_command_async("/routine", "list", &ws_b, false, None)
                    .await
                    .unwrap()
                    .contains("active_bg=1"),
                "shutting down ws_a routine engine must NOT stop ws_b routine engine"
            );

            // 6. Async shutdown on current-thread runtime with LIVE scheduled routine (zero deadlock!)
            let _ = handle_slash_command_async(
                "/routine",
                "add rt_live_ct 60 noop",
                &ws_a,
                true,
                None,
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(2), shutdown_p5_runtime_async())
                .await
                .expect("shutdown_p5_runtime_async must not deadlock on current-thread runtime");
        });

        // 7. Sync `shutdown_p5_runtime()` from plain non-Tokio OS thread must NEVER panic!
        let _eng_sync = get_or_init_routine_engine(&ws_a, true).unwrap();
        std::thread::spawn(|| {
            shutdown_p5_runtime();
        })
        .join()
        .expect("shutdown_p5_runtime from plain non-Tokio OS thread must not panic");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Loopback OpenAI-compatible server: every `POST` is answered with one SSE chat
    /// completion carrying `reply`; each request head and body is reported to the caller.
    fn loopback_openai(
        requests: usize,
        reply: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<(String, String)>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                socket.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8];
                while !head.ends_with(b"\r\n\r\n") && socket.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                if socket.read_exact(&mut body).is_err() {
                    return;
                }
                let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}]});
                let usage = serde_json::json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}});
                let payload = format!("data: {delta}\r\n\r\ndata: {usage}\r\n\r\ndata: [DONE]\n\n");
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = tx.send((head, String::from_utf8(body).unwrap_or_default()));
            }
        });
        (base, rx)
    }

    /// Routine and Hidden-Bot dispatches run genuine `Engine::run_turn`s: the loopback
/// provider receives both prompts and the real assistant text comes back in the receipts.
    #[test]
    fn p5_runtime_routine_and_hidden_bot_dispatch_real_run_turn_hits_loopback_openai() {
        let base_dir = std::env::temp_dir().join(format!("lyon_p5_rt_loop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(base_dir.join("ws")).unwrap();
        let ws = std::fs::canonicalize(base_dir.join("ws")).unwrap();
        let (base, requests) = loopback_openai(8, "loopback-ok");
        set_turn_model(
            &ws,
            Some(crate::model::Model::without_proxy(&base, None, "loopback-model").unwrap()),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (routine, bot) = rt.block_on(async {
            handle_slash_command_async("/routine", "add rt_loop 60 ROUTINE_PROMPT_MARKER", &ws, true, None)
                .await
                .unwrap();
            let routine = handle_slash_command_async("/routine", "run rt_loop", &ws, true, None).await;
            handle_slash_command_async(
                "/hidden-bot",
                "add hb_loop schedule 60 BOT_PROMPT_MARKER",
                &ws,
                true,
                None,
            )
            .await
            .unwrap();
            let bot = handle_slash_command_async("/hidden-bot", "run hb_loop", &ws, true, None).await;
            (routine, bot)
        });
        let _ = rt.block_on(shutdown_workspace_routine_engine_async(&ws));
        set_turn_model(&ws, None);
        let routine = routine.unwrap();
        let bot = bot.unwrap();
        assert!(routine.contains("loopback-ok"), "{routine}");
        assert!(routine.contains("requests=1"), "{routine}");
        assert!(bot.contains("loopback-ok"), "{bot}");
        assert!(bot.contains("requests=1"), "{bot}");
        let mut seen = Vec::new();
        while let Ok(request) = requests.recv_timeout(Duration::from_millis(200)) {
            seen.push(request);
        }
        assert!(seen.len() >= 2, "loopback saw {} requests", seen.len());
        assert!(
            seen.iter().all(|(head, _)| head.starts_with("POST /v1/chat/completions")),
            "{seen:?}"
        );
        assert!(seen.iter().any(|(_, body)| body.contains("ROUTINE_PROMPT_MARKER")), "{seen:?}");
        assert!(seen.iter().any(|(_, body)| body.contains("BOT_PROMPT_MARKER")), "{seen:?}");
        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
