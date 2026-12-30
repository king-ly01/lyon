use super::*;

mod part2;
#[allow(unused_imports)]
pub(crate) use part2::*;

impl Theme {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "default" => Some(Self::Default),
            "ocean" => Some(Self::Ocean),
            "mono" => Some(Self::Mono),
            "edge"=>Some(Self::Edge), "sigil"=>Some(Self::Sigil),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Ocean => "ocean",
            Self::Mono => "mono", Self::Edge=>"edge",Self::Sigil=>"sigil",
        }
    }

    pub(crate) fn prompt(self, color: bool) -> Option<&'static str> {
        if !color { return None; }
        match self {
            Self::Default | Self::Edge | Self::Sigil => Some("\x1b[94m"),
            Self::Ocean => Some("\x1b[38;5;39m"),
            Self::Mono => None,
        }
    }

    pub(crate) fn highlight(self, color: bool) -> Option<&'static str> {
        if !color { return None; }
        match self {
            Self::Default | Self::Edge | Self::Sigil => Some("\x1b[1;36m"),
            Self::Ocean => Some("\x1b[1;38;5;51m"),
            Self::Mono => None,
        }
    }
}

pub(crate) fn parse<'a>(text: &'a str, table: &'static [(Command, &'static str, &'static str)]) -> Option<(Command, &'a str)> {
    let (name, argument) = split(text);
    table.iter().find(|(_, candidate, _)| *candidate == name).map(|(command, _, _)| (*command, argument))
}

pub(crate) fn hex_decode(text: &str) -> Option<String> {
    if text.is_empty() || text.len() % 2 != 0 { return None; }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// Scores typo similarity against both the full command name and its matching-length prefix
/// so `/plub` (distance 1 from `plug` in `plugins`) ranks `/plugins` #1 immediately!
pub(crate) fn typo_score(query: &str, candidate: &str) -> Option<i32> {
    let qlen = query.chars().count();
    let clen = candidate.chars().count();
    if qlen < 3 || clen < 2 || !query.is_ascii() {
        return None;
    }
    let max_dist = if qlen <= 4 { 1 } else { 2 };
    let full_d = damerau_levenshtein(query, candidate);
    let pref_len = qlen.min(clen);
    let cand_pref: String = candidate.chars().take(pref_len).collect();
    let pref_d = damerau_levenshtein(query, &cand_pref);
    let best_d = full_d.min(pref_d);
    if best_d > max_dist {
        return None;
    }
    if qlen <= 4 && query.chars().next() != candidate.chars().next() {
        return None;
    }
    let prefix_bonus = if pref_d <= 1 && clen >= qlen { 15 } else { 0 };
    Some(100 - (best_d as i32) * 30 + prefix_bonus - (clen.abs_diff(qlen) as i32))
}

impl Ranks {
    pub(crate) fn push(&mut self, query: &str, short: &str, description: &str, entry: Entry) {
        if short == query {
            self.exact.push(entry);
        } else if short.starts_with(query) {
            self.prefix.push(entry);
        } else if short.contains(query) {
            self.contains.push(entry);
        } else if let Some(score) = subsequence_score(query, short) {
            self.fuzzy.push((score, entry));
        } else if description.to_lowercase().contains(query) {
            self.description.push(entry);
        } else if let Some(mut score) = typo_score(query, short) {
            if description.contains("别名") || description.to_ascii_lowercase().contains("alias") {
                score -= 3;
            }
            self.typo.push((score, entry));
        }
    }

    pub(crate) fn is_named(&self) -> bool {
        self.exact.is_empty() && self.prefix.is_empty() && self.contains.is_empty() && self.fuzzy.is_empty()
    }
}

pub(crate) fn command_requires_arg(command: Command) -> bool {
    matches!(
        command,
        Command::Plan
            | Command::Goal
            | Command::Btw
            | Command::FollowUp
            | Command::Boost
            | Command::Local("/rename" | "/read" | "/remember" | "/forget")
    )
}

impl Job {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Turn { .. } | Self::Swarm { .. } => crate::t!("思考中").to_owned(),
            Self::Compact { .. } => crate::t!("压缩中").to_owned(),
            Self::SideQuestion { .. } => crate::t!("旁问中").to_owned(),
            Self::Plan { .. } => crate::t!("规划中").to_owned(),
            Self::Review { .. } => crate::t!("审查中").to_owned(),
            Self::Boost { .. } => crate::t!("推进中").to_owned(),
        }
    }

    pub(crate) fn headline(&self) -> String {
        match self {
            Self::Turn { prompt, .. } | Self::Swarm { prompt, .. } => headline(prompt),
            Self::Compact { .. } => crate::t!("压缩会话").to_owned(),
            Self::SideQuestion { prompt } => { crate::t!("旁问：{}", headline(prompt)) }
            Self::Plan { prompt, .. } => crate::t!("规划：{}", headline(prompt)),
            Self::Review { .. } => crate::t!("审查当前改动").to_owned(),
            Self::Boost { prompt, .. } => { crate::t!("推进：{}", headline(prompt)) }
        }
    }

    pub(crate) fn steerable_prompt(&self) -> Option<String> {
        match self {
            Self::Turn { prompt, .. }
            | Self::Swarm { prompt, .. }
            | Self::Plan { prompt, .. }
            | Self::Boost { prompt, .. } => Some(prompt.clone()),
            Self::Compact { .. } | Self::SideQuestion { .. } | Self::Review { .. } => None,
        }
    }
}

pub(crate) fn session_title(text: &str) -> String {
    let title = headline(text);
    if title.is_empty() { crate::t!("新会话").to_owned() } else { title }
}

pub(crate) fn classify(notice: &str) -> Notice {
    if notice.starts_with('✗') { return Notice::Line(safe(notice).trim_end().to_owned()); }
    let notice = safe(notice).replace(['\n', '\t'], " ");
    if notice.starts_with(['☐', '◐', '☑']) {
        Notice::Line(notice.trim_end().to_owned())
    } else if notice.starts_with("Finished after") {
        Notice::Finished
    } else if notice.starts_with("Working ·") {
        Notice::Ignore
    } else { Notice::Status(notice) }
}

pub(crate) fn spinner(elapsed: std::time::Duration) -> char {
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    FRAMES[(elapsed.as_millis() / 100 % 10) as usize]
}

pub(crate) fn user_line(out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
    match out.density.effective(out.width) {
        Density::Plain => return transcript(out, &safe(text)),
        Density::Rich => {
            // Emit one logical line per user newline without hard-splitting at
            // `out.width` or forcing a harsh solid background box, so zooming
            // reflows cleanly and matches AGY CLI on both dark and light themes.
            let mut result = String::from("\n");
            let mut label = if crate::i18n::current() == crate::i18n::Lang::En { "You   " } else { "你    " };
            for line in safe(text).lines() {
                result += &crate::render::paint("▎ ", 4, out.color);
                result += &styled(&format!("{label}{line}"), "1", out.color);
                result.push('\n');
                label = "      ";
            }
            return transcript(out, &result);
        }
        _ => (),
    }
    let prompt = styled("› ", "94", out.color);
    let body = styled(&safe(text).replace('\n', "\n  "), "1;97", out.color);
    transcript(out, &format!("\n{prompt}{body}"))
}

// Check before creating a new session or fork so a blocked switch leaves no empty session.
pub(crate) fn check_queue_switch(chat: &crate::Chat, queue: &std::collections::VecDeque<Job>, peer: &SessionPeer) -> Result<()> {
    if !queue.is_empty() && (peer.remote_busy() || chat.id.is_none()) {
        return Err("仍有排队任务，暂时无法切换会话，请等待队列处理完毕".into());
    }
    Ok(())
}

pub(crate) fn poll_background_runs<W: Write>(
    out: &mut Screen<W>,
    chat: &crate::Chat,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
) -> Result<bool> {
    let mut changed = false;
    for (id, bg) in background_runs.iter_mut() {
        let Some(active) = bg.running.as_mut() else { continue; };
        let short: String = id.chars().take(8).collect();
        for _ in 0..256 {
            if active.events.try_recv().is_err() { break; }
        }
        while active.notices.try_recv().is_ok() {}
        if bg.pending_approval.is_none()
            && let Ok(approval) = active.approvals.try_recv()
        {
            bg.pending_approval = Some(approval);
            if !bg.notified_wait {
                bg.notified_wait = true;
                line(out, &format!("后台会话 {short} 等待审批，输入 /resume {short} 切回处理"))?;
                changed = true;
            }
        }
        if bg.pending_question.is_none()
            && let Ok(question) = active.questions.try_recv()
        {
            bg.pending_question = Some(question);
            if !bg.notified_wait {
                bg.notified_wait = true;
                line(out, &format!("后台会话 {short} 等待回答，输入 /resume {short} 切回处理"))?;
                changed = true;
            }
        }
        if active.task.is_finished() && active.events.is_empty() {
            let result = chat.runtime.block_on(&mut active.task);
            bg.running = None;
            bg.pending_approval = None;
            bg.pending_question = None;
            match result {
                Ok(Ok(())) if !bg.queue.is_empty() => (),
                Ok(Ok(())) => { line(out, &format!("后台会话 {short} 已完成（/resume {short} 查看）"))?; }
                Ok(Err(error)) => { failure(out, &format!("后台会话 {short} 失败：{error}"))?; }
                Err(error) => { failure(out, &format!("后台会话 {short} 异常：{error}"))?; }
            }
            if !bg.queue.is_empty() {
                line(out, &format!("后台会话 {short} 仍有 {} 项排队任务，输入 /resume {short} 继续", bg.queue.len()))?;
            }
            changed = true;
        }
    }
    background_runs.retain(|_, bg| bg.running.is_some() || !bg.queue.is_empty());
    Ok(changed)
}

/// `/new`: the session exists before anything is parked, so a failed create leaves a
/// running turn exactly where it is; it is then parked under the session it belongs to
/// and the page opens on the new session.
#[allow(clippy::too_many_arguments)]
pub(crate) fn new_session<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    argument: &str,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<()> {
    check_queue_switch(chat, queue, peer)?;
    let id = chat.runtime.block_on(chat.store.create(&session_title(argument)))?;
    let parked = if running.is_some() || !queue.is_empty() || peer.remote_busy() {
        park_for_session_switch(out, chat, running, queue, background_runs, reply, state, peer)?
    } else {
        None
    };
    chat.switch_after_park(Some(id.clone()), parked.is_some());
    reset_session_page(out, state, chat)?;
    line(out, &crate::t!("新会话：{}", safe(&id)))?;
    if let Some(notice) = parked { line(out, &notice)?; }
    Ok(())
}

pub(crate) fn extra(out: &mut Screen<impl Write>, chat: &mut crate::Chat, name: &str, argument: &str, busy: bool) -> Result<()> {
    let text = crate::commands::execute(chat, name, argument, busy)?;
    if !text.is_empty() { line(out, &text)?; }
    Ok(())
}

/// Runs `/trust` and refreshes the session state that depends on workspace trust:
/// the custom-command/skill catalog and the selected workspace agent. A revoke
/// error still refreshes because the failed policy write may already have
/// tightened the effective permissions or invalidated the trust file.
pub(crate) fn handle_trust_command<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    state: &mut State,
    argument: &str,
    busy: bool,
) -> Result<()> {
    let result = extra(out, chat, "/trust", argument, busy);
    let refresh = if matches!(argument.trim(), "allow" | "on" | "revoke" | "off") {
        Some(refresh_trust_dependents(chat, state))
    } else {
        None
    };
    result?;
    if let Some(Err(error)) = refresh {
        failure(out, &error.to_string())?;
    }
    Ok(())
}

/// The soft reply to a slash name no command answers to: the nearest few of the table's
/// names and of the catalog's custom commands, when some are near enough.
pub(crate) fn unknown(name: &str, table: &[(Command, &str, &str)], catalog: &Catalog) -> String {
    let mut names: Vec<String> = table.iter().map(|(_, name, _)| (*name).to_owned()).collect();
    names.extend(catalog.custom.iter().map(|custom| format!("/{}", custom.name)));
    crate::commands_catalog::unknown(name, &names)
}

pub(crate) fn load_skill_exact(tools: &crate::tools::Tools, skill: &crate::context::Skill) -> Option<String> {
    if skill.is_builtin() {
        return crate::context::load_skill(tools, &skill.dir).ok();
    }
    let path = Path::new(&skill.location);
    let file = if path.is_absolute() {
        crate::platform::open_absolute(path).ok()?
    } else {
        tools.open(&skill.location).ok()??
    };
    let (bytes, over) = crate::tools::read_up_to(&file, 1024 * 1024).ok()?;
    if over { return None; }
    String::from_utf8(bytes).ok()
}

/// `/reload`: rereads what the session caches, from the configuration directory for the
/// hooks, agents and models and from the project for the commands and skills. Nothing
/// replaces anything until every source was read: the models first, then the hooks and
/// agents, and the catalog last. A failing read is reported with the previous hooks,
/// agents and catalog all in place. The line reports real counts.
pub(crate) fn reload(chat: &mut crate::Chat, catalog: &mut Catalog) -> Result<String> {
    let models = crate::profiles::choices()?.len();
    let agents =
        crate::commands::reload(chat, crate::hooks::path().ok().as_deref(), crate::agents::global_dir().ok().as_deref())?;
    *catalog = Catalog::load(&chat.settings.root, chat.settings.tools.as_ref());
    Ok(reloaded(models, catalog.skills.len(), agents, catalog.custom.len()))
}

impl SessionPeer {
    pub(crate) fn set_effort(&self, effort: crate::Effort) {
        if let Self::Attached { client, .. } = self {
            client.set_effort(effort);
        }
    }

    pub(crate) fn report_error(&self, out: &mut Screen<impl Write>, text: String) -> io::Result<()> {
        if let Self::Host { broker, .. } = self {
            broker.publish(crate::broker::WireEvent::Error { text: text.clone() });
        }
        failure(out, &text)
    }

    pub(crate) fn finish_turn(&mut self, state: &mut State, mut history: Vec<crate::engine::Snapshot>) {
        if let Self::Host { broker, pending_approval_id, pending_question_id } = self {
            *pending_approval_id = None;
            *pending_question_id = None;
            broker.publish(crate::broker::WireEvent::TurnDone);
        }
        history.retain(|agent| agent.status != "running");
        state.board = board::Board::default();
        state.board.update(history);
        state.status.clear();
        state.turn_active = false;
        state.task_steps.clear();
        state.checklist.clear();
        state.activity.clear_tools();
        state.clear_approval();
        state.clear_question();
    }

    pub(crate) fn session_id(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Host { broker, .. } => Some(broker.session_id()),
            Self::Attached { client, .. } => Some(client.session_id()),
        }
    }

    pub(crate) fn is_attached(&self) -> bool { matches!(self, Self::Attached { .. }) }

    pub(crate) fn remote_busy(&self) -> bool { matches!(self, Self::Attached { remote_busy: true, .. }) }
}

pub(crate) fn admit_remote_steer(
    running: Option<&Running>,
    turn_id: &str,
    prompt: String,
    source: Option<lyon_contracts::steering::SteeringSource>,
    priority: Option<lyon_contracts::steering::SteeringPriority>,
    mode: Option<lyon_contracts::steering::DeliveryMode>,
    responder: &crate::broker::SteerResponder,
) -> Option<lyon_contracts::steering::SteerHttpResponse> {
    responder.admit_and_respond(|| {
        let explicit_turn = turn_id != "active";
        let Some(active) = running else {
            if explicit_turn {
                return lyon_contracts::steering::SteerHttpResponse {
                    status: 409,
                    accepted: false,
                    item_id: None,
                    queue_depth: None,
                    fallback: None,
                    error: Some(format!("turn {turn_id} is not active or has already finished")),
                };
            }
            return lyon_contracts::steering::SteerHttpResponse {
                status: 410,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: Some("queue_next_turn".to_owned()),
                error: Some("no active turn".to_owned()),
            };
        };
        if explicit_turn && active.turn_id != turn_id {
            return lyon_contracts::steering::SteerHttpResponse {
                status: 409,
                accepted: false,
                item_id: None,
                queue_depth: Some(active.job.steering().counts().0 as u32),
                fallback: None,
                error: Some(format!(
                    "turn_id mismatch: active={} requested={turn_id}",
                    active.turn_id
                )),
            };
        }
        if active.task.is_finished() || active.job.steering().is_closed() {
            if explicit_turn {
                return lyon_contracts::steering::SteerHttpResponse {
                    status: 409,
                    accepted: false,
                    item_id: None,
                    queue_depth: None,
                    fallback: None,
                    error: Some(format!("turn {turn_id} has already finished")),
                };
            }
            return lyon_contracts::steering::SteerHttpResponse {
                status: 410,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: Some("queue_next_turn".to_owned()),
                error: Some(crate::engine::steering::STEER_CLOSED_ERR.to_owned()),
            };
        }
        if let Some(m) = mode {
            active
                .job
                .set_steer_mode(crate::engine::DeliveryMode::from_contract(m));
        }
        let src = source
            .map(crate::engine::SteeringSource::from_contract)
            .unwrap_or(crate::engine::SteeringSource::Broker);
        let prio = priority
            .map(crate::engine::SteeringPriority::from_contract)
            .unwrap_or(crate::engine::SteeringPriority::UserSteer);
        match active.job.steering().push_with_priority(prompt, prio, src) {
            Ok(item) => {
                let pending = active.job.steering().counts().0;
                lyon_contracts::steering::SteerHttpResponse {
                    status: 200,
                    accepted: true,
                    item_id: Some(item.id),
                    queue_depth: Some(pending as u32),
                    fallback: None,
                    error: None,
                }
            }
            Err(err) if err == crate::engine::steering::STEER_CLOSED_ERR => {
                if explicit_turn {
                    lyon_contracts::steering::SteerHttpResponse {
                        status: 409,
                        accepted: false,
                        item_id: None,
                        queue_depth: None,
                        fallback: None,
                        error: Some(format!("turn {turn_id} has already finished")),
                    }
                } else {
                    lyon_contracts::steering::SteerHttpResponse {
                        status: 410,
                        accepted: false,
                        item_id: None,
                        queue_depth: None,
                        fallback: Some("queue_next_turn".to_owned()),
                        error: Some(err.to_owned()),
                    }
                }
            }
            Err(err) => {
                let pending = active.job.steering().counts().0;
                lyon_contracts::steering::SteerHttpResponse {
                    status: 409,
                    accepted: false,
                    item_id: None,
                    queue_depth: Some(pending as u32),
                    fallback: None,
                    error: Some(err.to_owned()),
                }
            }
        }
    })
}

/// `/copy [N]`: no argument selects the latest reply; `N` counts back from it.
pub(crate) fn copy_index(argument: &str) -> Result<usize> {
    match argument.trim() {
        "" => Ok(1),
        text => text
            .parse::<usize>()
            .ok()
            .filter(|n| *n >= 1 && text.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| crate::t!("用法：/copy [last|code|thinking|all|N|file [N]]").into()),
    }
}

pub(crate) fn nth_reply(messages: &[serde_json::Value], n: usize) -> Option<&str> {
    messages[nth_final(messages, n)?]["content"].as_str()
}

pub(crate) fn copy_mode(arg: &str) -> &'static str {
    match arg.trim() {
        "" | "on" | "off" | "classic" | "clean" | "status" => crate::t!("完整复制排版：开"),
        _ => crate::t!("用法：/copy-mode [on|off|status]"),
    }
}

pub(crate) fn copy_to<W: Write>(writer: &mut W, text: &str, mode: &str, local: bool, osc: bool,
    native: impl FnOnce(&str) -> bool) -> Result<&'static str> {
    if matches!(mode, "auto" | "native") && local && native(text) {
        return Ok(crate::t!("已复制到系统剪贴板。"));
    }
    if matches!(mode, "auto" | "osc52") && osc {
        if text.len() > 74_000 { return Err(crate::t!("回复超过终端复制上限，可用 /copy file 保存完整回复。").into()); }
        execute!(writer, crossterm::clipboard::CopyToClipboard::to_clipboard_from(text))
            .map_err(|_| crate::t!("复制失败，可用 /copy file 保存完整回复。"))?;
        return Ok(crate::t!("已向终端发送复制请求。"));
    }
    Err(crate::t!("系统剪贴板不可用，可用 /copy file 保存完整回复。").into())
}

pub(crate) fn clipboard(out: &mut Screen<impl Write>, text: &str) -> Result<&'static str> {
    use std::io::IsTerminal;
    let mode = std::env::var("LYON_CLIPBOARD").unwrap_or_else(|_| "auto".into());
    // SSH is what keeps a local clipboard program out (it would write to the remote
    // display); a multiplexer such as tmux forwards OSC 52 to the outer terminal itself.
    let local = ["SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY"].iter().all(|k| std::env::var_os(k).is_none());
    let osc = io::stdout().is_terminal();
    let desktop = cfg!(any(windows, target_os = "macos"))
        || std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    let native_first = desktop || mode == "native";
    let result = copy_to(&mut out.writer, text, &mode, local && native_first, osc, copy_reply);
    if result.is_err() && mode == "auto" && local && !native_first && copy_reply(text) {
        return Ok(crate::t!("已复制到系统剪贴板。"));
    }
    result
}

pub(crate) fn help_lines(state: &State, query: &str) -> Vec<String> {
    let query = query.trim();
    let table = state.commands();
    let matches: Vec<&(Command, &str, &str)> = if query.is_empty() {
        if state.snapshot { table.iter().collect() } else { table[..DEFAULT_HELP_COUNT].iter().collect() }
    } else {
        let lower = query.to_lowercase();
        table
            .iter()
            .filter(|(_, name, description)| {
                name.to_lowercase().contains(&lower)
                    || subsequence_score(&lower, name).is_some()
                    || command_description(name, description).to_lowercase().contains(&lower)
            })
            .collect()
    };
    let mut lines: Vec<String> =
        matches.iter().map(|(_, name, description)| format!("{name}  {}", command_description(name, description))).collect();
    if query.is_empty() && !state.snapshot && table.len() > DEFAULT_HELP_COUNT {
        let hidden = table.len() - DEFAULT_HELP_COUNT;
        lines.push(crate::t!("另有 {} 条命令未列出；输入 /help 关键词 筛选，/help / 列出全部。", hidden));
    }
    if lines.is_empty() { lines.push(crate::t!("没有匹配“{query}”的命令。", query = query)); }
    lines
}

/// The tabbed `/help` panel; the commands tab is the full listing and the
/// shortcuts tab is the `?` cheat sheet.
pub(crate) fn help_picker(state: &State, chat: Option<&crate::Chat>) -> Picker {
    Picker::help(state.help_tab, help_general(chat), help_lines(state, "/"), cheat_sheet())
}

/// Opens `/help` where it was last closed: the remembered tab and row.
pub(crate) fn open_help(state: &mut State, chat: Option<&crate::Chat>) {
    let picker = help_picker(state, chat);
    let row = state.help_row;
    open_picker(state, picker);
    state.selected = row;
}

pub(crate) fn open_picker(state: &mut State, picker: Picker) {
    state.selected = picker.items.iter().position(|item| item.note == crate::t!("当前")).unwrap_or(0);
    state.picker = Some(picker);
}

/// `/language [code]`: no code opens the 12-language picker, a code switches at once
/// and persists the choice under `<config_root>/language`.
pub(crate) fn language_command(out: &mut Screen<impl Write>, state: &mut State, argument: &str, color: bool) -> Result<()> {
    language_command_with(out, state, argument, color, |lang| {
        crate::i18n::set(lang);
        crate::i18n::save(lang)
    })
}

/// The clean page a session switch leaves: no scroll, no checklist, nothing held and no
/// stale status or agent rows. In the alternate screen the transcript starts over on a
/// banner drawn for the page at the current width, so nothing of the previous session
/// stays above it; inline and plain modes keep the scrollback the terminal owns.
pub(crate) fn reset_session_page(
    out: &mut Screen<impl Write>,
    state: &mut State,
    chat: &crate::Chat,
) -> io::Result<()> {
    state.scroll = None;
    state.checklist.clear();
    state.task_steps.clear();
    state.turn_active = false;
    state.status.clear();
    state.running_agent_titles.clear();
    state.board = board::Board::default();
    state.activity.clear_all();
    state.agent_counts = (0, 0);
    out.held = false;
    if out.color {
        out.forget();
        if out.inline && !out.pinned_dock {
            out.inline_row = 0;
            out.inline_drawn = false;
            out.inline_up = 0;
            out.inline_row_widths.clear();
            out.inline_cursor_col = 0;
            out.inline_footer = None;
            out.inline_midline = false;
            execute!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
            brand(out, state, Some(chat))?;
        } else {
            write!(out, "\x1b[r")?;
            execute!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
            set_scroll_bottom(out, out.rows.saturating_sub(FOOTER))?;
            queue!(out, cursor::SavePosition)?;
            brand(out, state, Some(chat))?;
        }
    }
    Ok(())
}

pub(crate) fn theme_command(out: &mut Screen<impl Write>, state: &mut State, argument: &str) -> Result<()> {
    if argument.is_empty() && out.color && !state.snapshot {
        let current = state.theme.name();
        open_picker(
            state,
            Picker::setting("/themes", crate::t!("终端主题"), &["default", "ocean", "mono", "edge", "sigil"], current),
        );
        return Ok(());
    }
    match Theme::parse(argument) {
        Some(theme) => {
            state.theme = theme;
            line(out, &crate::t!("已切换主题 {}，提示符和菜单高亮随之变化。", theme.name()))?;
        }
        None if argument.trim().is_empty() => line(
            out,
            &crate::t!(
                "当前主题 {}。可选：edge · sigil · default（蓝）· ocean（海蓝）· mono（单色）。用法：/themes 名称",
                state.theme.name()
            ),
        )?,
        None => {
            let argument = safe(argument.trim());
            return Err(crate::t!("未知主题 {}；可选 edge · sigil · default · ocean · mono", argument).into());
        }
    }
    Ok(())
}

pub(crate) fn profile_picker(
    choices: Vec<crate::profiles::ModelChoice>,
    current_profile: Option<&str>,
    current_model: Option<&str>,
) -> Picker {
    let hosts: std::collections::BTreeSet<&str> =
        choices.iter().map(|row| row.host.as_str()).filter(|h| !h.is_empty()).collect();
    let subtitle = if hosts.len() == 1 { hosts.into_iter().next().unwrap_or_default().to_owned() } else { String::new() };
    let mut current_found = false;
    let mut items = Vec::with_capacity(choices.len() + 1);
    let mut seen = std::collections::HashSet::new();
    for row in choices {
        if !seen.insert((row.profile.clone(), row.model.clone())) { continue; }
        // Bind a provider explicitly so a later refresh cannot reinterpret the key as an ID.
        let key = if row.key.contains('/') { format!("@{}/{}", row.profile, row.model) } else { row.key };
        let is_current = current_profile == Some(&row.profile) && current_model.is_none_or(|m| m == row.model);
        if is_current { current_found = true; }
        let label = if !row.display.is_empty() {
            row.display
        } else {
            key.split_once('/').map(|(_, model_id)| model_id.to_owned()).unwrap_or_else(|| key.clone())
        };
        let note =
            if is_current { crate::t!("[当前] {detail}", detail = row.detail).trim_end().to_owned() } else { row.detail };
        let search =
            format!("{} {} {} {}", row.profile, row.model, row.host, if row.default { "[默认] default" } else { "" });
        items.push(Choice { key, label, note, search });
    }
    if !current_found && let (Some(profile), Some(model)) = (current_profile, current_model) {
        let key = format!("@{profile}/{model}");
        let note = crate::t!("[当前] {detail}", detail = "").trim_end().to_owned();
        items.push(Choice { key, label: model.to_owned(), note, search: format!("{profile} {model}") });
    }
    Picker { kind: Pick::Profile, query: String::new(), subtitle, items }
}

impl LoadingThrottle {
    pub(crate) fn should_redraw(&mut self, loading: bool, now: std::time::Instant) -> bool {
        if !loading {
            self.last = None;
            return false;
        }
        self.last.is_none_or(|prev| now.saturating_duration_since(prev) >= LOADING_REDRAW_INTERVAL)
    }

    pub(crate) fn mark_drawn(&mut self, loading: bool, now: std::time::Instant) {
        if loading {
            self.last = Some(now);
        } else { self.last = None; }
    }
}

pub(crate) fn start_update(out: &mut Screen<impl Write>, state: &mut State, arg: &str, rt: &tokio::runtime::Handle) -> Result<()> {
    if matches!(state.update, StartupUpdate::Installing(_)) {
        line(out, crate::t!("正在下载并校验更新…"))?;
    } else if arg.is_empty() {
        line(out, crate::t!("正在下载并校验更新…"))?;
        state.update = StartupUpdate::Installing(rt.spawn(crate::update::install_latest()));
    } else if arg == "check" {
        line(out, crate::t!("正在检查更新…"))?;
        if !matches!(state.update, StartupUpdate::ManualChecking(_)) {
            state.update = StartupUpdate::ManualChecking(rt.spawn(manual_update_check()));
        }
    } else { return Err(crate::t!("用法：/update 或 /update check").into()); }
    Ok(())
}

/// Connects `model`, remembers it for its profile and shows the notice. While a turn is
/// running, the new model is handed off to apply at the next request boundary rather
/// than splitting an in-flight response.
pub(crate) fn connect_and_remember(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    model: crate::model::Model,
    running: bool,
) -> Result<()> {
    let remembered = model.profile.as_deref().map(|profile| (profile.to_owned(), model.name.clone()));
    let message = crate::connect(chat, model)?;
    if let Some((profile, name)) = remembered
        && let Err(error) = crate::profiles::remember_last(&profile, &name)
    {
        failure(out, &crate::t!("未能保存默认模型记录：{error}", error = error))?;
    }
    let selected = crate::active_model_label(chat);
    if selected == chat.engine.model().name {
        line(out, &message)?;
    } else {
        line(out, &crate::t!("已选择 {}，下次发送时使用。", selected))?;
    }
    if running { line(out, crate::t!("已切换模型。新模型将在当前请求结束后的下一个请求边界生效，当前请求不会中途截断。按 Ctrl+C 可取消当前任务。"))?; }
    Ok(())
}

/// Applies a finished MCP listing; a configuration that cannot be read stays
/// in the panel as its `Failed` view rather than a transcript line.
pub(crate) fn harvest_mcp(state: &mut State) -> bool {
    state.mcp.as_mut().is_some_and(|panel| panel.poll(&mut state.selected))
}

pub(crate) fn update_result(out: &mut Screen<impl Write>, result: Result<String>) -> io::Result<()> {
    match result {
        Ok(message) => line(out, &message),
        Err(error) => failure(out, &crate::t!("更新失败：{error}", error = error)),
    }
}

pub(crate) fn line(out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
    if let Some(message) = text.strip_prefix('✗') { return failure(out, message.trim_start()); }
    transcript(out, &styled(&format!("· {}", safe(text)), "2", out.color))
}

/// The interface-language wording of a model-layer failure. The model layer reports fixed
/// English reasons that its tests and the retry classification match on, so they are
/// worded here, at the screen; an HTTP status keeps its detail after the category, and
/// anything unrecognized is shown as it came.
pub(crate) fn model_reason(text: &str) -> String {
    const INCOMPLETE: &str = "模型输出不完整：连接在结束前中断";
    const CORRUPT: &str = "模型返回的数据损坏或格式无法识别";
    const BLOCKED: &str = "供应商拒绝了本次请求";
    let category = match text {
        "truncated model stream"
        | "model response incomplete or rejected"
        | "empty model response"
        | "model response interrupted"
        | "model stream ended without a terminal record" => INCOMPLETE,
        "invalid native history" => "原生历史记录与当前供应商不匹配，已忽略",
        "max_tokens must exceed the thinking budget" => "max_tokens 必须大于思考预算",
        "invalid image input" | "invalid image data" | "unsupported user input" => {
            "图片无效或格式不支持"
        }
        _ if text.starts_with("invalid tool ") => "工具定义或调用参数无效",
        _ if text.starts_with("model stream error")
            || text.starts_with("model response blocked (")
            || text.starts_with("model response stopped (") =>
        {
            BLOCKED
        }
        _ if text.starts_with("invalid model stream") || text.starts_with("model stream ") => {
            CORRUPT
        }
        _ if text.starts_with("model HTTP 429") || text.starts_with("model HTTP 5") => {
            "供应商暂时不可用或已限流"
        }
        _ if text.starts_with("model HTTP 4") => BLOCKED,
        _ => return text.to_owned(),
    };
    if text.starts_with("model HTTP ") {
        format!("{} · {text}", crate::i18n::text(category))
    } else { crate::i18n::text(category).to_owned() }
}

pub(crate) fn disable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    mouse_capture_transition(&MOUSE_CAPTURE_ACTIVE, false, || execute!(out, DisableMouseCapture))
}

pub(crate) fn queue_disable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    mouse_capture_transition(&MOUSE_CAPTURE_ACTIVE, false, || queue!(out, DisableMouseCapture))
}

#[allow(dead_code)]
pub(crate) fn frame_budget_p95_ms() -> f64 {
    FRAME_BUDGET
        .get_or_init(|| std::sync::Mutex::new(lyon_tui::FrameBudgetTracker::with_capacity(128)))
        .lock()
        .map(|t| t.p95_us() as f64 / 1000.0)
        .unwrap_or(0.0)
}

/// A changed grid, from a resize event or the size poll that catches a font zoom without
/// one: the alternate screen is repainted from the cached transcript at the new width,
/// the banner drawn again to fit; the inline frame is re-anchored by the same repaint;
/// a plain draft that wrapped is erased so it wraps anew at the new edge.
pub(crate) fn resized(out: &mut Screen<impl Write>, state: &mut State, cols: u16, rows: u16, color: bool) -> io::Result<()> {
    let width = usize::from(cols.max(1));
    out.rows = rows.max(1);
    if color && !out.inline && (state.scroll.is_some() || state.selection.is_some()) {
        let scroll = state.scroll;
        let mut anchor = scroll.and_then(|top| state.scroll_anchor
            .or_else(|| viewport_top_anchor(out, top.saturating_sub(out.evicted_rows))));
        let old_banner = out.banner.as_ref().map(|m| (m.start, m.lines));
        out.reflow_banner(width);
        if let Some((start, old_lines)) = old_banner {
            let new_lines = out.banner.as_ref().map_or(old_lines, |m| m.lines);
            if new_lines != old_lines {
                let rebase = |a: &mut TextAnchor| {
                    let end = start.saturating_add(old_lines);
                    if a.line_abs >= end {
                        a.line_abs = a.line_abs.saturating_sub(old_lines).saturating_add(new_lines);
                    } else if a.line_abs > start {
                        a.line_abs = start;
                        a.byte = 0;
                    }
                };
                if let Some(a) = anchor.as_mut() { rebase(a); }
                if let Some(sel) = state.selection.as_mut() {
                    rebase(&mut sel.start);
                    rebase(&mut sel.end);
                }
            }
        }
        out.width = width;
        out.evicted_rows = 0;
        out.dirty = false;
        let avail = usize::from(rows.saturating_sub(FOOTER));
        if scroll.is_some() {
            let new_top = anchor.and_then(|a| anchor_to_row(out, a)).unwrap_or(0);
            if let Some(next) = scrolled(transcript_rows(out), avail, Some(new_top), 0) {
                state.scroll = Some(next);
                state.scroll_anchor = viewport_top_anchor(out, next);
                out.held = true;
                set_scroll_bottom(&mut out.writer, rows.saturating_sub(FOOTER))?;
                return draw_scroll_with_selection(out, next, rows, state.selection);
            }
        }
        state.selection = state.selection.filter(|s| s.start != s.end && selection_valid(out, *s));
        if let Some(selection) = state.selection {
            state.scroll = None;
            state.scroll_anchor = None;
            out.held = false;
            if avail > 0 {
                let top = transcript_rows(out).saturating_sub(avail);
                set_scroll_bottom(&mut out.writer, rows.saturating_sub(FOOTER))?;
                draw_scroll_with_selection(out, top, rows, Some(selection))?;
                if !out.color { return plain_input(out, state); }
                draw_title(out, state)?;
                return draw_input_at(out, state, cols.max(1), rows.max(1));
            }
        }
    }
    state.scroll = None;
    state.scroll_anchor = None;
    state.selection = None;
    out.hide_gutter = true;
    if color {
        out.held = false;
        if (out.inline && out.inline_drawn) || out.pinned_dock {
            write!(out, "\x1b[?2026h")?;
            repaint_at(out, state, cols.max(1), rows.max(1))?;
            write!(out, "\x1b[?2026l")?;
            return out.flush();
        }
        return repaint_at(out, state, cols.max(1), rows.max(1));
    }
    // plain_draft counts display cells; a full last row is not another wrap.
    let wrapped = out.plain_draft.saturating_sub(1) / width;
    if width < out.width && wrapped > 0 {
        queue!(out, cursor::MoveToColumn(0), Clear(ClearType::CurrentLine))?;
        for _ in 0..wrapped.min(usize::from(rows.saturating_sub(1))) {
            queue!(out, cursor::MoveUp(1), cursor::MoveToColumn(0), Clear(ClearType::CurrentLine))?;
        }
        out.plain_draft = 0;
    } else { out.restore()?; }
    out.width = width;
    Ok(())
}

/// Emits an OSC 0 title when `/title` is on and the status bar text has changed.
/// The sequence bypasses `Screen::append` so it moves no cursor and wraps no row.
pub(crate) fn draw_title(out: &mut impl Write, state: &mut State) -> io::Result<()> {
    if !state.title { return Ok(()); }
    let status = if state.status.is_empty() { &state.idle } else { &state.status };
    let full = title_text(status);
    let full = match state.activity.subagent_summary_badge() {
        Some(badge) if !full.contains(&badge) => format!("{full} · {badge}"),
        _ => full,
    };
    let text = clip(&full, 200);
    if text != state.title_text {
        write!(out, "\x1b]0;{text}\x07")?;
        state.title_text = text.to_owned();
    }
    Ok(())
}

pub(crate) fn status_line(label: &str, right: &str, width: usize) -> String {
    let right = clip(right, width);
    if right.is_empty() { return clip(label, width).trim_end().to_owned(); }
    let space = width.saturating_sub(right.width());
    let left = clip(label, space.saturating_sub(1));
    format!("{left}{}{right}", " ".repeat(space.saturating_sub(left.width())))
}

pub(crate) fn approval_head(tool: &str, summary: &str) -> String {
    let one_line = |text: &str| safe(text).split_whitespace().collect::<Vec<_>>().join(" ");
    let tool = one_line(tool);
    let summary = safe(summary).replace(['\n', '\t'], " ");
    crate::t!("需要授权：{} ({})", tool, summary)
}

pub(crate) fn approval_decisions(once_only: bool, rule: Option<&str>, sandbox_choice: SandboxChoice) -> Vec<crate::engine::Decision> {
    use crate::engine::Decision::*;
    if let SandboxChoice::Required { allow_session } = sandbox_choice {
        let mut rows = vec![UnsandboxedOnce];
        if allow_session { rows.push(UnsandboxedSession); }
        rows.push(Deny);
        return rows;
    }
    let mut rows = vec![Once, Session, Deny];
    if once_only {
        rows.remove(1);
    } else if rule.is_some() { rows.push(Always); }
    if sandbox_choice == SandboxChoice::Optional { rows.push(UnsandboxedOnce); }
    rows
}

/// Lays out a list prompt: `page` is clamped to the header's last page. With
/// `paging` off (the question's input mode) the status row keeps the text being
/// typed and the hint carries no paging suffix.
pub(crate) fn list_view(
    header: &str,
    page: &mut usize,
    selected: usize,
    hint: &str,
    status: String,
    width: usize,
    paging: bool,
) -> ListView {
    let pages = cells(header, width);
    *page = (*page).min(pages.len().saturating_sub(1));
    let paged = paging && pages.len() > 1;
    ListView {
        actions: vec![],
        selected,
        page: pages.get(*page).cloned().unwrap_or_default(),
        hint: if paged { format!("{hint}{}", crate::i18n::text(APPROVAL_PAGES)) } else { hint.to_owned() },
        status: if paged { format!("PgUp/PgDn {}/{}", *page + 1, pages.len()) } else { status },
        pinned_status: !paging,
    }
}

/// One option of the question as a row label: its number, which is also its
/// shortcut, with its box in multi mode.
pub(crate) fn question_option(multi: bool, number: usize, option: &str, checked: bool) -> String {
    if multi { question_box(checked, &format!("{number}. {option}")) } else { format!("{number}. {option}") }
}

/// The plain transcript cannot redraw the question, so the row the highlight moved
/// to or a toggle changed is printed instead, like a custom answer submitted to a
/// multi question, and the hint of the mode entered: the input, or the list again
/// once the input is left. `key` is the key that was pressed: only Enter submits the
/// text, Esc discards it.
pub(crate) fn question_plain_note(
    out: &mut Screen<impl Write>,
    state: &State,
    selected_before: usize,
    rows_before: &[(String, String)],
    input_before: Option<&str>,
    key: KeyCode,
) -> io::Result<()> {
    out.restore()?;
    let Some(question) = &state.question else {
        return Ok(());
    };
    let list_hint = question_hint(question.multi, question.options.len(), false);
    match (state.question_input.as_deref(), input_before) {
        (Some(_), None) => transcript(out, crate::i18n::text(QUESTION_HINT_INPUT)),
        // Typing: `plain_input` echoes the text in place of the prompt.
        (Some(_), Some(_)) => Ok(()),
        (None, None) => {
            let rows = state.question_rows();
            let moved = state.question_selected != selected_before || rows != rows_before;
            if !moved { return Ok(()); }
            let row = &rows[state.question_selected.min(rows.len() - 1)].0;
            transcript(out, &format!("> {row}"))
        }
        // A single question's custom answer is the answer, noted with the transcript line.
        (None, Some(_)) if !question.multi => Ok(()),
        // Submitted to a multi question: the answer, then the hint of the list.
        (None, Some(text)) if key == KeyCode::Enter && !text.trim().is_empty() => {
            transcript(out, &format!("> {}", text.trim()))?;
            transcript(out, &list_hint)
        }
        (None, Some(_)) => transcript(out, &list_hint),
    }
}

pub(crate) fn page_rows() -> usize {
    usize::from(terminal::size().map_or(24, |(_, rows)| rows).saturating_sub(FOOTER + 1).max(1))
}

pub(crate) fn transcript_rows(out: &Screen<impl Write>) -> usize {
    let total: usize = (0..out.lines.len()).map(|i| out.row_count(i)).sum();
    total + usize::from(out.lines.back().is_none_or(|line| line.ends_with('\n')))
}

pub(crate) fn scrolled(total: usize, avail: usize, current: Option<usize>, rows: i32) -> Option<usize> {
    let max_top = total.saturating_sub(avail.max(1));
    let top = current.unwrap_or(max_top).min(max_top);
    let next = if rows < 0 {
        top.saturating_sub(rows.unsigned_abs() as usize)
    } else {
        top.saturating_add(rows as usize).min(max_top)
    };
    (next < max_top).then_some(next)
}

pub(crate) fn scroll_line<'a>(line: &'a str, count: usize, hide_gutter: bool) -> ScrollLine<'a> {
    let plain = plain_line(line);
    let gutter = if hide_gutter && count == 1 && line.starts_with(crate::render::PROSE_GUTTER) {
        plain_line(crate::render::PROSE_GUTTER).len().min(plain.len())
    } else {
        0
    };
    ScrollLine { plain, gutter }
}

pub(crate) fn screen_pos_to_anchor<W: Write>(out: &Screen<W>, top: usize, col: u16, row: u16) -> Option<TextAnchor> {
    let target = top.saturating_add(usize::from(row));
    let mut cur = 0usize;
    for (i, line) in out.lines.iter().enumerate() {
        let count = out.row_count(i);
        let rows = count.max(1);
        if target < cur + rows {
            let view = scroll_line(line, count, out.hides_gutter());
            let subrow = target - cur;
            let byte = plain_byte_at_visual_col(view.display(), out.width, subrow, usize::from(col)) + view.gutter;
            return Some(TextAnchor { line_abs: out.base + i, byte });
        }
        cur += rows;
    }
    out.lines
        .back()
        .map(|last| TextAnchor { line_abs: out.base + out.lines.len().saturating_sub(1), byte: plain_line(last).len() })
}

/// Extracts selected plain text across logical lines, automatically restoring
/// soft-wrapped lines (joining only actual logical newlines).
pub(crate) fn extract_selection_text<W: Write>(out: &Screen<W>, sel: Selection) -> String {
    let (start, end) = if sel.start <= sel.end { (sel.start, sel.end) } else { (sel.end, sel.start) };
    if start == end || out.lines.is_empty() { return String::new(); }
    let first_abs = start.line_abs.max(out.base);
    let last_abs = end.line_abs.min(out.base + out.lines.len().saturating_sub(1));
    if first_abs > last_abs { return String::new(); }
    let mut parts = Vec::with_capacity(last_abs - first_abs + 1);
    for abs in first_abs..=last_abs {
        let idx = abs - out.base;
        let view = scroll_line(&out.lines[idx], out.row_count(idx), out.hides_gutter());
        let plain = view.display();
        let lo = if abs == start.line_abs {
            floor_grapheme_boundary(plain, start.byte.saturating_sub(view.gutter))
        } else {
            0
        };
        let hi = if abs == end.line_abs {
            floor_grapheme_boundary(plain, end.byte.saturating_sub(view.gutter))
        } else {
            plain.len()
        };
        if lo <= hi { parts.push(plain[lo..hi].to_owned()); }
    }
    parts.join("\n")
}

pub(crate) fn begin_mouse_selection(
    out: &mut Screen<impl Write>,
    state: &mut State,
    rows: u16,
    column: u16,
    row: u16,
) -> io::Result<bool> {
    let avail = usize::from(rows.saturating_sub(FOOTER));
    if usize::from(row) >= avail { return Ok(false); }
    let top = state.scroll.unwrap_or_else(|| transcript_rows(out).saturating_sub(avail));
    let hide_gutter = out.hides_gutter();
    let Some(anchor) = screen_pos_to_anchor(out, top, column, row) else { return Ok(false); };
    state.selection = Some(Selection { start: anchor, end: anchor, dragging: true });
    state.scroll = Some(top);
    state.scroll_anchor = viewport_top_anchor(out, top);
    out.hide_gutter = hide_gutter;
    out.held = true;
    draw_scroll_with_selection(out, top, rows, state.selection)?;
    Ok(true)
}
