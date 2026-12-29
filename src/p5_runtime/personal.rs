//! Personal P5 command surface: `/hidden-bot`, `/activity`, `/library`.
//!
//! Every store lives in the per-workspace external P5 state dir
//! (`resolve_p5_workspace_state_dir`) and is boundary-validated before any write; read-only
//! subcommands (`list`, `runs`, `show`) create zero files or directories.

use std::path::Path;

use lyon_p5::{
    validate_activity_kind, validate_asset_kind, ActivityEvent, HiddenBotSpec, HiddenBotTrigger,
    LocalAssetStore, LocalHiddenBotStore, LocalRoutineStore, ASSET_KINDS,
};

use super::{
    get_or_init_bot_engine, get_or_init_routine_engine, make_dispatch_callback, shutdown_workspace_routine_engine_async,
};

const DEFAULT_LIMIT: usize = 20;

pub(super) async fn handle(
    name: &str,
    trimmed: &str,
    cwd: &Path,
    state_path: &Path,
    allow_write: bool,
) -> crate::Result<String> {
    match name {
        "/hidden-bot" => hidden_bot(trimmed, cwd, state_path, allow_write).await,
        "/activity" => activity(trimmed, cwd, state_path, allow_write),
        "/library" => library(trimmed, cwd, state_path, allow_write),
        other => Err(format!("未知个人命令 {other}").into()),
    }
}

fn split_sub(trimmed: &str) -> (&str, &str) {
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").trim();
    (sub, parts.next().unwrap_or("").trim())
}

fn fmt_ts(ms: u64) -> String {
    if ms == 0 {
        "never".into()
    } else {
        ms.to_string()
    }
}

async fn hidden_bot(
    trimmed: &str,
    cwd: &Path,
    state_path: &Path,
    allow_write: bool,
) -> crate::Result<String> {
    let (sub, rest) = split_sub(trimmed);
    let bots_root = state_path.join("hidden_bots");
    if sub.is_empty() || sub == "list" {
        let bots = LocalHiddenBotStore::list_read_only(&bots_root, cwd)?;
        if bots.is_empty() {
            return Ok(
                "尚无 Hidden Bot。用法：/hidden-bot add <hb_id> schedule <secs>|watch <paths>|webhook <token> <prompt>"
                    .into(),
            );
        }
        let mut out = format!("Hidden Bots（{}）：\n", bots.len());
        for b in &bots {
            out.push_str(&format!(
                "  {} [{}] enabled={} runs={} last={}\n    {}\n",
                b.id,
                b.trigger.kind(),
                b.enabled,
                b.run_count,
                fmt_ts(b.last_run_ms.unwrap_or(0)),
                b.prompt
            ));
        }
        return Ok(out.trim_end().to_owned());
    }
    if sub == "runs" || sub == "history" {
        let runs = LocalHiddenBotStore::list_runs_read_only(&bots_root, cwd)?;
        let filter = rest.split_whitespace().next().unwrap_or("");
        let shown: Vec<_> = runs
            .iter()
            .filter(|r| filter.is_empty() || r.bot_id == filter)
            .rev()
            .take(DEFAULT_LIMIT)
            .collect();
        if shown.is_empty() {
            return Ok("尚无 Hidden Bot 执行记录。".into());
        }
        let mut out = format!("Hidden Bot 执行记录（最近 {} 条）：\n", shown.len());
        for r in shown {
            out.push_str(&format!(
                "  {} ok={} elapsed_ms={} at={}\n    {}{}\n",
                r.bot_id,
                r.ok,
                r.elapsed_ms,
                r.at_ms,
                r.output,
                r.error.as_deref().map(|e| format!(" [error: {e}]")).unwrap_or_default()
            ));
        }
        return Ok(out.trim_end().to_owned());
    }
    if !allow_write {
        return Err(format!("当前权限或模式禁止执行写操作命令 /hidden-bot {sub}").into());
    }
    match sub {
        "add" => {
            let mut args = rest.splitn(3, char::is_whitespace);
            let id = args.next().filter(|s| !s.is_empty()).ok_or("缺少 hb_id（hb_ 前缀）")?;
            let kind = args.next().filter(|s| !s.is_empty()).ok_or("缺少触发器类型")?;
            let tail = args.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少触发器参数/prompt")?;
            let trigger = match kind {
                "schedule" | "interval" => {
                    let mut p = tail.splitn(2, char::is_whitespace);
                    let secs: u64 = p
                        .next()
                        .filter(|s| !s.is_empty())
                        .ok_or("缺少 interval_secs")?
                        .parse()
                        .map_err(|_| "interval_secs 须为正整数")?;
                    let prompt = p.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少 prompt")?;
                    (HiddenBotTrigger::Schedule { interval_secs: secs }, prompt.to_owned())
                }
                "watch" => {
                    let mut p = tail.splitn(2, char::is_whitespace);
                    let paths_raw = p.next().filter(|s| !s.is_empty()).ok_or("缺少 watch 文件名列表")?;
                    let rel_paths: Vec<String> = paths_raw
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    let prompt = p.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少 prompt")?;
                    (HiddenBotTrigger::FileWatch { rel_paths }, prompt.to_owned())
                }
                "webhook" => {
                    let mut p = tail.splitn(2, char::is_whitespace);
                    let token = p.next().filter(|s| !s.is_empty()).ok_or("缺少 webhook token")?;
                    let prompt = p.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少 prompt")?;
                    (HiddenBotTrigger::Webhook { token: token.to_owned() }, prompt.to_owned())
                }
                other => {
                    return Err(format!(
                        "未知触发器 `{other}`（支持：schedule <secs>|watch <paths>|webhook <token>）"
                    )
                    .into())
                }
            };
            let (trigger, prompt) = trigger;
            let spec = HiddenBotSpec {
                id: id.to_owned(),
                name: id.to_owned(),
                trigger,
                prompt,
                enabled: true,
                requires_write: false,
                timeout_ms: 30_000,
                created_at_ms: lyon_memory::now_ms(),
                last_run_ms: None,
                run_count: 0,
            };
            let store = LocalHiddenBotStore::open_for_workspace(&bots_root, cwd)?;
            let saved = store.upsert(spec)?;
            let eng = get_or_init_bot_engine(cwd, allow_write)?;
            let cb = bot_callback(cwd, state_path, allow_write)?;
            eng.schedule_bot(saved.clone(), cb).await?;
            let active = eng.active_bot_count().await;
            Ok(format!(
                "已保存并启动 Hidden Bot：{} (trigger={}, enabled={}, active_bg={active})",
                saved.id,
                saved.trigger.kind(),
                saved.enabled
            ))
        }
        "enable" | "disable" => {
            let id = rest.split_whitespace().next().ok_or("缺少 hb_id")?;
            let enable = sub == "enable";
            let store = LocalHiddenBotStore::open_for_workspace(&bots_root, cwd)?;
            let updated = store.set_enabled(id, enable)?;
            let eng = get_or_init_bot_engine(cwd, allow_write)?;
            if enable {
                let cb = bot_callback(cwd, state_path, allow_write)?;
                eng.schedule_bot(updated.clone(), cb).await?;
            } else {
                let _ = eng.cancel_bot(&updated.id).await;
            }
            Ok(format!("Hidden Bot {} 已{}", updated.id, if enable { "启用" } else { "停用" }))
        }
        "run" => {
            let id = rest.split_whitespace().next().ok_or("缺少 hb_id")?;
            let store = LocalHiddenBotStore::open_for_workspace(&bots_root, cwd)?;
            let spec = store
                .list()?
                .into_iter()
                .find(|b| b.id == id)
                .ok_or_else(|| format!("未找到 Hidden Bot：{id}"))?;
            let eng = get_or_init_bot_engine(cwd, allow_write)?;
            let cb = bot_callback(cwd, state_path, allow_write)?;
            let receipt = eng.run_now(&spec, cb).await?;
            if !receipt.ok {
                return Err(format!(
                    "Hidden Bot {} 运行失败：{}",
                    receipt.routine_id,
                    receipt.error.unwrap_or_else(|| "unknown".into())
                )
                .into());
            }
            Ok(format!(
                "Hidden Bot {} 已执行 (elapsed_ms={}): {}",
                receipt.routine_id, receipt.elapsed_ms, receipt.output
            ))
        }
        "webhook" => {
            let token = rest.split_whitespace().next().ok_or("缺少 webhook token")?;
            let eng = get_or_init_bot_engine(cwd, allow_write)?;
            let fired = eng.dispatch_webhook(token);
            Ok(format!("webhook token 已投递：fired_listeners={fired}"))
        }
        "remove" => {
            let id = rest.split_whitespace().next().ok_or("缺少 hb_id")?;
            let store = LocalHiddenBotStore::open_for_workspace(&bots_root, cwd)?;
            let removed = store.remove(id)?;
            if let Ok(eng) = get_or_init_bot_engine(cwd, allow_write) {
                let _ = eng.cancel_bot(id).await;
            }
            Ok(if removed {
                format!("已删除 Hidden Bot：{id}")
            } else {
                format!("未找到 Hidden Bot：{id}")
            })
        }
        "shutdown" => {
            let stopped = shutdown_workspace_routine_engine_async(cwd).await?;
            Ok(if stopped {
                "当前工作区 Hidden Bot / Routine 引擎已优雅关闭 (active_bg=0)。".into()
            } else {
                "当前工作区无运行中的 Hidden Bot 引擎。".into()
            })
        }
        other => Err(format!(
            "未知 /hidden-bot 子命令 `{other}`（支持：list|runs|add|enable|disable|run|webhook|remove|shutdown）"
        )
        .into()),
    }
}

fn bot_callback(
    cwd: &Path,
    state_path: &Path,
    allow_write: bool,
) -> crate::Result<lyon_p5::RoutineCallback> {
    let routines = LocalRoutineStore::open_for_workspace(state_path.join("routines"), cwd)?;
    let assets = LocalAssetStore::open_for_workspace(state_path.join("assets"), cwd)?;
    Ok(make_dispatch_callback("bot", routines, assets, cwd.to_path_buf(), allow_write))
}

fn activity(
    trimmed: &str,
    cwd: &Path,
    state_path: &Path,
    allow_write: bool,
) -> crate::Result<String> {
    let (sub, rest) = split_sub(trimmed);
    let assets_root = state_path.join("assets");
    if sub.is_empty() || sub == "list" {
        let limit = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(DEFAULT_LIMIT);
        let events = LocalAssetStore::list_activity_read_only(&assets_root, cwd, limit)?;
        if events.is_empty() {
            return Ok("尚无本地活动记录（/activity add note <内容> 可手动追加）。".into());
        }
        return Ok(fmt_activity(&events));
    }
    if sub != "add" {
        return Err(format!("未知 /activity 子命令 `{sub}`（支持：list|add）").into());
    }
    if !allow_write {
        return Err("当前权限或模式禁止执行写操作命令 /activity add".into());
    }
    let mut parts = rest.splitn(2, char::is_whitespace);
    let kind = parts.next().filter(|s| !s.is_empty()).ok_or("缺少 activity kind")?;
    let detail = parts.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少活动描述")?;
    validate_activity_kind(kind)?;
    let store = LocalAssetStore::open_for_workspace(&assets_root, cwd)?;
    let ev = store.record_activity(kind, detail)?;
    Ok(format!("已记录本地活动：{} {} @{}", ev.kind, ev.detail, ev.at_ms))
}

fn fmt_activity(events: &[ActivityEvent]) -> String {
    let mut out = format!("本地活动时间线（{}）：\n", events.len());
    for ev in events {
        out.push_str(&format!("  [{}] {} {}\n", ev.at_ms, ev.kind, ev.detail));
    }
    out.trim_end().to_owned()
}

fn library(
    trimmed: &str,
    cwd: &Path,
    state_path: &Path,
    allow_write: bool,
) -> crate::Result<String> {
    let (sub, rest) = split_sub(trimmed);
    let assets_root = state_path.join("assets");
    if sub.is_empty() || sub == "list" {
        let entries = LocalAssetStore::list_assets_read_only(&assets_root, cwd)?;
        if entries.is_empty() {
            return Ok(format!(
                "本地素材库为空。用法：/library put <{}> <name> <内容>",
                ASSET_KINDS.join("|")
            ));
        }
        let mut out = format!("本地素材库（{}）：\n", entries.len());
        for e in &entries {
            out.push_str(&format!(
                "  {} [{}] {} bytes sha256={}…\n",
                e.name,
                e.kind,
                e.bytes,
                &e.sha256[..e.sha256.len().min(12)]
            ));
        }
        return Ok(out.trim_end().to_owned());
    }
    if sub == "show" {
        let name = rest.split_whitespace().next().ok_or("缺少素材名")?;
        let Some((entry, body)) = LocalAssetStore::read_asset_read_only(&assets_root, cwd, name)?
        else {
            return Ok(format!("未找到素材：{name}"));
        };
        return Ok(format!(
            "{} [{}] {} bytes\n{}",
            entry.name, entry.kind, entry.bytes, body
        ));
    }
    if sub != "put" && sub != "remove" {
        return Err(format!("未知 /library 子命令 `{sub}`（支持：list|show|put|remove）").into());
    }
    if !allow_write {
        return Err(format!("当前权限或模式禁止执行写操作命令 /library {sub}").into());
    }
    if sub == "remove" {
        let name = rest.split_whitespace().next().ok_or("缺少素材名")?;
        let store = LocalAssetStore::open_for_workspace(&assets_root, cwd)?;
        let removed = store.remove_asset(name)?;
        return Ok(if removed {
            format!("已删除素材：{name}")
        } else {
            format!("未找到素材：{name}")
        });
    }
    let mut parts = rest.splitn(3, char::is_whitespace);
    let kind = parts.next().filter(|s| !s.is_empty()).ok_or("缺少素材类型")?;
    let name = parts.next().filter(|s| !s.is_empty()).ok_or("缺少素材名")?;
    let body = parts.next().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少素材内容")?;
    validate_asset_kind(kind)?;
    let store = LocalAssetStore::open_for_workspace(&assets_root, cwd)?;
    let entry = store.put_asset(kind, name, body)?;
    Ok(format!(
        "已保存素材 {} [{}] {} bytes sha256={}",
        entry.name, entry.kind, entry.bytes, entry.sha256
    ))
}

/// Keeps `get_or_init_routine_engine` reachable for `/routine` style webhook wiring.
#[allow(dead_code)]
fn _routine_engine_ref() -> fn(&Path, bool) -> std::io::Result<std::sync::Arc<lyon_p5::LocalRoutineEngine>>
{
    get_or_init_routine_engine
}
