// Part result of `live.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

(|| {
            match action {
                Action::InstallUpdate => {
                    line(&mut out, crate::t!("正在下载并校验更新…"))?;
                    state.update = StartupUpdate::Installing(chat.runtime.spawn(crate::update::install_latest()));
                    return Ok(());
                }
                Action::IgnoreUpdate(version) => {
                    return crate::update::save_skipped_version(&version);
                }
                Action::Approve(decision) => {
                    if let SessionPeer::Attached { client, pending_approval_id, .. } = &mut peer {
                        if let Some(id) = pending_approval_id.take() {
                            state.clear_approval();
                            client.approve(id, decision);
                        }
                        return Ok(());
                    }
                    let Some(crate::engine::Approval { name, summary: _, rule: _, sandbox_choice: _, once_only: _, reply }) =
                        state.clear_approval()
                    else {
                        return Ok(());
                    };
                    let note = decision_note(&name, &decision);
                    let _ = reply.send(decision);
                    if let SessionPeer::Host { broker, pending_approval_id, .. } = &mut peer
                        && let Some(id) = pending_approval_id.take()
                    {
                        broker.publish(crate::broker::WireEvent::ApprovalResolved { id, decision: note.clone() });
                    }
                    line(&mut out, &note)?;
                    return Ok(());
                }
                Action::Answer(answer) => {
                    if let SessionPeer::Attached { client, pending_question_id, .. } = &mut peer {
                        if let Some(id) = pending_question_id.take() {
                            state.clear_question();
                            client.answer_question(id, answer);
                        }
                        return Ok(());
                    }
                    let Some(crate::engine::Question { reply, .. }) = state.clear_question() else {
                        return Ok(());
                    };
                    let note = answer_note(&answer);
                    let _ = reply.send(answer);
                    if let SessionPeer::Host { broker, pending_question_id, .. } = &mut peer
                        && let Some(id) = pending_question_id.take()
                    {
                        broker.publish(crate::broker::WireEvent::QuestionResolved { id });
                    }
                    line(&mut out, &note)?;
                    return Ok(());
                }
                Action::CycleMode => {
                    if busy || peer.remote_busy() { return Ok(()); }
                    cycle_mode(&mut out, chat, &mut state)?;
                    return Ok(());
                }
                Action::Permissions(permissions, notice, session) => {
                    if peer.remote_busy() {
                        return Err(crate::t!("请等待队列完成后再切换").into());
                    }
                    apply_permissions_action(&mut out, chat, &mut state, permissions, &notice, session)?;
                    return Ok(());
                }
                Action::CheatSheet => {
                    for text in cheat_sheet() { line(&mut out, &text)?; }
                    return Ok(());
                }
                Action::QueueFollowUp(text) => {
                    return enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, text);
                }
                Action::Scroll(_) => return Ok(()),
                Action::None => return Ok(()),
                _ => (),
            }
            if let Action::Connect = action {
                let model = finish_connect(&mut state)?;
                connect_and_remember(&mut out, chat, model, running.is_some())?;
                if color {
                    open_effort_picker(&mut state, chat);
                }
                return Ok(());
            }
            let (command, argument) = match action {
                Action::Run(command) => (Some(command), String::new()),
                Action::Preview(text) if text.starts_with('/') => {
                    // A skill or command installed while the session runs answers without
                    // `/reload`: a name nothing knows rereads the catalog once, here on submission.
                    state.reread_if_unknown(&text, &chat.settings.root, chat.settings.tools.as_ref());
                    match state.resolve(&text) {
                    Resolved::Builtin(command, argument) => (Some(command), argument.to_owned()),
                    Resolved::Custom(custom, argument) => {
                        // `/name args` sends the expanded body at once; `/name` only fills
                        // the draft, for the arguments to be typed and the prompt edited.
                        let prompt = custom.prompt(argument);
                        if argument.is_empty() {
                            state.fill_draft(prompt);
                        } else { enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, prompt)?; }
                        return Ok(());
                    }
                    Resolved::Skill(skill, argument) => {
                        // `/name` typed in full only prepares the line for the task, as
                        // `/skills` fills it; the line that kept its space — from Tab, from
                        // `/skills`, or from that preparation once Enter comes again — runs
                        // the skill on the workspace as it stands.
                        if argument.is_empty() && text.trim_end() == text {
                            let (name, _) = split(&text);
                            state.fill_draft(format!("{name} "));
                        } else {
                            let body = expand_skill_turn(chat, skill, argument);
                            enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, body)?;
                        }
                        return Ok(());
                    }
                    Resolved::Unknown(name) => {
                        let text = state.unknown(name);
                        line(&mut out, &text)?;
                        return Ok(());
                    }
                    }
                },
                Action::Preview(text) if !text.trim().is_empty() => {
                    if running.is_some() || peer.remote_busy() {
                        match submit_steer(
                            &mut out,
                            &mut state,
                            running.as_ref(),
                            &mut peer,
                            text.clone(),
                            crate::engine::SteeringSource::Terminal,
                            true,
                        )? {
                            SteerOutcome::Accepted => {
                                if let Some(active) = &running {
                                    state.status = active.status_label(queue.len());
                                }
                                return Ok(());
                            }
                            SteerOutcome::Failed => return Ok(()),
                            SteerOutcome::Closed => {}
                        }
                    }
                    return enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, text);
                }
                _ => return Ok(()),
            };
            let command = command.unwrap();
            // Reject before dispatch (including settings audit and session parking).
            let query = command == Command::Local("/agents")
                && matches!(argument.as_str(), "schedule" | "schedule status" | "model" | "model status");
            let busy = command_busy(command, busy, peer.remote_busy()) && !query;
            if peer.remote_busy() && match command {
                Command::New | Command::Resume | Command::Continue => true,
                Command::Worktrees => !matches!(argument.as_str(), "" | "list"),
                Command::Local("/mcps" | "/mcp" | "/fork" | "/remember" | "/forget" | "/export"
                    | "/workflow" | "/update" | "/plugins" | "/plugin") => true,
                Command::Local("/mode" | "/trust") => !matches!(argument.as_str(), "" | "status"),
                Command::Local("/permissions") => !matches!(argument.split_whitespace().collect::<Vec<_>>().as_slice(),
                    [] | ["check", ..] | ["mode"] | ["global"] | ["global", "status"]),
                Command::Local("/add-dir" | "/rename") => !argument.is_empty(),
                _ => false,
            } {
                return Err(crate::t!("请等待队列完成后再切换").into());
            }
            if matches!(command, Command::Status | Command::Local("/tasks")) {
                let mut text = format!("{} · 后台会话 {}", chat.settings.sandbox_status(), background_runs.len());
                if !background_runs.is_empty() {
                    for (id, title) in chat.runtime.block_on(chat.store.list())? {
                        if let Some(bg) = background_runs.get(&id) {
                            let status = match &bg.running {
                                Some(active) => format!("{}s", active.started.elapsed().as_secs()),
                                None => format!("排队 {}", bg.queue.len()),
                            };
                            text.push_str(&format!("\n/resume {} · {} · {}", safe(&id), status, safe(&session_title(&title))));
                        }
                    }
                }
                if command == Command::Local("/tasks") && color && !background_runs.is_empty() {
                    if chat.id.is_some() {
                        text.push('\n');
                        text.push_str(&crate::commands::execute(chat, "/tasks", "", busy)?);
                    }
                    open_picker(&mut state, Picker::view("Tasks", text));
                    return Ok(());
                }
                line(&mut out, &text)?;
            }
            if chat.id.is_none()
                && let Some(text) = empty_session(command, chat.settings.compact_bytes)
            {
                line(&mut out, &text)?;
                return Ok(());
            }
            match command {
                Command::Exit => exiting = true,
                Command::Status => {
                    let session = chat
                        .id
                        .as_deref()
                        .map(safe)
                        .unwrap_or_else(|| crate::t!("未创建").into());
                    let state_text = if running.is_some() || peer.remote_busy() {
                        crate::t!("运行中")
                    } else {
                        crate::t!("空闲")
                    };
                    line(
                        &mut out,
                        &crate::t!("会话：{} · {} · 排队 {}", session, state_text, queue.len()),
                    )?;
                    let caps = chat.engine.model().capabilities();
                    let flag = |ok| if ok { "✓" } else { "−" };
                    line(&mut out, &format!("{} {} · {} {} · {} {} · {} {} · {} {} · Responses {}",
                        crate::t!("上下文窗口"), caps.context_window, crate::t!("视觉"), flag(caps.supports_vision),
                        crate::t!("并行工具"), flag(caps.supports_parallel_tools), crate::t!("推理"), flag(caps.supports_reasoning),
                        crate::t!("提示缓存"), flag(caps.supports_prompt_cache), flag(caps.prefer_responses)))?;
                    if let Some(gauge) = crate::ctx_gauge(
                        chat.engine.context_tokens(), caps.context_window,
                    ) { line(&mut out, &gauge)?; }
                    extra(&mut out, chat, "/settings", "", busy)?;
                }
                Command::Local("/update") => start_update(&mut out, &mut state, &argument, &chat.runtime)?,
                Command::Local("/language") => {
                    language_command(&mut out, &mut state, &argument, color)?;
                    state.idle = crate::idle_label(Some(chat));
                }
                Command::Local("/mcps" | "/mcp") if argument.is_empty() && color => {
                    let path = crate::mcp::path()?;
                    state.mcp =
                        Some(McpPanel::open(chat.runtime.clone(), path, chat.settings.execution == crate::Execution::Plan));
                    state.selected = 0;
                }
                Command::Local("/mcps" | "/mcp")
                    if matches!(argument.as_str(), "" | "doctor") && chat.settings.execution != crate::Execution::Plan =>
                {
                    let path = crate::mcp::path()?;
                    if let Some(task) = discovery.replace(chat.runtime.spawn(crate::commands::mcp_summary(path))) {
                        task.abort();
                    }
                    line(&mut out, crate::t!("正在发现 MCP 工具…"))?;
                }
                Command::Local("/mcp") => extra(&mut out, chat, "/mcps", &argument, busy)?,
                Command::Local("/permissions") if argument.is_empty() && color && !peer.remote_busy() => {
                    state.permissions = Some(PermissionPanel::open(chat));
                    state.selected = 0;
                }
                #[cfg(windows)]
                Command::Local("/permissions") if argument.starts_with("trial ") || argument.starts_with("export ") || argument.starts_with("apply ") => {
                    use crate::sandbox::trial::Mode;
                    let (mode, command) = if let Some(rest) = argument.strip_prefix("export ") {
                        let (name, cmd) = rest.trim().split_once(' ').unwrap_or(("", ""));
                        (Mode::Export(name), cmd.trim())
                    } else if let Some(cmd) = argument.strip_prefix("apply ") {
                        (Mode::Apply, cmd.trim())
                    } else { (Mode::Trial, argument[6..].trim()) };
                    let result = if busy || peer.is_attached() {
                        Err("Requires an idle local terminal".into())
                    } else {
                        crate::sandbox::trial::run(chat, command, mode, |prompt| PermissionPanel::confirm_local(&mut out, prompt))
                    };
                    line(&mut out, &result.unwrap_or_else(|e| format!("AppContainer: {e}")))?;
                }
                Command::Local("/permissions") if argument.split_whitespace().eq(["mode", "full-access"]) => {
                    let confirmed = !busy && !peer.is_attached() && PermissionPanel::confirm_full_access(&mut out)?;
                    let text = crate::commands::permission_mode(chat, Some("full-access"), busy, confirmed)?;
                    line(&mut out, &text)?;
                }
                Command::Local("/effort" | "/variants") if color && argument.is_empty() => {
                    if !open_effort_picker(&mut state, chat) {
                        extra(&mut out, chat, "/effort", "", busy)?;
                    }
                }
                Command::Local("/thinking") if color && argument.is_empty() => {
                    let next = if chat.settings.thinking { "off" } else { "on" };
                    extra(&mut out, chat, "/thinking", next, busy)?;
                    out.expanded=chat.settings.thinking;
                }
                Command::Local("/agents")
                    if color
                        && argument.is_empty()
                        && (state.board.open || !state.board.rows.is_empty() || busy) =>
                {
                    state.board.open = !state.board.open;
                }
                Command::Local("/agents") if color && argument.is_empty() => {
                    let agents = crate::commands::agent_list(chat, crate::agents::global_dir().ok().as_deref())?;
                    let current = chat.settings.agent.as_ref().map_or("off", |agent| agent.name.as_str());
                    let mut picker = Picker::setting("/agents", crate::t!("选择 Agent"), &["off"], current);
                    picker.items[0].label = "default".into();
                    picker.items.push(Choice { label: "Schedule".into(), key: "schedule".into(), note: chat.engine.schedule_status(), ..Default::default() });
                    picker.items.push(Choice { label: "Models".into(), key: "model".into(), note: crate::agent_routing::summary().unwrap_or_else(|_| "Invalid agent-routing.json".into()), ..Default::default() });
                    for (mode, limit) in [("auto", "4→16"), ("eco", "2"), ("balanced", "4"), ("performance", "8"), ("turbo", "16")] {
                        picker.items.push(Choice { label: format!("Schedule · {mode}"), key: format!("schedule {mode}"), note: limit.into(), ..Default::default() });
                    }
                    picker.items.extend(agents.into_iter().map(|agent| Choice {
                        note: if agent.name == current { crate::t!("当前").to_owned() } else { agent.description },
                        label: agent.name.clone(),
                        key: agent.name,
                        ..Default::default()
                    }));
                    open_picker(&mut state, picker);
                }
                Command::Local("/project" | "/projects") if color && argument.is_empty() => {
                    let mut picker = Picker::setting("/project", crate::t!("近期项目"), &[], "");
                    picker.items = chat
                        .runtime
                        .block_on(chat.store.projects())?
                        .into_iter()
                        .filter(|path| {
                            std::path::Path::new(path).is_dir() && path.trim() == path && !path.chars().any(char::is_control)
                        })
                        .map(|path| Choice {
                            note: if std::path::Path::new(&path) == chat.settings.root {
                                crate::t!("当前").to_owned()
                            } else {
                                String::new()
                            },
                            label: path.clone(),
                            key: path,
                            ..Default::default()
                        })
                        .collect();
                    if picker.items.is_empty() {
                        line(&mut out, crate::t!("尚无可打开的近期项目。用法：/project 目录"))?;
                    } else { open_picker(&mut state, picker); }
                }
                Command::Local(name @ ("/hooks" | "/context" | "/diff" | "/tasks" | "/debug"))
                    if color && argument.is_empty() =>
                {
                    let title = match name {
                        "/hooks" => "Hooks",
                        "/context" => crate::t!("上下文"),
                        "/diff" => crate::t!("工作区变更"),
                        "/debug" => crate::t!("本地诊断"),
                        _ => "Tasks",
                    };
                    let text = crate::commands::execute(chat, name, &argument, busy)?;
                    open_picker(&mut state, Picker::view(title, text));
                }
                Command::Local("/voice") => {
                    let model = chat.engine.model();
                    handle_voice_local(
                        &mut out,
                        &mut state,
                        &chat.settings.root,
                        &chat.runtime,
                        Some(model),
                        &mut voice_rec,
                        &mut voice_stt,
                        &mut voice_live,
                        &mut voice_tick,
                        &mut voice_install,
                        running.is_some(),
                        &argument,
                        color,
                    )?;
                }
                Command::Local("/desktop") => {
                    handle_desktop_local(&mut out, &argument)?;
                }
                Command::Local("/plugins" | "/plugin") if argument.trim().is_empty() && color => {
                    open_plugins_hub(&mut state, &chat.settings.root, chat.settings.tools.as_ref());
                }
                Command::Local("/skills") => {
                    handle_skills_local(
                        &mut out,
                        &mut state,
                        &chat.settings.root,
                        chat.settings.tools.as_ref(),
                        argument,
                        color,
                    )?;
                }
                Command::Local("/reload") => match reload(chat, &mut state.catalog) {
                    Ok(text) => line(&mut out, &text)?,
                    Err(error) => failure(&mut out, &error.to_string())?,
                },
                Command::Worktrees => extra(&mut out, chat, "/worktrees", &argument, busy)?,
                Command::Editor | Command::Terminal => {
                    child(&guard, &mut out, &mut state, &chat.settings.root, command)?
                }
                // A level, typed or picked, also becomes what the profile (or the preference
                // without one) starts with next time; it applies to the next turn, so it
                // is allowed while a queue runs. A failed save keeps the change for the
                // session.
                Command::Local(name @ ("/effort" | "/variants")) if !argument.is_empty() => {
                    extra(&mut out, chat, name, &argument, busy)?;
                    peer.set_effort(chat.settings.effort);
                    if let Err(error) = crate::profiles::set_model_effort(
                        chat.settings.model.profile.as_deref(),
                        Some(chat.settings.model.name.as_str()),
                        chat.settings.effort,
                    ) {
                        failure(&mut out, &error.to_string())?;
                    }
                }
                Command::Local("/fork") => {
                    fork_session(
                        &mut out,
                        chat,
                        &argument,
                        &mut running,
                        &mut queue,
                        &mut background_runs,
                        &mut reply,
                        &mut state,
                        &mut peer,
                    )?;
                }
                cmd @ (Command::Local("/verbose" | "/density") | Command::Themes) =>
                    display_command(&mut out, &mut state, Some(&*chat), cmd, &argument)?,
                Command::Local("/trust") => {
                    handle_trust_command(&mut out, chat, &mut state, &argument, busy)?;
                }
                Command::Local(name @ ("/cd" | "/open" | "/project" | "/projects")) if !argument.trim().is_empty() => {
                    workspace_command(&mut out, &mut state, chat, name, &argument, busy, &background_runs)?;
                    reset_workspace = true;
                }
                Command::Local(name) => {
                    extra(&mut out, chat, name, &argument, busy)?;
                    if name == "/thinking" { out.expanded = chat.settings.thinking; }
                }
                Command::Timeline => {
                    let id = chat.id.as_deref().ok_or_else(|| crate::t!("尚无当前会话"))?;
                    show_messages(&mut out, &chat.runtime.block_on(chat.store.load(id))?)?;
                }
                Command::Models if argument.is_empty() => {
                    let active = chat.engine.model();
                    open_profile_picker(&mut out, &mut state, active.profile.as_deref(), Some(active.name.as_str()))?;
                    if model_refresh.is_none() && crate::profiles::cache_needs_refresh() {
                        model_refresh = Some((chat.runtime.spawn(crate::profiles::refresh_cached_models()), false));
                    }
                }
                Command::Models if argument == "refresh" => {
                    if model_refresh.is_none() {
                        model_refresh = Some((chat.runtime.spawn(crate::profiles::refresh_cached_models()), true));
                    }
                    line(&mut out, "正在刷新供应商模型列表…")?;
                }
                Command::Connect if argument.is_empty() => {
                    state.connect = Some(Connect::start(chat.runtime.clone()));
                }
                Command::Connect | Command::Models => {
                    let pick_effort = std::mem::take(&mut state.pick_effort_after_model);
                    if let Some(model) = profile_argument(&mut out, &argument, chat.engine.model().profile.as_deref())? {
                        connect_and_remember(&mut out, chat, model, running.is_some())?;
                        if pick_effort && color {
                            open_effort_picker(&mut state, chat);
                        }
                    }
                }
                Command::Help if color && argument.is_empty() => { open_help(&mut state, Some(chat)); }
                Command::Help => {
                    for text in help_lines(&state, &argument) { line(&mut out, &text)?; }
                }
                Command::Clear => clear_view(&mut out, &mut state, Some(chat))?,
                Command::List => {
                    let pinned = chat.store.pinned()?;
                    let sessions = chat.runtime.block_on(chat.store.list())?;
                    if sessions.is_empty() {
                        line(&mut out, crate::t!("当前目录没有会话。"))?;
                    } else {
                        for (id, title) in sessions {
                            let pin = if pinned.contains(&id) { PIN } else { "" };
                            line(&mut out, &format!("{pin}{} · {}", safe(&id), safe(&title)))?;
                        }
                    }
                }
                Command::New => {
                    new_session(
                        &mut out,
                        chat,
                        &argument,
                        &mut running,
                        &mut queue,
                        &mut background_runs,
                        &mut reply,
                        &mut state,
                        &mut peer,
                    )?;
                }
                Command::Resume if argument.is_empty() => {
                    let sessions = chat.runtime.block_on(chat.store.list_with_counts())?;
                    if sessions.is_empty() { return Err(crate::t!("没有可恢复的会话").into()); }
                    let pinned = chat.store.pinned()?;
                    let mut running_ids: std::collections::HashSet<String> = background_runs.iter()
                        .filter(|(_, bg)| bg.running.is_some()).map(|(id, _)| id.clone()).collect();
                    if running.is_some()
                        && let Some(cur) = chat.id.as_ref()
                    {
                        running_ids.insert(cur.clone());
                    }
                    state.picker = Some(Picker::sessions_with_counts(sessions, chat.id.as_deref(), &pinned, &running_ids));
                }
                Command::Resume | Command::Continue => {
                    resume_session(
                        &mut out,
                        chat,
                        argument,
                        &mut running,
                        &mut queue,
                        &mut background_runs,
                        &mut reply,
                        &mut state,
                        &mut peer,
                    )?;
                }
                Command::History => {
                    let id = chat.id.as_deref().ok_or_else(|| crate::t!("尚无当前会话"))?;
                    let messages = chat.runtime.block_on(chat.store.load(id))?;
                    let prompts = messages
                        .iter()
                        .filter(|m| m["role"] == "user")
                        .filter_map(|m| m["content"].as_str())
                        .filter(|s| s.len() <= 65536)
                        .map(safe)
                        .collect();
                    state.search = Some(Search { query: argument, prompts, index: 0 });
                }
                Command::CopyMode => {
                    let status = copy_mode(&argument);
                    line(&mut out, status)?;
                }
                Command::Copy => {
                    let (mode, rest) = split(&argument);
                    let file = mode == "file";

                    let id = chat.id.as_deref().ok_or_else(|| crate::t!("尚无当前会话"))?;
                    let messages = chat.runtime.block_on(chat.store.load(id))?;
                    if file {
                        let index = copy_index(rest)?;
                        let raw = nth_reply(&messages, index).ok_or_else(|| crate::t!("没有可复制的回复"))?;
                        let text = sanitize_paste(raw, true);
                        if text.trim().is_empty() { return Err(crate::t!("没有可复制的回复").into()); }
                        let root = chat.store.directory();
                        let dir = crate::platform::Dir::open_absolute(root)?;
                        let name = format!("reply-{}-{}.md", std::process::id(), crate::log::now_ms());
                        let mut output = dir.create_exclusive(&name)?;
                        if let Err(error) = output.write_all(text.as_bytes()).and_then(|_| output.flush()) {
                            drop(output);
                            let _ = dir.remove(&name);
                            return Err(error.into());
                        }
                        line(&mut out, &format!("已保存回复原文：{}", crate::platform::display_path(&root.join(name))))?;
                    } else {
                        let text = copy_payload(&messages, &argument, out.expanded && out.density == Density::Rich)?;
                        let status = clipboard(&mut out, &text)?;
                        line(&mut out, status)?;
                    }
                }
                Command::Compact | Command::Plan | Command::Goal | Command::Swarm | Command::Review
                | Command::Btw | Command::Init | Command::Handoff | Command::Boost
                    if peer.is_attached() =>
                {
                    return Err(crate::t!("当前为附着终端，请在宿主终端执行该命令或退出附着后重试。").into());
                }
                Command::Compact => {
                    let id = chat.id.clone().ok_or_else(|| crate::t!("尚无当前会话"))?;
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    queue.push_back(Job::Compact { id });
                    line(&mut out, crate::t!("压缩已排队。"))?;
                }
                Command::Plan => {
                    let task = argument.trim();
                    if task.is_empty() { return Err(crate::t!("用法：/plan 任务").into()); }
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    let id = get_or_create_session(chat, &mut schedule, task)?;
                    user_line(&mut out, &crate::t!("计划：{task}", task = task))?;
                    chat.settings.files.clear();
                    queue.push_back(Job::Plan { id, prompt: task.to_owned() });
                }
                Command::Goal => goal(&mut out, chat, &mut schedule, &mut queue, &argument)?,
                Command::Swarm => swarm(&mut out, chat, &mut schedule, &mut queue, &argument)?,
                Command::Review => {
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    if chat.settings.tools.is_none() {
                        return Err(crate::t!("请先启用 --allow-read").into());
                    }
                    let id = get_or_create_session(chat, &mut schedule, crate::t!("代码审查"))?;
                    user_line(&mut out, crate::t!("审查当前改动"))?;
                    queue.push_back(Job::Review { id, root: chat.settings.root.clone() });
                }
                Command::Btw => {
                    let prompt = argument.trim();
                    if prompt.is_empty() { return Err(crate::t!("用法：/btw 问题").into()); }
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    let prompt = safe(prompt);
                    line(&mut out, &crate::t!("旁问（独立回答，不写入会话）：{}", prompt))?;
                    queue.push_back(Job::SideQuestion { prompt: prompt.to_owned() });
                }
                Command::Init => {
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    queue_job(
                        &mut out,
                        chat,
                        &mut schedule,
                        &mut queue,
                        crate::t!("初始化：分析仓库并生成或更新 LYON.md").to_owned(),
                        |id, _| Job::Turn { id, prompt: crate::commands::init_prompt() },
                    )?;
                }
                Command::Handoff => {
                    // The path is checked before anything is sent.
                    let path = match crate::commands::handoff_path(&chat.settings.root, &argument) {
                        Ok(path) => path,
                        Err(error) => {
                            line(&mut out, &error.to_string())?;
                            return Ok(());
                        }
                    };
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    let prompt = crate::commands::handoff_prompt(&path);
                    queue_job(
                        &mut out,
                        chat,
                        &mut schedule,
                        &mut queue,
                        crate::t!("交接记录：{path}", path = path),
                        move |id, _| Job::Turn { id, prompt },
                    )?;
                }
                Command::Boost => boost(&mut out, chat, &mut schedule, &mut queue, &argument)?,
                Command::Schedule => {
                    let scope = ScheduleScope::of(chat);
                    let text = schedule.run(&chat.runtime, &argument, scope);
                    for text in text.split('\n') { line(&mut out, text)?; }
                }
                Command::Queue if argument.eq_ignore_ascii_case("clear") => {
                    let count = queue.len();
                    queue.clear();
                    let steered_cleared = running
                        .as_ref()
                        .map(|active| active.job.steering().clear_steer())
                        .unwrap_or(0);
                    if steered_cleared > 0 {
                        line(
                            &mut out,
                            &format!("已清空转向（{steered_cleared} 项）与排队（{count} 项）。"),
                        )?;
                    } else {
                        line(&mut out, &crate::t!("已清空排队（{count} 项）。", count = count))?;
                    }
                }
                Command::Queue
                    if argument.eq_ignore_ascii_case("steer")
                        || argument
                            .split_whitespace()
                            .next()
                            .is_some_and(|w| w.eq_ignore_ascii_case("steer")) =>
                {
                    if running.is_none() && !peer.remote_busy() {
                        return Err("当前没有运行中的任务，无法将排队项提升为转向。".into());
                    }
                    let idx = match argument.split_whitespace().nth(1) {
                        None => 1usize,
                        Some(raw) => raw
                            .parse::<usize>()
                            .map_err(|_| "用法：/queue steer [编号（默认 1）]")?,
                    };
                    let (promoted_idx, prompt) = promote_queued_to_steer(&mut queue, idx, |prompt| {
                        if let Some(active) = &running {
                            active
                                .job
                                .steer(prompt, crate::engine::SteeringSource::Terminal)
                                .map(|_| ())
                                .map_err(|e| e.to_owned())
                        } else if let SessionPeer::Attached { client, .. } = &mut peer {
                            match client.steer(prompt) {
                                crate::broker::SteerPostResult::Accepted => Ok(()),
                                crate::broker::SteerPostResult::Closed => {
                                    Err("当前宿主回合已收尾，无法提升为转向。".to_owned())
                                }
                                crate::broker::SteerPostResult::Unsupported => {
                                    Err("宿主版本较旧，不支持运行中转向（HTTP 404）。".to_owned())
                                }
                                crate::broker::SteerPostResult::Rejected
                                | crate::broker::SteerPostResult::Disconnected => {
                                    Err("宿主拒绝转向请求或连接已断开。".to_owned())
                                }
                            }
                        } else {
                            Err("当前没有运行中的任务。".to_owned())
                        }
                    })?;
                    if let Some(active) = &running {
                        state.status = active.status_label(queue.len());
                    }
                    line(
                        &mut out,
                        &format!("↪ 已将排队 #{promoted_idx} 提升为运行中转向：{}", headline(&prompt)),
                    )?;
                }
                Command::Queue => {
                    let steer_items = running
                        .as_ref()
                        .map(|active| active.job.steering().snapshot())
                        .unwrap_or_default();
                    let steer_only: Vec<_> = steer_items
                        .into_iter()
                        .filter(|item| item.priority > crate::engine::SteeringPriority::FollowUp)
                        .collect();
                    if !steer_only.is_empty() {
                        let mode = running
                            .as_ref()
                            .map(|a| a.job.steering().mode().as_str())
                            .unwrap_or("one");
                        line(&mut out, &format!("待生效转向 {} 项（模式 {mode}）：", steer_only.len()))?;
                        for (index, item) in steer_only.iter().enumerate() {
                            line(
                                &mut out,
                                &format!("  S{}. [{}] {}", index + 1, item.source.as_str(), headline(&item.text)),
                            )?;
                        }
                    }
                    if queue.is_empty() {
                        if steer_only.is_empty() {
                            line(&mut out, crate::t!("队列为空。"))?;
                        }
                    } else {
                        line(&mut out, &crate::t!("排队 {} 项：", queue.len()))?;
                        for (index, job) in queue.iter().enumerate() {
                            line(&mut out, &format!("{}. {}", index + 1, job.headline()))?;
                        }
                    }
                }
                Command::Steer => {
                    let arg = argument.trim();
                    if arg.is_empty() {
                        let mode = running
                            .as_ref()
                            .map(|a| a.job.steering().mode())
                            .unwrap_or_else(|| chat.engine.steering().mode());
                        let pending = running
                            .as_ref()
                            .map(|a| a.job.steering().counts().0)
                            .unwrap_or(0);
                        line(
                            &mut out,
                            &format!(
                                "转向模式：{} · 待生效转向 {} 项 · 用法：/steer <新指令> | /steer mode one|all | /steer clear",
                                mode.as_str(),
                                pending
                            ),
                        )?;
                    } else if arg.eq_ignore_ascii_case("clear") {
                        let cleared = running
                            .as_ref()
                            .map(|a| a.job.steering().clear_steer())
                            .unwrap_or(0);
                        line(&mut out, &format!("已清空待生效转向（{cleared} 项）。"))?;
                    } else if let Some(rest) = arg
                        .strip_prefix("mode")
                        .or_else(|| arg.strip_prefix("MODE"))
                        .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
                    {
                        let raw = rest.trim();
                        if raw.is_empty() {
                            let mode = running
                                .as_ref()
                                .map(|a| a.job.steering().mode())
                                .unwrap_or_else(|| chat.engine.steering().mode());
                            line(&mut out, &format!("当前转向模式：{}（可选 one | all）", mode.as_str()))?;
                        } else if let Some(mode) = crate::engine::DeliveryMode::parse(raw) {
                            chat.engine.set_steer_mode(mode);
                            if let Some(active) = &running {
                                active.job.set_steer_mode(mode);
                            }
                            line(&mut out, &format!("已切换转向投递模式：{}", mode.as_str()))?;
                        } else {
                            return Err("用法：/steer mode one|all".into());
                        }
                    } else if running.is_some() || peer.remote_busy() {
                        match submit_steer(
                            &mut out,
                            &mut state,
                            running.as_ref(),
                            &mut peer,
                            arg.to_owned(),
                            crate::engine::SteeringSource::Terminal,
                            false,
                        )? {
                            SteerOutcome::Accepted => {
                                if let Some(active) = &running {
                                    state.status = active.status_label(queue.len());
                                }
                            }
                            SteerOutcome::Closed => {
                                enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, arg.to_owned())?;
                            }
                            SteerOutcome::Failed => {}
                        }
                    } else {
                        enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, arg.to_owned())?;
                    }
                }
                Command::FollowUp => {
                    let task = argument.trim();
                    if task.is_empty() {
                        return Err("用法：/later <跟进任务>（或 Alt+Enter / Ctrl+Enter）".into());
                    }
                    enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, task.to_owned())?;
                }
                Command::Title => title_command(&mut out, &mut state, &argument, color)?,
            }
            Ok(())
        })()
