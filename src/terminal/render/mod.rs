use super::*;

mod part2;
#[allow(unused_imports)]
pub(crate) use part2::*;

pub(crate) fn primary(name: &str) -> bool { !ALIASES.iter().any(|(_, aliases)| aliases.contains(&name)) }

impl Search {
    pub(crate) fn matches(&self) -> impl Iterator<Item = &String> {
        self.prompts.iter().rev().filter(|s| s.contains(&self.query))
    }

    pub(crate) fn hint(&self) -> String {
        let text = self.matches().nth(self.index).map_or(crate::i18n::text("无匹配"), String::as_str);
        crate::t!("搜索历史 [{}] ↑↓ 选择 · Enter 填入 · Esc 返回", self.query) + "  " + &text.replace(['\n', '\t'], " ")
    }
}

impl StartupUpdate {
    pub(crate) fn poll(&mut self, runtime: &tokio::runtime::Handle) -> Option<Result<String>> {
        match self {
            Self::Checking(task) if task.is_finished() => {
                *self = runtime.block_on(task).ok().flatten().map_or(Self::Done, Self::Pending);
                None
            }
            Self::ManualChecking(task) | Self::Installing(task) if task.is_finished() => {
                let result = runtime.block_on(task).unwrap_or_else(|error| Err(error.into()));
                *self = Self::Done;
                Some(result)
            }
            _ => None,
        }
    }

    pub(crate) fn prompting(&self) -> bool { matches!(self, Self::Prompt { .. }) }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Action {
        let Self::Prompt { notice, selected, page } = self else {
            return Action::None;
        };
        if key.kind != KeyEventKind::Press || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return Action::None;
        }
        let choice = match key.code {
            KeyCode::Up => {
                *selected = (*selected + 2) % 3;
                return Action::None;
            }
            KeyCode::Down => {
                *selected = (*selected + 1) % 3;
                return Action::None;
            }
            KeyCode::PageUp => {
                *page = page.saturating_sub(1);
                return Action::None;
            }
            KeyCode::PageDown => {
                *page = page.saturating_add(1);
                return Action::None;
            }
            KeyCode::Enter => *selected,
            KeyCode::Char('1') => 0,
            KeyCode::Char('2') | KeyCode::Esc => 1,
            KeyCode::Char('3') => 2,
            _ => return Action::None,
        };
        let action = match choice {
            0 => Action::InstallUpdate,
            2 => Action::IgnoreUpdate(notice.latest_version.clone()),
            _ => Action::None,
        };
        *self = Self::Done;
        action
    }
}

pub(crate) fn subsequence_score(query: &str, candidate: &str) -> Option<i32> {
    if query.is_empty() { return None; }
    let mut score = 0i32;
    let mut prev_pos: Option<usize> = None;
    let mut prev_char: Option<char> = None;
    let mut cand_iter = candidate.chars().enumerate();
    for qc in query.chars() {
        let mut matched = None;
        for (pos, cc) in cand_iter.by_ref() {
            if cc == qc {
                matched = Some((pos, cc));
                break;
            }
            prev_char = Some(cc);
        }
        let (pos, cc) = matched?;
        score += 10;
        if pos == 0 || matches!(prev_char, Some('-' | '_' | '/')) { score += 8; }
        if prev_pos.is_some_and(|p| pos == p + 1) {
            score += 6;
        } else if let Some(p) = prev_pos { score -= (pos - p - 1) as i32; }
        prev_pos = Some(pos);
        prev_char = Some(cc);
    }
    score -= candidate.chars().count() as i32;
    Some(score)
}

pub(crate) fn paste_warning() -> &'static str {
    rule_book::local("粘贴后将超过 64 KiB，未插入。请分段粘贴。", "Paste would exceed 64 KiB. Nothing inserted; split the text.")
}

pub(crate) fn command_takes_arg(command: Command) -> bool {
    matches!(
        command,
        Command::Help
            | Command::Connect
            | Command::New
            | Command::Resume
            | Command::Continue
            | Command::History
            | Command::Copy
            | Command::CopyMode
            | Command::Models
            | Command::Plan
            | Command::Goal
            | Command::Swarm
            | Command::Btw
            | Command::Queue
            | Command::Steer
            | Command::FollowUp
            | Command::Themes
            | Command::Title
            | Command::Worktrees
            | Command::Handoff
            | Command::Boost
            | Command::Schedule
            | Command::Local(
                "/agents"
                    | "/rename"
                    | "/fork"
                    | "/export"
                    | "/mode"
                    | "/cd"
                    | "/read"
                    | "/memory"
                    | "/remember"
                    | "/forget"
                    | "/mcps"
                    | "/mcp"
                    | "/effort"
                    | "/thinking"
                    | "/permissions"
                    | "/skills"
                    | "/voice"
                    | "/desktop"
                    | "/plugins"
                    | "/plugin"
                    | "/workflow"
                    | "/update"
                    | "/trust"
                    | "/pin"
                    | "/unpin"
                    | "/density"
                    | "/verbose"
                    | "/add-dir"
                    | "/open"
                    | "/project"
                    | "/projects"
                    | "/variants"
                    | "/language"
                    | "/lang"
            )
    )
}

impl Drop for Running {
    fn drop(&mut self) { self.task.abort(); }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cancel_for_session_switch<W: Write>(
    out: &mut Screen<W>,
    chat: &crate::Chat,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<()> {
    queue.clear();
    state.status.clear();
    state.clear_approval();
    state.clear_question();
    if let SessionPeer::Attached { client, remote_busy, remote_status, .. } = peer {
        if *remote_busy {
            client.cancel();
            *remote_busy = false;
        }
        remote_status.clear();
    }
    if let Some(mut active) = running.take() {
        let _ = active.job.try_cancel();
        reply.finish(out)?;
        let _ = chat.runtime.block_on(&mut active.task);
        // Dropping `active` closes and discards its `events`, `notices`, `approvals`,
        // and `questions` channels so stale old-turn events never leak into the new session.
    }
    if let SessionPeer::Host { broker, pending_approval_id, pending_question_id } = peer {
        *pending_approval_id = None;
        *pending_question_id = None;
        broker.publish(crate::broker::WireEvent::TurnDone);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resume_session<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    argument: String,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<()> {
    let sessions = chat.runtime.block_on(chat.store.list())?;
    let id = if argument.is_empty() || argument == "latest" {
        chat.runtime.block_on(chat.store.latest())?.ok_or_else(|| crate::t!("没有可恢复的会话"))?
    } else if sessions.iter().any(|(sid, _)| sid == &argument) {
        argument
    } else {
        let matches: Vec<&str> =
            sessions.iter().filter(|(sid, _)| sid.starts_with(&argument)).map(|(sid, _)| sid.as_str()).collect();
        if matches.len() == 1 { matches[0].to_owned() } else { argument }
    };
    let title = sessions
        .iter()
        .find(|(sid, _)| sid == &id)
        .map(|(_, t)| safe(t).replace(['\n', '\t'], " "))
        .unwrap_or_default();
    if chat.id.as_deref() == Some(id.as_str()) {
        line(out, &format!("当前已在会话：{}", safe(&id)))?;
        return Ok(());
    }
    check_queue_switch(chat, queue, peer)?;
    let messages = chat.runtime.block_on(chat.store.load(&id))?;
    // The load succeeded: from here on the switch happens. A running turn is parked
    // under the session it belongs to, while that is still the current one.
    let parked = if running.is_some() || !queue.is_empty() || peer.remote_busy() {
        park_for_session_switch(out, chat, running, queue, background_runs, reply, state, peer)?
    } else {
        None
    };
    chat.switch_after_park(Some(id.clone()), parked.is_some());
    reset_session_page(out, state, chat)?;
    if messages.is_empty() {
        line(out, crate::t!("该会话暂无历史消息（已切入，下一条消息将在此会话继续）"))?;
    } else {
        show_messages(out, &messages)?;
    }
    state.restore_checklist(chat, &messages);
    if let Some(bg) = background_runs.remove(&id) {
        *running = bg.running;
        *queue = bg.queue;
        if let Some(approval) = bg.pending_approval { state.open_approval(approval); }
        if let Some(question) = bg.pending_question {
            state.question_checked = vec![false; question.options.len()];
            state.question = Some(question);
        }
        if running.is_some() {
            line(out, &format!("已切回运行中会话：{}（后台任务仍在继续 · {} 条消息）", safe(&id), messages.len()))?;
        } else {
            line(out, &format!("已切回会话：{}（继续 {} 项排队任务）", safe(&id), queue.len()))?;
        }
    } else if !title.is_empty() {
        line(out, &format!("{} · {}（{} 条消息）", crate::t!("已恢复：{}", safe(&id)), clip(&title, 40), messages.len()))?;
    } else {
        line(out, &format!("{}（{} 条消息）", crate::t!("已恢复：{}", safe(&id)), messages.len()))?;
    }
    if let Some(notice) = parked { line(out, &notice)?; }
    state.idle = idle_status(crate::idle_label(Some(chat)), &chat.settings.sandbox_status());
    out.flush()?;
    Ok(())
}

pub(crate) fn command_busy(command: Command, local: bool, remote: bool) -> bool {
    local || (remote && command != Command::Local("/diff"))
}

// A parked queue can only be resumed in its owning workspace. Do not
// strand it in the old store or silently kill it when changing projects.
pub(crate) fn workspace_command(
    out: &mut Screen<impl Write>, state: &mut State, chat: &mut crate::Chat,
    name: &str, argument: &str, busy: bool,
    parked: &std::collections::HashMap<String, BackgroundRun>,
) -> Result<()> {
    if !parked.is_empty() {
        return Err("仍有后台会话，请用 /tasks 查看并 /resume 处理后再切换项目".into());
    }
    let notice = crate::commands::execute(chat, name, argument, busy)?;
    reset_session_page(out, state, chat)?;
    line(out, &notice)?;
    Ok(())
}

/// `/editor` and `/terminal`: the terminal is suspended while the user's editor or shell
/// runs in the foreground of it, from `root`. The draft becomes what the editor leaves in
/// its file; the shell changes nothing. Neither sends anything.
pub(crate) fn child(
    terminal: &Terminal,
    out: &mut Screen<impl Write>,
    state: &mut State,
    root: &Path,
    command: Command,
) -> io::Result<()> {
    if command == Command::Editor {
        let mut editor = crate::commands::editor().map_err(io::Error::other)?;
        editor.current_dir(root);
        let file = EditorFile::create(&state.draft)?;
        editor.arg(file.path());
        let result = terminal.suspend(out, state, || foreground(&mut editor));
        return edited(out, state, file, result);
    }
    let mut shell = std::process::Command::new(crate::platform::interactive_shell());
    shell.current_dir(root);
    match terminal.suspend(out, state, || foreground(&mut shell)) {
        Ok(Exited::Code(0)) => line(out, crate::t!("已返回 Lyon。")),
        Ok(Exited::Code(code)) => failure(out, &crate::t!("终端以 {code} 退出。", code = code)),
        #[cfg(unix)]
        Ok(Exited::Stopped) => line(out, crate::t!("终端被挂起，已结束。")),
        Err(error) => failure(out, &crate::t!("无法启动终端：{error}", error = error)),
    }
}

/// What a command says when there is no session yet, in place of the failure each one
/// would otherwise report; `None` for the commands that need no session.
pub(crate) fn empty_session(command: Command, compact_bytes: usize) -> Option<String> {
    Some(match command {
        Command::Local("/usage" | "/stats" | "/cost") => {
            crate::commands::stats_line(0, 0, &crate::model::Usage::default(), 0)
        }
        Command::Local("/context") => crate::commands::context_line(0, 0, compact_bytes),
        Command::Local("/tasks") => crate::t!("当前暂无任务清单").to_owned(),
        Command::Timeline
        | Command::History
        | Command::Copy
        | Command::Compact
        | Command::Local("/undo" | "/redo" | "/export" | "/fork" | "/rename") => {
            crate::t!("当前还没有对话记录，发送一条消息后即可使用").to_owned()
        }
        _ => return None,
    })
}

/// The `/reload` report: how many of each the session can see after rereading.
pub(crate) fn reloaded(models: usize, skills: usize, agents: usize, custom: usize) -> String {
    crate::t!(
        "已重载配置：{models} 模型 · {skills} 技能 · {agents} Agent · {custom} 自定义命令",
        models = models,
        skills = skills,
        agents = agents,
        custom = custom
    )
}

pub(crate) fn sync_session_peer(
    peer: &mut SessionPeer,
    session_id: Option<&str>,
    runtime: &tokio::runtime::Handle,
    out: &mut Screen<impl Write>,
) -> io::Result<()> {
    if peer.session_id() == session_id { return Ok(()); }
    *peer = SessionPeer::None;
    let Some(id) = session_id else {
        return Ok(());
    };
    if let Some(client) = crate::broker::SessionClient::try_attach(id, runtime) {
        let host_ver = client.host_version().map(str::to_owned);
        let host_pid = client.host_pid();
        *peer = SessionPeer::Attached {
            client,
            pending_approval_id: None,
            pending_question_id: None,
            // Wait for the host's initial state snapshot before allowing idle-only edits.
            remote_busy: true,
            remote_status: String::new(),
        };
        line(out, "已连接到活跃会话（多终端实时同步中）")?;
        let cur = env!("CARGO_PKG_VERSION");
        if host_ver.as_deref() != Some(cur) {
            let ver = host_ver.as_deref().unwrap_or("<0.31.2");
            let pid_note = host_pid.map(|p| format!(" · PID {p}")).unwrap_or_default();
            line(
                out,
                &format!(
                    "⚠ 当前会话由不同版本宿主进程托管（宿主 {ver}{pid_note}，当前客户端 {cur}）；若刚升级请退出旧宿主后重连。"
                ),
            )?;
        }
    } else if let Some(broker) = crate::broker::SessionHost::start(id, runtime) {
        *peer = SessionPeer::Host { broker, pending_approval_id: None, pending_question_id: None };
    }
    Ok(())
}

pub(crate) fn submit_steer(
    out: &mut Screen<impl Write>,
    state: &mut State,
    running: Option<&Running>,
    peer: &mut SessionPeer,
    text: String,
    source: crate::engine::SteeringSource,
    restore_draft_on_err: bool,
) -> Result<SteerOutcome> {
    if let Some(active) = running {
        match active.job.steer(text.clone(), source) {
            Ok(_) => {
                let pending = active.job.steering().counts().0;
                let msg = if crate::i18n::current() == crate::i18n::Lang::En {
                    format!("↪ Queued mid-turn steer (pending {pending}): {}", headline(&text))
                } else {
                    format!("↪ 已加入运行中转向（待生效 {pending}）：{}", headline(&text))
                };
                line(out, &msg)?;
                return Ok(SteerOutcome::Accepted);
            }
            Err(err) if err == crate::engine::steering::STEER_CLOSED_ERR => {
                // Active turn already closed its final checkpoint; caller falls back to next-turn enqueue.
                return Ok(SteerOutcome::Closed);
            }
            Err(err) => {
                if restore_draft_on_err {
                    state.draft = text;
                    state.cursor = state.draft.len();
                }
                failure(out, &format!("转向队列已满或无效（{err}）"))?;
                return Ok(SteerOutcome::Failed);
            }
        }
    }
    if let SessionPeer::Attached { client, remote_busy, .. } = peer
        && *remote_busy
    {
        match client.steer(text.clone()) {
            crate::broker::SteerPostResult::Accepted => {
                let msg = if crate::i18n::current() == crate::i18n::Lang::En {
                    format!("↪ Sent mid-turn steer to host: {}", headline(&text))
                } else {
                    format!("↪ 已向宿主发送运行中转向：{}", headline(&text))
                };
                line(out, &msg)?;
                return Ok(SteerOutcome::Accepted);
            }
            crate::broker::SteerPostResult::Closed => {
                return Ok(SteerOutcome::Closed);
            }
            crate::broker::SteerPostResult::Unsupported => {
                if restore_draft_on_err {
                    state.draft = text;
                    state.cursor = state.draft.len();
                }
                let msg = if crate::i18n::current() == crate::i18n::Lang::En {
                    "Host version does not support mid-turn /steer (HTTP 404); use Alt+Enter or /later to queue a follow-up."
                } else {
                    "宿主版本较旧，不支持运行中转向（HTTP 404）；可用 Alt+Enter 或 /later 排队跟进。"
                };
                line(out, msg)?;
                return Ok(SteerOutcome::Failed);
            }
            crate::broker::SteerPostResult::Rejected
            | crate::broker::SteerPostResult::Disconnected => {
                if restore_draft_on_err {
                    state.draft = text;
                    state.cursor = state.draft.len();
                }
                failure(out, crate::t!("宿主拒绝转向请求或连接已断开；输入已保留，请稍后重试。"))?;
                return Ok(SteerOutcome::Failed);
            }
        }
    }
    Ok(SteerOutcome::Closed)
}

/// `/swarm <任务>`: without a task, the usage line. Otherwise the task is queued as one
/// multi-agent collaboration turn, shown as `协作：任务`; a full queue refuses like the
/// other queued commands, without touching the draft.
pub(crate) fn swarm(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    argument: &str,
) -> Result<()> {
    let trimmed = argument.trim();
    let task: std::borrow::Cow<'_, str> = if trimmed.is_empty() {
        if chat.id.is_none() { return Err(crate::t!("用法：/swarm 任务").into()); }
        std::borrow::Cow::Owned(crate::t!("继续推进当前会话中的任务").to_owned())
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
    let id = get_or_create_session(chat, schedule, &task)?;
    user_line(out, &crate::t!("协作：{task}", task = task))?;
    chat.settings.files.clear();
    queue.push_back(Job::Swarm { id, prompt: crate::commands::swarm_prompt(&task) });
    Ok(())
}

pub(crate) fn parse_boost_args(argument: &str) -> Result<(Option<crate::Effort>, &str)> {
    let trimmed = argument.trim();
    if let Some(rest) = trimmed.strip_prefix("--effort")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('='))
    {
        let rest = rest.trim_start();
        let (val, task) = if let Some(after_eq) = rest.strip_prefix('=') {
            match after_eq.split_once(char::is_whitespace) {
                Some((v, t)) => (v.trim(), t.trim()),
                None => (after_eq.trim(), ""),
            }
        } else {
            match rest.split_once(char::is_whitespace) {
                Some((v, t)) => (v.trim(), t.trim()),
                None => (rest.trim(), ""),
            }
        };
        let Some(effort) = crate::Effort::parse_flexible(val) else {
            return Err(crate::t!("用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>").into());
        };
        return Ok((Some(effort), task));
    }
    Ok((None, trimmed))
}

pub(crate) fn nth_final(messages: &[serde_json::Value], n: usize) -> Option<usize> {
    messages.iter().enumerate().rev()
        .filter(|(_, m)| m["role"] == "assistant" && m.get("lyon_interruption").is_none())
        .filter(|(_, m)| m["tool_calls"].as_array().is_none_or(Vec::is_empty))
        .filter(|(_, m)| m["content"].as_str().is_some_and(|s| !s.trim().is_empty()))
        .nth(n.saturating_sub(1)).map(|(i, _)| i)
}

pub(crate) fn copy_payload(messages: &[serde_json::Value], arg: &str, visible: bool) -> Result<String> {
    let arg = arg.trim();
    let n = match arg {
        "last" | "thinking" | "code" | "all" => 1,
        _ => copy_index(arg)?,
    };
    let end = nth_final(messages, n).ok_or_else(|| crate::t!("没有可复制的回复"))?;
    let answer = messages[end]["content"].as_str().unwrap();
    let text = match arg {
        "code" => crate::render::last_code(answer).filter(|s| !s.trim().is_empty())
            .ok_or_else(|| crate::t!("没有可复制的完整代码块"))?.to_owned(),
        "thinking" | "all" => {
            let start = messages[..end].iter().rposition(|m| m["role"] == "user").map_or(0, |i| i + 1);
            let mut parts = Vec::new();
            for m in &messages[start..=end] {
                if m["role"] != "assistant" || m.get("lyon_interruption").is_some() { continue; }
                if visible && let Some(t) = m["lyon_thinking"].as_str().filter(|s| !s.trim().is_empty()) {
                    parts.push(t);
                }
                if arg == "all" && let Some(t) = m["content"].as_str().filter(|s| !s.trim().is_empty()) {
                    parts.push(t);
                }
            }
            if arg == "all" { parts.join("\n\n") }
            else { parts.pop().ok_or_else(|| crate::t!("没有可复制的思考过程"))?.to_owned() }
        }
        _ => answer.to_owned(),
    };
    if text.char_indices().any(|(i,c)| c.is_control() && !matches!(c, '\t' | '\n')
        && !(c == '\r' && text[i+1..].starts_with('\n'))) {
        return Err(crate::t!("原文含不安全的控制字符，未复制").into());
    }
    Ok(text)
}

/// Copies through the first program that accepts the text: exit status 0, or still
/// running after the wait (wl-copy and xsel stay alive to serve the clipboard).
#[cfg(unix)]
pub(crate) fn local_copy(text: &str, programs: &[&[&str]]) -> bool {
    programs.iter().any(|program| matches!(copy_with(program, text), Clip::Exited(true) | Clip::Serving))
}

/// The `general` tab of the help panel: which Lyon this is, what it talks to
/// and where it runs. Without a live session the rows describe the preview.
pub(crate) fn help_general(chat: Option<&crate::Chat>) -> Vec<String> {
    let version = env!("CARGO_PKG_VERSION");
    let mut lines = vec![crate::t!("Lyon {} · 在终端读写代码、运行命令的编码助手", version)];
    match chat {
        Some(chat) => {
            let agent = chat.settings.agent.as_ref().map_or_else(String::new, |agent| format!(" · Agent {}", agent.name));
            lines.push(crate::t!(
                "模型 {}{} · 推理 {} · 思考 {}",
                chat.engine.model().name,
                agent,
                crate::label(chat.settings.effort),
                if chat.settings.thinking { "on" } else { "off" }
            ));
            lines.push(crate::t!("工作目录 {}", crate::platform::display_path(&crate::directory(Some(chat)))));
            lines.push(crate::t!("会话 {}", chat.id.as_deref().map(safe).unwrap_or_else(|| crate::t!("未创建").into())));
            lines.push(crate::t!("权限 {}", crate::permissions(&chat.settings)));
            lines.push(chat.settings.sandbox_status());
        }
        None => {
            lines.push(crate::t!("模型 未连接 · /connect 选择").into());
            lines.push(crate::t!("工作目录 {}", crate::platform::display_path(&crate::directory(None))));
            lines.push(crate::t!("预览模式：命令只展示，不发送").into());
        }
    }
    lines.push(if chat.is_some() {
        crate::t!("输入 / 浏览命令 · ? 打印快捷键").into()
    } else {
        crate::t!("输入 / 浏览命令").into()
    });
    lines
}

/// The help footer. The open tab leads so a narrow terminal still names it:
/// with no room for rows the highlighted row's text follows it, a footer too
/// narrow for the tab bar keeps the switch keys, and a wide one shows the bar.
pub(crate) fn help_hint(tab: HelpTab, row: Option<&str>, width: usize) -> String {
    let open = format!("[{}]", tab.name());
    if let Some(row) = row { return crate::t!("{open} · {row} · Esc 返回", open = open, row = row); }
    let full = crate::t!("命令帮助 {} ←/→/Tab 切换 · Esc 返回", tab.strip());
    if full.width() <= width { full } else { crate::t!("{open} ←/→/Tab 切换 · Esc 返回", open = open) }
}

pub(crate) fn language_command_with(
    out: &mut Screen<impl Write>,
    state: &mut State,
    argument: &str,
    color: bool,
    commit: impl FnOnce(crate::i18n::Lang) -> Result<()>,
) -> Result<()> {
    let code = argument.trim();
    if code.is_empty() {
        if color {
            state.picker = Some(Picker::languages(crate::i18n::current()));
            state.selected = state
                .picker
                .as_ref()
                .and_then(|picker| {
                    picker
                        .items
                        .iter()
                        .position(|item| item.note == crate::t!("当前"))
                })
                .unwrap_or(0);
            return Ok(());
        }
        return line(out, crate::t!("用法：/language 代码 | /lang")).map_err(Into::into);
    }
    let Some(lang) = crate::i18n::Lang::parse(code) else {
        let code = safe(code);
        return Err(crate::t!("未知语言：{code}", code = code).into());
    };
    let label = lang.label();
    // The confirmation speaks the language the user was reading when they typed
    // the command, not the one just chosen: the rest of the interface follows on
    // the next start, so a notice in the new language could be unreadable here.
    let prev = crate::i18n::current();
    let notice =
        crate::i18n::render_in(prev, "已切换界面语言：{label}。重启 Lyon 后全部界面生效。", &[], &[("label", &label)]);
    let saved = commit(lang);
    line(out, &notice)?;
    if let Err(error) = saved {
        failure(out, &crate::i18n::render_in(prev, "语言保存失败：{error}", &[], &[("error", &error)]))?;
    }
    Ok(())
}

pub(crate) fn display_command(out: &mut Screen<impl Write>, state: &mut State, chat: Option<&crate::Chat>,
                   command: Command, arg: &str) -> Result<()> {
    let redraw = match command {
        Command::Local("/verbose") => return Ok(toggle_verbose(out)?),
        Command::Local("/density") => {
            density_command(out, state, arg)?;
            !arg.is_empty() && (chat.is_none() || !matches!(arg, "normal" | "verbose"))
        }
        Command::Themes => {
            theme_command(out, state, arg)?;
            matches!(arg, "edge" | "sigil")
        }
        _ => unreachable!(),
    };
    if redraw { brand(out, state, chat)?; }
    Ok(())
}

pub(crate) fn open_profile_picker(
    out: &mut Screen<impl Write>,
    state: &mut State,
    current_profile: Option<&str>,
    current_model: Option<&str>,
) -> io::Result<()> {
    match crate::profiles::picker_choices() {
        Ok(choices) if !choices.is_empty() => {
            state.picker = Some(profile_picker(choices, current_profile, current_model));
        }
        Ok(_) => line(out, crate::t!("暂无已配置模型，请输入 /connect 接入供应商"))?,
        Err(error) => failure(out, &error.to_string())?,
    }
    Ok(())
}

/// `/title on|off`: OSC 0 titles follow the status bar once switched on.
pub(crate) fn title_command(out: &mut Screen<impl Write>, state: &mut State, argument: &str, color: bool) -> Result<()> {
    match argument {
        "on" if !color => return Err(crate::t!("纯文本模式不支持终端标题。").into()),
        "on" => {
            state.title = true;
            line(out, crate::t!("已开启终端标题。"))?;
        }
        "off" => {
            state.title = false;
            if color && !state.title_text.is_empty() { write!(out, "\x1b]0;\x07")?; }
            state.title_text.clear();
            line(out, crate::t!("已关闭终端标题。"))?;
        }
        "" => line(out, &crate::t!("终端标题：{}。用法：/title on|off", if state.title { "on" } else { "off" }))?,
        _ => return Err(crate::t!("用法：/title on|off").into()),
    }
    Ok(())
}

impl ScheduleScope {
    pub(crate) fn of(chat: &crate::Chat) -> Self {
        Self { session_id: chat.id.clone(), workspace_root: chat.settings.root.clone() }
    }
}

impl BoundSchedule {
    pub(crate) fn new() -> Self {
        Self { inner: crate::commands::Schedule::new(), scopes: std::collections::HashMap::new(), pending: Vec::new() }
    }

    pub(crate) fn run(&mut self, runtime: &tokio::runtime::Handle, argument: &str, scope: ScheduleScope) -> String {
        let trimmed = argument.trim();
        let outcome = crate::commands::schedule(&mut self.inner, runtime, trimmed);
        match &outcome {
            crate::commands::ScheduleOutcome::Added { id, .. } => {
                self.scopes.insert(*id, scope);
            }
            crate::commands::ScheduleOutcome::Cancelled { id, .. } => {
                self.scopes.remove(id);
            }
            crate::commands::ScheduleOutcome::Missing { id, .. } => {
                let before = self.pending.len();
                self.pending.retain(|(pending_id, _, pending_scope)| {
                    pending_id != id || pending_scope != &scope
                });
                if self.pending.len() < before {
                    return crate::commands::cancelled_text(*id);
                }
            }
            crate::commands::ScheduleOutcome::Listed(_) | crate::commands::ScheduleOutcome::Usage(_) => {}
        }
        outcome.text().to_owned()
    }

    pub(crate) fn materialize(&mut self, previous: &ScheduleScope, id: &str) {
        for scope in self.scopes.values_mut().chain(self.pending.iter_mut().map(|(_, _, scope)| scope)) {
            if scope == previous { scope.session_id = Some(id.to_owned()); }
        }
    }

    pub(crate) fn harvest_fired(&mut self, current: &ScheduleScope) {
        while let Ok(id) = self.inner.fired.try_recv() {
            let scope = self.scopes.remove(&id);
            if let Some(prompt) = self.inner.take(id)
                && scope.as_ref().is_some_and(|bound| bound == current)
            {
                self.pending.push((id, prompt, scope.unwrap()));
            }
        }
    }

    pub(crate) fn pop_matching(&mut self, current: &ScheduleScope) -> Option<(u64, String)> {
        while !self.pending.is_empty() {
            let (id, prompt, scope) = self.pending.remove(0);
            if &scope == current { return Some((id, prompt)); }
        }
        None
    }

    pub(crate) fn cancel_except(&mut self, keep: Option<&ScheduleScope>) -> usize {
        let stale: Vec<u64> = self.scopes.iter().filter(|(_, scope)| Some(*scope) != keep).map(|(&id, _)| id).collect();
        let mut cancelled = 0;
        for id in stale {
            self.scopes.remove(&id);
            if self.inner.cancel(id).is_some() { cancelled += 1; }
        }
        let before = self.pending.len();
        self.pending.retain(|(_, _, scope)| Some(scope) == keep);
        cancelled += before - self.pending.len();
        cancelled
    }

    pub(crate) fn has_pending(&self) -> bool { !self.pending.is_empty() }

    pub(crate) fn next_deadline(&self) -> Option<std::time::Instant> { self.inner.next_deadline() }
}

// Inline mode shares the terminal with the user's shell. Clear only the
// viewport on a preview-to-live handoff, never the emulator's saved lines.
pub(crate) fn prepare_live_page(out: &mut Screen<impl Write>) -> io::Result<()> {
    if out.color && out.inline {
        // tmux archives even a 2J erase. Erase the visible preview in place
        // instead, leaving saved lines outside the viewport untouched.
        for row in 0..out.rows {
            queue!(out, cursor::MoveTo(0, row), Clear(ClearType::CurrentLine))?;
        }
        execute!(out, cursor::MoveTo(0, 0))?;
    }
    Ok(())
}

pub(crate) fn failure(out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
    let message = ColorTier::detect(out.color).error(&model_reason(text));
    transcript(out, &message)
}

impl<W: Write> Write for Screen<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> { self.writer.write(buf) }
    fn flush(&mut self) -> io::Result<()> { self.writer.flush() }
}

/// Ends a turn on the screen: flushes the open thought, text and tool batch,
/// then clears the thought thread so the next turn's first `Thinking` opens a
/// new header rather than continuing (and hiding behind) the previous one.
pub(crate) fn attached_turn_done(out: &mut Screen<impl Write>, reply: &mut Reply) -> io::Result<()> {
    reply.finish(out)?;
    reply.clear_pending_tools();
    Ok(())
}

pub(crate) fn transcript(out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
    out.clear_overlapping_dock_before_line()?;
    out.append(text)?;
    if !text.ends_with('\n') { out.append("\n")?; }
    out.save()
}

pub(crate) fn mouse_enabled_for(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v != std::ffi::OsStr::new("0"))
}

pub(crate) fn alt_mouse_enabled() -> bool { alt_mouse_enabled_for(std::env::var_os("LYON_RUST_MOUSE").as_deref()) }

/// On Windows, `crossterm::event::DisableMouseCapture` fails with
/// `"Initial console modes not set"` if `EnableMouseCapture` was never called
/// in this process. Tracking activation keeps startup, `/copy-mode`, suspend,
/// and exit safe across Windows consoles while preserving Unix behavior.
///
/// Disabling while inactive is a successful no-op. A failed operation leaves the
/// recorded state untouched so callers observe the error and can retry: a failed
/// enable never authorizes a later disable, and a failed disable keeps ownership.
/// Repeated enables still issue the command, resetting the terminal's mouse modes.
/// Queued command acceptance is not proof of a successful subsequent flush.
pub(crate) fn mouse_capture_transition(
    active: &std::sync::atomic::AtomicBool,
    enable: bool,
    operation: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    if !enable && !active.load(Ordering::Relaxed) { return Ok(()); }
    operation()?;
    active.store(enable, Ordering::Relaxed);
    Ok(())
}

/// Repaints only the active scroll region `1..(rows - FOOTER - reserved_above)`
/// from `out.lines` without disturbing native scrollback, eliminating blank voids
/// when the bottom dock or completion menu shrinks.
pub(crate) fn repaint_scroll_region(
    out: &mut Screen<impl Write>,
    columns: u16,
    rows: u16,
    reserved_above: u16,
) -> io::Result<()> {
    let scroll_bottom = rows.saturating_sub(FOOTER + reserved_above).max(1);
    set_scroll_bottom(out, scroll_bottom)?;
    for r in 0..scroll_bottom {
        queue!(out, cursor::MoveTo(0, r), Clear(ClearType::CurrentLine))?;
    }
    queue!(out, cursor::MoveTo(0, 0))?;
    if rows <= FOOTER + reserved_above {
        return out.save();
    }
    let mut remaining = usize::from(scroll_bottom.saturating_sub(1));
    let width = usize::from(columns.max(1));
    let mut first = out.lines.len();
    out.column = 0;
    let mut wraps = std::collections::VecDeque::new();
    for line in out.lines.iter().rev() {
        wraps.clear();
        let (height, col) = measure(line, width, 0, |offset| {
            wraps.push_back(offset);
            if wraps.len() > remaining + 1 {
                wraps.pop_front();
            }
        });
        if first == out.lines.len() {
            out.column = col;
        }
        if height > remaining {
            let take = remaining + usize::from(!line.ends_with('\n'));
            if take != 0 {
                let offset = wraps[wraps.len() - take];
                out.writer.write_all(style_at(line, offset).as_bytes())?;
                out.writer
                    .write_all(line[offset..].replace('\n', "\r\n").as_bytes())?;
            }
            break;
        }
        remaining -= height;
        first -= 1;
    }
    for line in out.lines.range(first..) {
        out.writer
            .write_all(line.replace('\n', "\r\n").as_bytes())?;
    }
    out.save()
}

/// Whether the grid differs from what the screen last drew for: what the per-tick size
/// poll and a resize event both ask before doing anything.
pub(crate) fn grid_changed(out: &Screen<impl Write>, cols: u16, rows: u16) -> bool {
    usize::from(cols.max(1)) != out.width || rows.max(1) != out.rows
}

pub(crate) fn set_scroll_bottom(out: &mut impl Write, bottom: u16) -> io::Result<()> {
    // DECSTBM ignores equal margins; reset any old region instead.
    if bottom < 2 { out.write_all(b"\x1b[r") } else { write!(out, "\x1b[1;{bottom}r") }
}

pub(crate) fn close_menu(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    state.last_dock_panel_rows = 0;
    if state.menu_rows != 0 {
        if mouse_enabled() && !state.scrollable { queue_disable_mouse_capture(out)?; }
        if out.inline && !out.pinned_dock {
            out.restore()?;
            state.menu_rows = 0;
            return Ok(());
        }
        let (columns, rows) = terminal::size()?;
        if !out.inline && state.scroll.is_none() {
            repaint_scroll_region(out, columns, rows, 0)?;
            state.menu_rows = 0;
            return Ok(());
        }
        if let Some(top) = state.prompt_top
            && top < rows
        {
            queue!(out, cursor::MoveTo(0, top), Clear(ClearType::FromCursorDown))?;
        }
        reserve_prompt(out)?;
        queue!(out, cursor::RestorePosition)?;
        state.menu_rows = 0;
    }
    Ok(())
}

pub(crate) fn title_text(status: &str) -> String {
    let status = safe(status).replace(['\n', '\t'], " ").replace(['\x07', '\x1b'], "");
    format!("Lyon · {status}")
}

pub(crate) fn draw_input_row(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    if !out.color { return plain_input(out, state); }
    draw_title(out, state)?;
    let (columns, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
    draw_input_at(out, state, columns.max(1), rows.max(1))
}

pub(crate) fn footer_hint(state: &State, entries: &[(String, String)], start: usize, end: usize,
               height: u16, width: usize, menu: Option<Menu>) -> (String, &'static str) {
    if let Some(search) = &state.search {
        (search.hint(), "")
    } else if let Some(connect) = &state.connect {
        (connect.hint(entries, start + 1, end), "")
    } else if let Some(picker) = &state.picker {
        (picker.hint(entries, start + 1, end, height, state.selected), "")
    } else if let Some(panel) = &state.mcp {
        (panel.hint(entries, start + 1, end, height, state.selected), "")
    } else if let Some(panel) = &state.permissions {
        (panel.hint(entries, height, state.selected, width), "")
    } else if height > 0 && !entries.is_empty() {
        let hint = match menu {
            Some(Menu::Mention { .. }) => crate::t!(
                "[@ {}-{}/{}] ↑↓ 选择  PgUp/PgDn 翻页  Tab 补全  Enter 确认  Esc 关闭", start + 1, end, entries.len()),
            _ => crate::t!("[{}-{}/{}] ↑↓ 选择  PgUp/PgDn 翻页  Tab 补全  Enter 确认", start + 1, end, entries.len()),
        };
        (hint, "")
    } else if state.paste_overflow {
        (paste_warning().to_owned(), "")
    } else if let Some(msg) = state.active_ephemeral_hint() {
        (msg.to_owned(), "")
    } else if entries.is_empty() && state.status.is_empty() && state.draft.contains('\n') {
        let row = 1 + state.draft.bytes().take(state.cursor).filter(|&b| b == b'\n').count();
        let total = 1 + state.draft.matches('\n').count();
        (format!("row {row}/{total}  {}", state.idle), crate::i18n::text("就绪"))
    } else if entries.is_empty() && state.status_text().is_empty() {
        (state.idle.clone(), crate::i18n::text("就绪"))
    } else if let Some((name, _)) = entries.get(state.selected) {
        (format!("[{name}]"), "")
    } else { (state.status_text(), "") }
}

/// The view of the pending approval, with `approval_page` clamped to its last page.
pub(crate) fn approval_view(state: &mut State, width: usize) -> Option<ListView> {
    let approval = state.approval.as_ref()?;
    let status = state.status_text();
    let mut view = list_view(
        &approval_head(&approval.name, &approval.summary),
        &mut state.approval_page,
        state.approval_selected,
        &approval_hint(approval.rule.as_deref(), approval.once_only, approval.sandbox_choice),
        safe(&status),
        width,
        true,
    );
    view.actions = approval_choices(approval.name.starts_with("mcp__"), approval.rule.as_deref(), approval.once_only, approval.sandbox_choice)
        .into_iter().map(|(label, note)| (label.into(),note.into())).collect();
    Some(view)
}

/// The header of the question: one line, whatever the model wrote.
pub(crate) fn question_head(question: &str) -> String {
    format!("? {}", safe(question).replace(['\n', '\t'], " "))
}

/// The box of a multi question in front of `text`: `[x] ` when checked.
pub(crate) fn question_box(checked: bool, text: &str) -> String {
    format!("{}{text}", if checked { "[x] " } else { "[ ] " })
}

/// The view of the pending question, with `question_page` clamped to its last
/// page; the status row shows the text being typed once the input is open.
pub(crate) fn question_view(state: &mut State, width: usize) -> Option<ListView> {
    let question = state.question.as_ref()?;
    let input = state.question_input.is_some();
    let hint = question_hint(question.multi, question.options.len(), input);
    let status_text = state.status_text();
    let status = match &state.question_input {
        Some(text) => format!("> {text}"),
        None => safe(&status_text),
    };
    Some(list_view(
        &question_head(&question.question),
        &mut state.question_page,
        state.question_selected,
        &hint,
        status,
        width,
        !input,
    ))
}

pub(crate) fn approval_cells(hint: &str, width: usize, max: usize) -> Vec<String> {
    let wrapped = wrap(hint, width);
    if wrapped.len() <= max { return wrapped; }
    cells(hint, width).into_iter().take(max).collect()
}

pub(crate) fn decision_note(name: &str, decision: &crate::engine::Decision) -> String {
    let name = safe(name);
    match decision {
        crate::engine::Decision::Once => { crate::t!("已允许一次：{name}", name = name) }
        crate::engine::Decision::Session if name.starts_with("mcp__") => format!("✓ {name} · {}", crate::t!("仅本次会话，不写入文件")),
        crate::engine::Decision::Session => { crate::t!("本会话允许同类：{name}", name = name) }
        crate::engine::Decision::UnsandboxedOnce => rule_book::local("已允许单次无沙箱运行", "Allowed once without sandbox").to_owned(),
        crate::engine::Decision::UnsandboxedSession => rule_book::local("已允许本会话无沙箱运行", "Allowed unsandboxed for this session").to_owned(),
        crate::engine::Decision::Always => format!("{} · {name}", rule_book::local("请求保存全局规则", "Requested global rule")),
        crate::engine::Decision::Deny => crate::t!("已拒绝：{name}", name = name),
    }
}

pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        if !line.is_empty() && line.width() + 1 + word.width() > width {
            lines.push(line.trim_end().to_owned());
            line.clear();
        }
        if !line.is_empty() { line.push(' '); }
        let mut rest = word;
        while !rest.is_empty() {
            let head = clip(rest, width);
            if head.len() == rest.len() { break; }
            if head.is_empty() {
                let cluster = rest.graphemes(true).next().unwrap_or(rest);
                rest = &rest[cluster.len()..];
                lines.push("?".into());
                continue;
            }
            rest = &rest[head.len()..];
            lines.push(head.to_owned());
        }
        line.push_str(rest);
    }
    if !line.is_empty() { lines.push(line.trim_end().to_owned()); }
    lines
}

pub(crate) fn plain_byte_at_visual_col(plain: &str, width: usize, target_subrow: usize, target_col: usize) -> usize {
    let w = width.max(1);
    let mut subrow = 0usize;
    let mut col = 0usize;
    let mut pos = 0usize;
    while pos < plain.len() {
        let (bytes, cells) = cell_at(&plain[pos..], col, w);
        if col > 0 && cells > 0 && col + cells > w {
            subrow += 1;
            col = 0;
        }
        if subrow == target_subrow && col >= target_col { return pos; }
        if subrow > target_subrow { return pos; }
        col += cells;
        pos += bytes;
    }
    plain.len()
}

pub(crate) fn selection_valid<W: Write>(out: &Screen<W>, sel: Selection) -> bool {
    let valid = |anchor: &TextAnchor| {
        anchor.line_abs.checked_sub(out.base).is_some_and(|idx| {
            idx < out.lines.len() && anchor.byte <= plain_line(&out.lines[idx]).len()
        })
    };
    valid(&sel.start) && valid(&sel.end)
}

/// Loads an older page of messages from SQLite session history and prepends them
/// into the alternate-screen buffer while locking the reader's content anchor.
pub(crate) fn load_older_history_page(
    out: &mut Screen<impl Write>,
    chat: &crate::Chat,
    state: &mut State,
    page_messages: usize,
) -> io::Result<bool> {
    if out.history_loaded_from == 0 { return Ok(false); }
    let Some(id) = chat.id.as_deref() else {
        return Ok(false);
    };
    let Ok(messages) = chat.runtime.block_on(chat.store.load(id)) else {
        return Ok(false);
    };
    let end = out.history_loaded_from.min(messages.len());
    if end == 0 {
        out.history_loaded_from = 0;
        return Ok(false);
    }
    let start = end.saturating_sub(page_messages.max(1));
    let mut older_lines: Vec<String> = Vec::new();
    for msg in &messages[start..end] {
        let role = msg["role"].as_str().unwrap_or("");
        let content = msg["content"].as_str().unwrap_or("");
        if content.trim().is_empty() { continue; }
        let prefix = if role == "user" {
            if crate::i18n::current() == crate::i18n::Lang::En { "▎ You   " } else { "▎ 你    " }
        } else {
            ""
        };
        for (i, l) in content.lines().enumerate() {
            let p = if i == 0 { prefix } else if !prefix.is_empty() { "        " } else { "" };
            older_lines.push(format!("{p}{l}\n"));
        }
    }
    out.history_loaded_from = start;
    if older_lines.is_empty() { return Ok(false); }
    let added = older_lines.len();
    let mut added_rows = 0usize;
    for line in older_lines.into_iter().rev() {
        added_rows += line_row_count(&line, out.width);
        out.lines_bytes += line.len();
        out.lines.push_front(line);
        out.row_cache.push_front(std::cell::Cell::new((0, 0)));
    }
    if let Some(mark) = out.banner.as_mut() { mark.start += added; }
    if let Some(top) = state.scroll.as_mut() { *top = top.saturating_add(added_rows); }
    if let Some(a) = state.scroll_anchor.as_mut() { a.line_abs += added; }
    if let Some(s) = state.selection.as_mut() {
        s.start.line_abs += added;
        s.end.line_abs += added;
    }
    Ok(true)
}
