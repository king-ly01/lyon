// Part execute of `commands.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

fn execute_inner(chat: &mut Chat, name: &str, arg: &str, busy: bool) -> Result<String> {
    let name = match name {
        "/variants" => "/effort",
        "/mcp" => "/mcps",
        "/bots" | "/hidden-bots" => "/hidden-bot",
        other => other,
    };
    // `/effort` and `/thinking` only shape the next turn, so they stay open while a
    // queue runs; the rest switches the session itself and waits for it to drain. `/fork`
    // is not among them: the terminal forks the committed snapshot and parks the turn.
    if busy
        && ((name == "/trust" && !matches!(arg, "" | "status"))
            || matches!(name, "/undo" | "/redo" | "/branch" | "/merge-branch" | "/rewind")
            || (!arg.is_empty() && matches!(name, "/cd" | "/open" | "/project" | "/projects" | "/mode" | "/agents")))
    {
        return Err(crate::t!("请等待队列完成后再切换").into());
    }
    let rt = &chat.runtime;
    let store = &chat.store;
    let id = || chat.id.as_deref().ok_or_else(|| crate::t!("尚无当前会话"));
    let settings = &chat.settings;
    match name {
        "/rename" => {
            if arg.is_empty() { return Err(crate::t!("用法：/rename 标题").into()); }
            rt.block_on(store.rename(id()?, arg))?;
            Ok(crate::t!("已重命名：{arg}", arg = arg))
        }
        "/fork" => {
            let new = rt.block_on(store.fork(id()?, if arg.is_empty() { crate::t!("会话分支") } else { arg }))?;
            chat.switch_session(Some(new.clone()));
            Ok(crate::t!("已分叉：{new}", new = new))
        }
        "/tree" | "/branch" | "/merge-branch" | "/rewind" | "/compile-skill" | "/actors"
        | "/run-skill" => {
            let allow_write = crate::execution_policy(settings.permissions, settings.execution).write
                != crate::permissions::Level::Deny;
            let is_mutating = matches!(
                name,
                "/rewind" | "/branch" | "/merge-branch" | "/actors" | "/run-skill"
            ) || (name == "/compile-skill"
                && !matches!(arg.trim(), "" | "list"));
            if is_mutating && !allow_write {
                return Err(format!("当前权限或模式禁止执行写操作命令 {name}").into());
            }
            if name == "/actors" && arg.trim() == "shutdown" {
                rt.block_on(crate::p4_runtime::shutdown_p4_runtime_async());
                return Ok("本地 Actor 池已优雅关闭。".into());
            }
            crate::p4_runtime::handle_slash_command_with_store(
                name,
                arg,
                &settings.root,
                chat.id.as_deref(),
                allow_write,
                Some(store),
            )
        }
        "/meeting" | "/routine" | "/wasm-plugin" | "/hidden-bot" | "/activity" | "/library" => {
            let allow_write = crate::execution_policy(settings.permissions, settings.execution).write
                != crate::permissions::Level::Deny;
            if name == "/routine" && arg.trim() == "shutdown" {
                if !allow_write {
                    return Err("当前权限或模式禁止关闭本地 Routine 引擎".into());
                }
                let stopped = rt.block_on(
                    crate::p5_runtime::shutdown_workspace_routine_engine_async(&settings.root),
                )?;
                return Ok(if stopped {
                    "当前工作区本地 Routine 引擎已优雅关闭。".into()
                } else {
                    "当前工作区无运行中的本地 Routine 引擎。".into()
                });
            }
            rt.block_on(crate::p5_runtime::handle_slash_command_async(
                name,
                arg,
                &settings.root,
                allow_write,
                crate::desktop::shared_desktopd_client(),
            ))
        }
        "/undo" | "/redo" => {
            if crate::execution_policy(settings.permissions, settings.execution).write == crate::permissions::Level::Deny {
                return Err("当前权限或模式禁止撤销或重做".into());
            }
            let redo = name == "/redo";
            let files = rt.block_on(chat.engine.move_turn(id()?, redo))?;
            let message = if redo { crate::t!("已重做一轮对话") } else { crate::t!("已撤销最后一轮对话") };
            if files > 0 {
                Ok(format!("{message} ({files} files)"))
            } else { Ok(message.into()) }
        }
        "/memory" => {
            // `status|query|add|promote` are owned by the real L0-L3 personal memory store;
            // bare `/memory <q>` keeps recalling session messages.
            let sub = arg.split_whitespace().next().unwrap_or("");
            if matches!(sub, "status" | "query" | "add" | "promote") {
                let allow_write = crate::execution_policy(settings.permissions, settings.execution)
                    .write != crate::permissions::Level::Deny;
                return crate::p4_runtime::handle_slash_command_with_store(
                    "/memory",
                    arg,
                    &settings.root,
                    chat.id.as_deref(),
                    allow_write,
                    Some(store),
                );
            }
            rt.block_on(store.recall(arg))
        }
        "/remember" | "/forget" if settings.execution == Execution::Plan => {
            Err(crate::t!("plan 模式禁止修改记忆").into())
        }
        "/remember" => rt.block_on(store.remember(arg)),
        "/forget" => rt.block_on(store.forget(arg)),
        "/skills" => Ok(crate::context::skills(tools(chat)?)),
        "/mcps" => mcps(chat, &crate::mcp::path()?, arg),
        "/plugin" | "/plugins" => native_plugins(chat, arg, busy),
        "/workflow" => workflow_command(chat, arg),
        "/doctor" if arg == "turn" || arg == "turn --json" => doctor_turn(chat, arg.ends_with("--json"), busy),
        "/doctor" if !arg.is_empty() => Err("用法：/doctor [turn [--json]]".into()),
        "/doctor" => doctor(chat),
        "/live" => crate::live_host::run(arg).map_err(Into::into),
        "/debug" if !arg.is_empty() => Err(crate::t!("用法：/debug").into()),
        "/debug" => Ok(crate::t!(
            "Lyon {} · {} {}\n进程 PID {}\n工作目录：{}\n会话：{}\n模式：{}\n不显示凭据、环境变量或原始配置。",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::process::id(),
            crate::platform::display_path(&settings.root),
            chat.id.as_deref().unwrap_or(crate::t!("未创建")),
            format!("{} · {}", label(settings.execution), settings.sandbox_status()),
        )),
        "/update" if arg == "check" => match rt.block_on(crate::update::check()) {
            Ok(crate::update::Status::Latest) => Ok(crate::t!("当前已是最新版本 Lyon {}", env!("CARGO_PKG_VERSION"))),
            Ok(crate::update::Status::Available(tag)) => Ok(crate::i18n::render(
                "发现新版本 Lyon {tag}（当前 {}），使用 /update 更新",
                &[&env!("CARGO_PKG_VERSION")],
                &[("tag", &tag)],
            )),
            Err(error) => Err(crate::t!("更新失败：{error}", error = error).into()),
        },
        "/update" if arg.is_empty() => rt
            .block_on(crate::update::install_latest())
            .map_err(|error| crate::t!("更新失败：{error}", error = error).into()),
        "/update" => Err(crate::t!("用法：/update 或 /update check").into()),
        "/project" | "/projects" if arg.is_empty() => {
            let projects = rt.block_on(store.projects())?;
            let rows = if projects.is_empty() { crate::t!("尚无记录").to_owned() } else { projects.join("\n") };
            Ok(crate::t!("近期项目：\n{rows}\n用法：{name} 目录", rows = rows, name = name))
        }
        "/trust" => {
            let mut warning = None;
            let trusted = match arg {
                "" | "status" => crate::permissions::trusted(&settings.root)?,
                "allow" | "on" | "revoke" | "off" => {
                    let allow = matches!(arg, "allow" | "on");
                    let policy = crate::permissions::set_trust(&settings.root, allow, &settings.permission_cli);
                    use crate::permissions::{Level::Deny, Mode, Permissions};
                    let mut levels = match policy {
                        Ok(levels) => levels,
                        Err(error) if allow => return Err(error),
                        Err(_) => Permissions {
                            autosafe: false,
                            mode: Mode::Plan,
                            sandbox: crate::sandbox::SandboxPolicy::ReadOnly,
                            read: Deny,
                            write: Deny,
                            shell: Deny,
                            web: Deny,
                            mcp: Deny,
                        },
                    };
                    if settings.session_policy { levels.restrict(settings.permissions); }
                    if settings.execution == Execution::Plan { levels.mode = Mode::Plan; }
                    chat.settings.set_permissions(levels);
                    if let Err(error) = refresh_active_agent(chat) {
                        warning = Some(error.to_string());
                    }
                    policy?;
                    allow
                }
                _ => return Err(crate::t!("用法：/trust [status|allow|on|revoke|off]").into()),
            };
            let root = crate::platform::display_path(&chat.settings.root);
            let mut message = if trusted {
                crate::t!("已信任工作区：{}", root)
            } else {
                crate::t!("未信任工作区：{}（项目权限只能收紧）", root)
            };
            if let Some(warning) = warning {
                message.push('\n');
                message.push_str(&warning);
            }
            Ok(message)
        }
        "/pwd" | "/cd" if arg.is_empty() => Ok(crate::platform::display_path(&settings.root)),
        "/cd" | "/open" | "/project" | "/projects" if !arg.is_empty() => {
            let path = match arg.strip_prefix("~/").or_else(|| (arg == "~").then_some("")) {
                Some(subpath) => crate::platform::home()
                    .ok_or_else(|| crate::t!("未设置 HOME"))?
                    .join(subpath),
                None => settings.root.join(arg),
            };
            let root = path.canonicalize()?;
            if !root.is_dir() { return Err(crate::t!("不是目录").into()); }
            let mut next = settings.clone();
            next.session_policy = false;
            next.set_permissions(crate::permissions::load(&root, &settings.permission_cli)?);
            let store = store.in_directory(&root)?;
            // The directories added with --add-dir or /add-dir follow the switch; the one
            // that becomes the main directory is not added a second time.
            next.tools = settings.tools.as_ref().map(|t| moved_tools(t, &root)).transpose()?;
            next.hooks = next.hooks.in_workspace(&root);
            if next.root != root && next.agent.as_ref().is_some_and(|a| a.origin == crate::agents::Origin::Project) {
                next.agent = None;
            }
            next.root = root;
            // `-f` paths were given against the previous directory; they are dropped with a
            // notice rather than resolved against the new one.
            let dropped = next.files.len();
            next.files.clear();
            let engine = next.engine(&store)?;
            rt.block_on(engine.inherit_usage(&chat.engine));
            let id = if name == "/cd" { None } else { Some(rt.block_on(store.create(crate::t!("项目会话")))?) };
            chat.switch_session(id);
            chat.engine = engine;
            chat.store = store;
            chat.settings = next;
            chat.settings.apply_child_env();
            let root = crate::platform::display_path(&chat.settings.root);
            Ok(match dropped {
                0 => crate::t!("工作目录：{root}", root = root),
                n => crate::t!("工作目录：{root}（已丢弃 {n} 个未发送的 -f 附件）", root = root, n = n),
            })
        }
        "/add-dir" if arg.is_empty() => {
            let Some(tools) = &settings.tools else {
                return Ok(crate::t!("工作区 1 个目录\n{}（主目录）", crate::platform::display_path(&settings.root)));
            };
            let extra = tools.extra_dirs();
            let mut out = crate::t!(
                "工作区 {} 个目录\n{}（主目录）",
                1 + extra.len(),
                crate::platform::display_path(tools.root_path())
            );
            for (alias, path) in extra {
                out.push_str(&format!("\n{} → @{alias}", crate::platform::display_path(&path)));
            }
            Ok(out)
        }
        "/add-dir" if arg == "clear" || arg.starts_with("remove @") => {
            if busy { return Err("请等待当前任务结束后再移除目录".into()); }
            let tools = tools(chat)?.clone().without_extra(arg.strip_prefix("remove @"))?;
            chat.engine = chat.engine.with_workspace(tools.clone());
            chat.settings.tools = Some(tools);
            Ok("已更新附加目录，仅影响后续调用；已启动的进程仍保留原权限".into())
        }
        "/add-dir" => {
            // Changes no file, so it is allowed while busy and in plan mode; the engine keeps
            // its grants, usage, hooks and agent.
            let tools = tools(chat)?.clone().with_dir(&settings.root.join(arg))?;
            let (alias, path) = tools.extra_dirs().pop().unwrap_or_default();
            chat.engine = chat.engine.with_workspace(tools.clone());
            chat.settings.tools = Some(tools);
            let path = crate::platform::display_path(&path);
            Ok(crate::i18n::render("已加入工作区：{}（@{alias}）", &[&path], &[("alias", &alias)]))
        }
        "/hooks" => match crate::hooks::path() {
            Ok(path) => hooks(chat, &path),
            // Without HOME or XDG_CONFIG_HOME there is nowhere to configure hooks; `run`
            // starts without them, so the listing says the same.
            Err(_) => Ok(crate::t!("未配置钩子").into()),
        },
        "/open" => {
            let Some(id) = chat.id.as_deref() else {
                return Ok(crate::t!("尚无当前会话").into());
            };
            let touched = rt.block_on(chat.engine.touched(id));
            if touched.is_empty() { return Ok(crate::t!("本会话尚未通过工具读写文件").into()); }
            let mut out = crate::t!("本会话工具读写过 {} 个文件", touched.len());
            for path in touched { out.push_str(&format!("\n{path}")); }
            Ok(out)
        }
        "/diff" => {
            tools(chat)?;
            let status = git(&settings.root, &["status", "-sb"])?;
            let stat = git(&settings.root, &["diff", "--stat", "--no-ext-diff", "--no-textconv"])?;
            let patch = git(&settings.root, &["diff", "--no-ext-diff", "--no-textconv"])?;
            let mut out = format!("{status}{stat}");
            if !patch.trim().is_empty() {
                const MAX_DIFF_LINES: usize = 160;
                let lines: Vec<&str> = patch.lines().collect();
                out.push('\n');
                if lines.len() > MAX_DIFF_LINES {
                    out.push_str(&lines[..MAX_DIFF_LINES].join("\n"));
                    out.push_str(&format!("\n… ({} more diff lines omitted)\n", lines.len() - MAX_DIFF_LINES));
                } else { out.push_str(&patch); }
            }
            Ok(out)
        }
        "/pin" | "/unpin" => pin(chat, name == "/pin", arg),
        "/worktrees" => worktrees(&settings.root, Some(store.directory()), arg),
        "/read" => {
            use crate::permissions::{Level, rules};
            let tools = tools(chat)?;
            let base = crate::execution_policy(settings.permissions, settings.execution).read;
            if base == Level::Deny { return Err("文件读取被拒绝".into()); }
            let args = json!({"path": arg}).to_string();
            let call = rules::Call::for_tools("read_file", &args, rules::target("read_file", &args), Some(tools));
            // This local preview has no approval channel. Never treat a typed
            // path as confirmation, or block the UI waiting for itself.
            match call.resolve(Some(&settings.root))?.unwrap_or(base) {
                Level::Deny => Err("文件读取被拒绝".into()),
                Level::Ask => Err("读取文件需要批准；/read 不会自动批准。".into()),
                Level::Allow => rt.block_on(tools.call("read_file", &args)),
            }
        }
        "/export" => {
            let messages = rt.block_on(store.load(id()?))?;
            let mut md = format!("# Lyon {}\n", id()?);
            for m in &messages {
                if matches!(m["role"].as_str(), Some("user" | "assistant"))
                    && let Some(text) = m["content"].as_str().filter(|s| !s.is_empty())
                {
                    md.push_str(&format!("\n## {}\n\n{text}\n", m["role"].as_str().unwrap()));
                }
            }
            if arg.is_empty() { return Ok(crate::t!("Markdown {} 字节，/export 路径 写入文件", md.len())); }
            use crate::permissions::{Level, rules};
            let policy = crate::displayed_policy(settings.permissions, settings.execution);
            if policy.write == Level::Deny { return Err("当前权限或模式禁止导出文件".into()); }
            let writer = Tools::new(&settings.root, true, false)?.with_sandbox(policy.effective_sandbox());
            let args = json!({"path":arg,"content":crate::store::redact_output(&md)}).to_string();
            let call = rules::Call::for_tools("write_file", &args, rules::target("write_file", &args), Some(&writer));
            match call.resolve(Some(&settings.root))?.unwrap_or(policy.write) {
                Level::Allow => rt.block_on(writer.call("write_file", &args))?,
                Level::Deny => return Err("导出路径被拒绝".into()),
                Level::Ask => return Err("导出文件需要写入批准；/export 不会自动批准".into()),
            };
            Ok(crate::t!("已导出：{arg}", arg = arg))
        }
        "/tasks" => checklist(&rt.block_on(store.load(id()?))?, busy),
        "/context" => {
            let (total, context) = rt.block_on(store.context(id()?))?;
            let size = serde_json::to_vec(&context)?.len();
            Ok(context_line(total, size, settings.compact_bytes))
        }
        "/stats" | "/usage" | "/cost" => {
            let messages = rt.block_on(store.load(id()?))?;
            let usage = rt.block_on(chat.engine.usage());
            let mut turns = 0;
            let mut chars = 0;
            let mut ms = 0u64;
            for m in &messages {
                turns += usize::from(m["role"] == "user");
                chars += m["content"].as_str().unwrap_or_default().chars().count();
                ms = ms.saturating_add(m["lyon_elapsed_ms"].as_u64().unwrap_or(0));
            }
            Ok(stats_line(turns, chars, &usage, ms))
        }
        "/effort" | "/mode" | "/thinking" | "/agents"
            if name != "/agents" || (!arg.is_empty() && arg.bytes().all(|b| b.is_ascii_digit())) =>
        {
            // A number keeps setting the subtask limit; every other `/agents` argument
            // selects or clears a custom agent below.
            let s = &mut chat.settings;
            let spec = crate::model::detect_effort_spec(
                s.model.effective_api(),
                &s.model.name,
                Some(&s.model.endpoint_scope()),
                &s.model.account_scope(),
            );
            if !arg.is_empty() {
                match name {
                    "/effort" => {
                        s.effort = spec.parse_input(arg)?;
                        s.model.explicit_off = s.effort == crate::Effort::None;
                    }
                    "/mode" => {
                        s.select_execution(Execution::from_str(arg, false).map_err(|_| "mode: auto|accept-edits|plan")?)
                    }
                    "/thinking" => {
                        s.thinking = match arg {
                            "on" => true,
                            "off" => false,
                            _ => return Err("thinking: on|off".into()),
                        }
                    }
                    _ => {
                        s.agents = arg
                            .parse::<usize>()
                            .ok()
                            .filter(|v| *v <= 2048)
                            .ok_or("agents: 0..2048")?
                    }
                }
                chat.engine = chat.engine.clone().options(s);
            } else if name == "/effort" && !spec.is_configurable() {
                return Ok(match spec.mode {
                    crate::model::EffortMode::FixedOn => {
                        crate::t!("{} 固定开启深度思考，不支持档位调节。", s.model.name)
                    }
                    _ => crate::t!("{} 不支持思考强度调节。", s.model.name),
                });
            }
            let shown_effort = if spec.is_configurable() {
                spec.display_label(s.effort).to_owned()
            } else {
                label(s.effort)
            };
            Ok(crate::t!(
                "mode {} · effort {} · thinking {} · 子任务上限 {} · 共享并发上限 {}",
                label(s.execution),
                shown_effort,
                if s.thinking { "on" } else { "off" },
                s.agents,
                s.jobs
            ))
        }
        "/agents" if arg == "schedule" || arg.starts_with("schedule ") => {
            let action = arg[8..].trim();
            if !matches!(action, "" | "status") {
                let mut policy = crate::scheduler::Policy::update(action)?;
                if action.starts_with("tasks ") { chat.settings.agents = policy.tasks; }
                if matches!(action.split_whitespace().next(), Some("tasks" | "tokens" | "requests")) {
                    policy.mode = chat.settings.schedule.mode;
                    policy.ceiling = chat.settings.schedule.ceiling;
                }
                chat.settings.schedule = policy;
                chat.settings.jobs = policy.start();
                chat.engine = chat.engine.clone().scheduled(policy).configured(chat.settings.compact_bytes, chat.settings.agents);
            }
            Ok(chat.engine.schedule_status())
        }
        "/agents" if arg == "model" || arg.starts_with("model ") => crate::agent_routing::command(arg[5..].trim()),
        "/agents" => agents(chat, arg, crate::agents::global_dir().ok().as_deref()),
        "/permissions" if !arg.is_empty() => {
            match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["check", tool @ ("shell" | "background_run"), _, ..] => {
                    use crate::permissions::{Level, rules};
                    let command = arg.trim_start().strip_prefix("check").and_then(|s| s.trim_start().strip_prefix(*tool))
                        .ok_or("Missing command")?.trim_start();
                    let args = json!({"command":command}).to_string();
                    let call = rules::Call::new(tool, &args, rules::target(tool, &args));
                    let policy = crate::execution_policy(settings.permissions, settings.execution);
                    let rule = call.resolve(Some(&settings.root))?;
                    let blocked = policy.shell == Level::Deny
                        || policy.mode == crate::permissions::Mode::Plan
                        || rule == Some(Level::Deny);
                    // Match authorize_call: AutoSafe and global auto refuse dangerous shell
                    // commands before any ask/allow decision, with the same reason.
                    let danger = (!blocked && (policy.autosafe || crate::permissions::global_auto()))
                        .then(|| crate::permissions::autosafe::evaluate_danger(command))
                        .flatten();
                    let decision = if blocked || danger.is_some() {
                        Level::Deny
                    } else if rule == Some(Level::Ask) {
                        Level::Ask
                    } else if policy.shell == Level::Allow || rule == Some(Level::Allow) || crate::permissions::global_auto()
                        || chat.id.as_deref().is_some_and(|id| chat.engine.shell_granted(id)) {
                        Level::Allow
                    } else { Level::Ask };
                    let sandbox = policy.effective_sandbox();
                    let preflight = sandbox.preflight().unwrap_or("no known backend blocker");
                    let reason = danger.map(|hit| format!(" · reason={hit}")).unwrap_or_default();
                    return Ok(format!("{tool}: decision={} mandatory={} sandbox={} {} (not executed) · backend={} · {preflight}{reason}", decision.label(),
                        decision == Level::Ask && rule == Some(Level::Ask), sandbox.label(), shell_network_status(), sandbox.backend()));
                }
                ["check", ..] => return Err("Usage: /permissions check shell|background_run <command>".into()),
                ["mode"] => return permission_mode(chat, None, busy, false),
                ["mode", preset] => return permission_mode(chat, Some(preset), busy, false),
                ["mode", ..] => return Err(crate::permissions::MODE_HINT.into()),
                ["once"] => {
                    let policy = crate::displayed_policy(settings.permissions, settings.execution);
                    if policy.shell == crate::permissions::Level::Deny
                        || policy.effective_sandbox() != crate::sandbox::SandboxPolicy::WorkspaceWrite
                    {
                        return Err("/permissions once 需要可执行 Shell 的 workspace-write 模式".into());
                    }
                    if let Some(reason) = crate::sandbox::SandboxPolicy::Off.preflight() {
                        return Err(reason.into());
                    }
                    chat.engine.prompt_next_shell(chat.id.as_deref().unwrap_or("local"), true);
                    return Ok("下一条 Shell、后台命令或其他非只读工具调用将单独询问。5 仅本次无沙箱运行，Esc 拒绝。".into());
                }
                ["once", "cancel"] => {
                    chat.engine.prompt_next_shell(chat.id.as_deref().unwrap_or("local"), false);
                    return Ok("已取消下一条命令的额外询问".into());
                }
                ["global", value @ ("on" | "off")] => {
                    crate::permissions::set_global_auto(*value == "on")?;
                }
                ["global"] | ["global", "status"] => (),
                _ => return Err(format!("/permissions once [cancel] · /permissions global on|off|status · {}", crate::permissions::MODE_HINT).into()),
            }
            Ok(crate::permissions::auto_label(crate::permissions::global_auto()).to_owned())
        }
        "/settings" | "/permissions" => {
            let levels = crate::displayed_policy(settings.permissions, settings.execution);
            let mut lines = vec![
                crate::t!(
                    "模型 {} · mode {} · effort {} · thinking {}",
                    chat.engine.model().name,
                    label(settings.execution),
                    label(settings.effort),
                    if settings.thinking { "on" } else { "off" }
                ),
                format!(
                    "read {} · write {} · shell {} · web {} · mcp {} · agents {} · jobs {} · compact {}",
                    crate::permissions::Level::label(levels.read),
                    crate::permissions::Level::label(levels.write),
                    crate::permissions::Level::label(levels.shell),
                    crate::permissions::Level::label(levels.web),
                    crate::permissions::Level::label(levels.mcp),
                    settings.agents,
                    settings.jobs,
                    settings.compact_bytes
                ),
                settings.sandbox_status(),
                shell_network_status(),
                crate::permissions::auto_label(crate::permissions::global_auto()).to_owned(),
            ];
            if settings.execution == Execution::Plan { lines.push(crate::t!("计划模式 · 只读").to_owned()); }
            lines.push(crate::platform::display_path(&settings.root));
            if name == "/permissions" {
                lines.push(crate::permissions::MODE_HINT.to_owned());
                let present = |path: &Path| {
                    crate::i18n::text(if path.exists() { "存在" } else { "不存在" })
                };
                let project = crate::permissions::project_path(&settings.root);
                lines.push(crate::t!("项目 {}（{}）", crate::platform::display_path(&project), present(&project)));
                lines.push(match crate::permissions::global_path() {
                    Ok(global) => crate::t!("全局 {}（{}）", crate::platform::display_path(&global), present(&global)),
                    Err(_) => crate::t!("全局 配置目录不可用").to_owned(),
                });
            }
            lines.push(crate::t!("使用 /permissions 打开权限配置编辑器").to_owned());
            Ok(lines.join("\n"))
        }
        _ => {
            // Unreachable through the terminal, whose resolver answers an unknown name
            // with the project's custom commands too; a stray name handed in here still
            // gets the soft reply rather than a failure.
            let names: Vec<String> = crate::terminal::COMMANDS.iter().map(|(_, name, _)| (*name).to_owned()).collect();
            Ok(crate::commands_catalog::unknown(name, &names))
        }
    }
}

/// One `/context` line: the message count, the serialized context, and the compaction
/// threshold with how much of it is used.
pub(crate) fn context_line(total: usize, size: usize, limit: usize) -> String {
    let ratio = if limit == 0 {
        crate::t!("自动压缩关闭").to_owned()
    } else {
        format!("{:.1}%", 100.0 * size as f64 / limit as f64)
    };
    crate::t!(
        "消息 {total} · 上下文 {size} 字节 · 阈值 {limit} · {ratio}",
        total = total,
        size = size,
        limit = limit,
        ratio = ratio
    )
}

/// `/reload`: rereads `hooks.json` and the agent files into the engine the way `with_hooks`
/// and `with_agent` do, keeping grants, usage and the active agent's name, and returns how
/// many agents the session can see now. `hooks_path` is `None` without a configuration
/// directory. A file only reachable through a linked directory disables the hooks the way
/// startup does; a broken file or link, or a directory the agents cannot be read from, is
/// reported with the previous hooks and agent in place: nothing is replaced before every
/// source was read.
pub(crate) fn reload(chat: &mut Chat, hooks_path: Option<&Path>, global: Option<&Path>) -> Result<usize> {
    let hooks = match hooks_path {
        Some(path) => match crate::hooks::Hooks::load_with_plugins(path) {
            Ok(hooks) => hooks,
            Err(_) if crate::hooks::through_linked_directory(path) => { crate::hooks::Hooks::default() }
            Err(error) => return Err(error),
        },
        None => crate::hooks::Hooks::default(),
    };
    let list = agent_list(chat, global)?;
    let hooks = hooks.in_workspace(&chat.settings.root);
    chat.settings.hooks = hooks.clone();
    chat.engine = chat.engine.clone().with_hooks(hooks);
    if let Some(active) = &chat.settings.agent
        && let Some(fresh) = list.iter().find(|agent| agent.name == active.name).cloned()
    {
        chat.settings.agent = Some(fresh.clone());
        chat.engine = chat.engine.clone().with_agent(Some(fresh));
    }
    Ok(list.len())
}

/// One `/stats` line: the provider's token counts when it reported any, an estimate otherwise.
/// Turns, characters and elapsed time belong to the session; the token counts are the
/// process-wide total (every session, compaction and subagent included), so they are labelled.
pub(crate) fn stats_line(turns: usize, chars: usize, usage: &crate::model::Usage, ms: u64) -> String {
    if usage.is_zero() {
        crate::i18n::render(
            "{turns} 轮 · {chars} 字符 · 未返回 usage，估算约 {} tokens · 已记录耗时 {ms} ms · 无计费单价",
            &[&chars.div_ceil(3)],
            &[("turns", &turns), ("chars", &chars), ("ms", &ms)],
        )
    } else {
        crate::i18n::render(
            "{turns} 轮 · {chars} 字符 · 输入 {} tokens · 输出 {} tokens · 合计 {} tokens（本次运行累计）· 已记录耗时 {ms} ms · 无计费单价",
            &[&usage.prompt, &usage.completion, &usage.total()],
            &[("turns", &turns), ("chars", &chars), ("ms", &ms)],
        )
    }
}

/// The file `/handoff` writes to when no path is given.
pub(crate) const HANDOFF_FILE: &str = "docs/handoff/HANDOFF.md";

/// What `/schedule` says for an argument that schedules, lists or cancels nothing.
const SCHEDULE_USAGE: &str = "用法：/schedule <秒数|Nm> <提示词> · list · cancel <编号>";

/// `/init`: the turn that analyses the repository and writes or updates `LYON.md`.
pub(crate) fn init_prompt() -> String {
    crate::t!(
        "请分析当前代码仓库并生成或更新根目录的 LYON.md：先阅读 README、构建与测试配置、目录结构和已有约定，再写清项目用途、常用命令、目录说明、代码风格与注意事项，供之后的会话作为系统指令使用；只写有依据的内容，无法确认的内容写「未确认」。保留文件里仍然正确的部分，最后汇报创建或更新了哪些章节。"
    )
    .to_owned()
}

/// `/handoff <path>`: the turn that appends a timestamped handoff record to `path`.
pub(crate) fn handoff_prompt(path: &str) -> String {
    crate::t!(
        "请把本次会话的交接记录写到 {path}：文件已存在就追加一条带时间戳的记录，不存在就创建（父目录不存在时先建好）。内容包括当前任务状态、关键决策及理由、改动的文件、未解决的问题和下一步，必要时参考 git status 和 git log；不要改写已有记录，不要把密钥、令牌、密码等凭据写进记录。最后汇报写入了哪些章节。",
        path = path
    )
}

/// `/boost <task>`: the task on its first line, then what makes the turn a verified
/// high-effort one, so the queue can headline it by the task alone.
pub(crate) fn boost_prompt(task: &str) -> String {
    crate::t!(
        "{task}\n请完成上述任务：先确认理解并列出计划，再逐步执行，严格验证每一步的结果，最后汇报完成情况与未完成项。",
        task = task
    )
}

/// `/swarm <task>`: the task on its first line, then what makes the turn a multi-agent
/// collaboration, so the queue can headline it by the task alone.
pub(crate) fn swarm_prompt(task: &str) -> String {
    crate::t!(
        "{task}\n请以多代理协作方式完成上述任务：先拆解出可独立并行的子任务，优先用 orchestrate 工具（mode: parallel，tasks 含 role 和 prompt）并行委派；需要在隔离工作树中写入时用 delegate 设置 writable: true；随后汇总各子任务结果并验证关键改动，最后汇报完成情况与剩余事项。",
        task = task
    )
}

/// The file `/handoff` writes to: the default, or `argument` as a path inside `root`,
/// given relative to it or absolute. A path that climbs out, leaves the directory or
/// names nothing is refused before anything is sent; `.` parts are dropped.
pub(crate) fn handoff_path(root: &Path, argument: &str) -> Result<String> {
    let argument = argument.trim();
    if argument.is_empty() { return Ok(HANDOFF_FILE.to_owned()); }
    let outside = || crate::t!("路径必须位于当前目录内").into();
    let given = Path::new(argument);
    let relative = given.strip_prefix(root).unwrap_or(given);
    let mut path = PathBuf::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) if !part.to_string_lossy().chars().any(char::is_control) => {
                path.push(part);
            }
            std::path::Component::CurDir => (),
            _ => return Err(outside()),
        }
    }
    if path.as_os_str().is_empty() { return Err(outside()); }
    Ok(path.to_string_lossy().into_owned())
}

/// The delay of `/schedule`: a whole number of seconds from 1 to 86400 with an optional
/// `s`, or `<n>m` for `n` whole minutes from 1 to 1440; the letter's case is free.
pub(crate) fn parse_delay(text: &str) -> Result<Duration> {
    let usage = || crate::i18n::text(SCHEDULE_USAGE).to_owned();
    let (digits, minutes) = match text.as_bytes().last() {
        Some(b'm' | b'M') => (&text[..text.len() - 1], true),
        Some(b's' | b'S') => (&text[..text.len() - 1], false),
        _ => (text, false),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) { return Err(usage().into()); }
    let n: u64 = digits.parse().map_err(|_| usage())?;
    let seconds =
        if minutes { n.checked_mul(60).filter(|_| (1..=1440).contains(&n)) } else { (1..=86400).contains(&n).then_some(n) };
    seconds.map(Duration::from_secs).ok_or_else(|| usage().into())
}

/// One `/schedule` argument: `<delay> <prompt>` schedules the prompt, `list` lists what
/// is pending and `cancel <编号>` takes one back. Whatever happened is a line to print.
/// What a `/schedule` command did, so callers never parse localized confirmation text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScheduleOutcome {
    Listed(String),
    Added { id: u64, text: String },
    Cancelled { id: u64, text: String },
    Missing { id: u64, text: String },
    Usage(String),
}

impl ScheduleOutcome {
    pub(crate) fn text(&self) -> &str {
        match self {
            Self::Listed(text) | Self::Added { text, .. } | Self::Cancelled { text, .. }
            | Self::Missing { text, .. } | Self::Usage(text) => text,
        }
    }
}

pub(crate) fn cancelled_text(id: u64) -> String {
    crate::t!("已取消 #{id}", id = id)
}

pub(crate) fn schedule(schedule: &mut Schedule, runtime: &tokio::runtime::Handle, argument: &str) -> ScheduleOutcome {
    let argument = argument.trim();
    if argument == "list" { return ScheduleOutcome::Listed(schedule.list(std::time::Instant::now())); }
    if let Some(id) = argument.strip_prefix("cancel ")
        && let Ok(id) = id.trim().parse::<u64>()
    {
        return match schedule.cancel(id) {
            Some(text) => ScheduleOutcome::Cancelled { id, text },
            None => ScheduleOutcome::Missing { id, text: crate::t!("没有定时任务 #{id}", id = id) },
        };
    }
    if let Some((delay, prompt)) = argument.split_once(char::is_whitespace)
        && let Ok(delay) = parse_delay(delay)
        && !prompt.trim().is_empty()
        && let Ok((id, text)) = schedule.add(runtime, delay, prompt.trim().to_owned())
    {
        return ScheduleOutcome::Added { id, text };
    }
    ScheduleOutcome::Usage(crate::i18n::text(SCHEDULE_USAGE).to_owned())
}

/// One prompt waiting for its deadline.
struct Scheduled {
    id: u64,
    prompt: String,
    deadline: std::time::Instant,
    timer: tokio::task::JoinHandle<()>,
}

/// The delayed prompts of `/schedule`: a timer per item on the session's runtime, and
/// `fired`, where a timer announces its item's id once. Ids count up from 1 and are never
/// reused; dropping the schedule aborts every timer.
pub(crate) struct Schedule {
    items: Vec<Scheduled>,
    next: u64,
    tx: tokio::sync::mpsc::UnboundedSender<u64>,
    pub(crate) fired: tokio::sync::mpsc::UnboundedReceiver<u64>,
}

impl Schedule {
    pub(crate) fn new() -> Self {
        let (tx, fired) = tokio::sync::mpsc::unbounded_channel();
        Self { items: Vec::new(), next: 1, tx, fired }
    }

    /// Schedules `prompt` `delay` from now; the text confirms when it goes out.
    pub(crate) fn add(
        &mut self,
        runtime: &tokio::runtime::Handle,
        delay: Duration,
        prompt: String,
    ) -> Result<(u64, String)> {
        if prompt.is_empty() { return Err(crate::i18n::text(SCHEDULE_USAGE).into()); }
        let id = self.next;
        self.next += 1;
        let deadline = std::time::Instant::now() + delay;
        let tx = self.tx.clone();
        let timer = runtime.spawn(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            let _ = tx.send(id);
        });
        let text = crate::i18n::render(
            "已安排 #{id}：{} {}",
            &[&until(delay), &crate::terminal::headline(&prompt)],
            &[("id", &id)],
        );
        self.items.push(Scheduled { id, prompt, deadline, timer });
        Ok((id, text))
    }

    /// The pending items in deadline order, `#编号 · 剩余 n 秒 · 标题` under a title.
    pub(crate) fn list(&self, now: std::time::Instant) -> String {
        if self.items.is_empty() { return crate::t!("暂无定时任务").to_owned(); }
        let mut order: Vec<&Scheduled> = self.items.iter().collect();
        order.sort_by_key(|item| item.deadline);
        let lines: Vec<String> = std::iter::once(crate::t!("定时任务：").to_owned())
            .chain(order.into_iter().map(|item| {
                let left = item.deadline.saturating_duration_since(now);
                let seconds = left.as_secs() + u64::from(left.subsec_nanos() != 0);
                crate::i18n::render(
                    "#{} · 剩余 {seconds} 秒 · {}",
                    &[&item.id, &crate::terminal::headline(&item.prompt)],
                    &[("seconds", &seconds)],
                )
            }))
            .collect();
        lines.join("\n")
    }

    /// Takes item `id` back before it fires; the text confirms, `None` when there is none.
    pub(crate) fn cancel(&mut self, id: u64) -> Option<String> {
        let index = self.items.iter().position(|item| item.id == id)?;
        self.items.remove(index).timer.abort();
        Some(crate::t!("已取消 #{id}", id = id))
    }

    /// Removes item `id` once its timer fired and hands back its prompt.
    pub(crate) fn take(&mut self, id: u64) -> Option<String> {
        let index = self.items.iter().position(|item| item.id == id)?;
        Some(self.items.remove(index).prompt)
    }

    /// The earliest deadline still pending.
    pub(crate) fn next_deadline(&self) -> Option<std::time::Instant> {
        self.items.iter().map(|item| item.deadline).min()
    }
}

impl Drop for Schedule {
    fn drop(&mut self) {
        for item in &self.items { item.timer.abort(); }
    }
}

/// When a scheduled prompt goes out: in minutes when the delay is whole minutes.
fn until(delay: Duration) -> String {
    match delay.as_secs() {
        0 => crate::t!("不到 1 秒后发送").to_owned(),
        seconds if seconds % 60 == 0 => { crate::t!("{} 分钟后发送", seconds / 60) }
        seconds => crate::t!("{seconds} 秒后发送", seconds = seconds),
    }
}

/// A chat for the tests here and in `terminal`: the store in `store`, the working
/// directory `root`, and a model at `url`.
#[cfg(test)]
pub(crate) fn fixture_chat(root: &Path, store: &Path, url: &str) -> Result<(tokio::runtime::Runtime, Chat)> {
    let rt = crate::runtime()?;
    let store = crate::store::Store::open(store)?;
    let settings = crate::Settings {
        overrides: crate::Overrides::default(),
        local: true,
        permissions: crate::permissions::Permissions::default(),
        session_policy: false,
        permission_cli: crate::permissions::Change::default(),
        root: root.to_path_buf(),
        tools: Some(Tools::new(root, false, false)?),
        jobs: 2,
        schedule: crate::scheduler::Policy::fixed(2),
        compact_bytes: 1024,
        agents: 0,
        files: Vec::new(),
        effort: Effort::None,
        execution: Execution::Auto,
        thinking: true,
        model: crate::model::Model::new(url, None, "fixture")?,
        agent: None,
        hooks: crate::hooks::Hooks::default(),
    };
    let engine = settings.engine(&store)?;
    let runtime = rt.handle().clone();
    Ok((rt, Chat { preset: None, engine, settings, store, id: None, runtime, envelope: Default::default() }))
}
