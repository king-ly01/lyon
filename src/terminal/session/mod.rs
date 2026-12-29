use super::*;

mod part2;
#[allow(unused_imports)]
pub(crate) use part2::*;

pub(crate) fn command_description(name: &str, original: &'static str) -> &'static str {
    use rule_book::local;
    match name {
        "/permissions" => local("审批下一条工具调用 once · mode autosafe · global on/off/status", "Prompt next tool call: once · mode autosafe · global on/off/status"),
        "/settings" => local("查看当前模型和生效权限", "Show current model and effective permissions"),
        "/cost" => local("查看用量统计，不计算金额", "Show usage statistics, not a billing estimate"),
        "/read" => local("本地预览文件：/read 路径", "Preview a local file: /read PATH"),
        "/workflow" => local("工作流：list · run 文件 · resume · approve", "Workflows: list · run FILE · resume · approve"),
        "/plugins" => local("插件与扩展中心：search · info · list · install · update · remove · verify · reload", "Plugins & Extensions: search · info · list · install · update · remove · verify · reload"),
        "/plugin" => local("插件与扩展中心（/plugins 别名）", "Plugins & Extensions (alias of /plugins)"),
        _ => crate::i18n::text(original),
    }
}

pub(crate) fn cheat_sheet() -> Vec<String> {
    std::iter::once(crate::t!("快捷键").to_owned())
        .chain(CHEAT_SHEET.iter().map(|(keys, text)| format!("{keys}  {}", crate::i18n::text(text))))
        .collect()
}

#[cfg(windows)]
pub(crate) fn copy_reply(text: &str) -> bool {
    let Some(root) = std::env::var_os("SystemRoot") else { return false };
    let exe = std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let Some(path) = exe.to_str().filter(|_| exe.is_absolute()) else { return false };
    let script = "$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.Windows.Forms; $r=[IO.StreamReader]::new([Console]::OpenStandardInput(),[Text.UTF8Encoding]::new($false,$true)); $s=$r.ReadToEnd(); [Windows.Forms.Clipboard]::SetText($s); if ([Windows.Forms.Clipboard]::GetText() -cne $s) {exit 1}";
    matches!(copy_with(&[path, "-NoProfile", "-NonInteractive", "-STA", "-Command", script], text), Clip::Exited(true))
}

#[cfg(unix)]
pub(crate) fn copy_reply(text: &str) -> bool { local_copy(text, CLIPBOARD_PROGRAMS) }

/// The first whitespace-separated word of a line, and the rest of it trimmed.
pub(crate) fn split(text: &str) -> (&str, &str) {
    let text = text.trim();
    let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (name, argument.trim())
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn skill_ref(location: &str) -> String {
    format!("{SKILL_REF_PREFIX}{}", hex_encode(location.as_bytes()))
}

/// Optimal String Alignment (Damerau-Levenshtein) edit distance supporting substitutions,
/// insertions, deletions, and adjacent transpositions (e.g. `plub`->`plug`, `vioce`->`voice`).
pub(crate) fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (m, n) = (ac.len(), bc.len());
    if m == 0 { return n; }
    if n == 0 { return m; }
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate() { row[0] = i; }
    for (j, cell) in dp[0].iter_mut().enumerate() { *cell = j; }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(ac[i - 1] != bc[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && ac[i - 1] == bc[j - 2] && ac[i - 2] == bc[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[m][n]
}

pub(crate) fn pop_grapheme(text: &mut String) {
    if let Some((start, _)) = text.grapheme_indices(true).next_back() {
        text.truncate(start);
    }
}

/// Strips ANSI escape sequences, normalizes `\r\n` and standalone `\r` to `\n`,
/// and filters control characters. In `multiline` mode, `\n` and `\t` are preserved.
pub(crate) fn sanitize_paste(text: &str, multiline: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() { break; }
            match bytes[i] {
                // CSI sequence: ESC [ <params 0x30-0x3F>* <intermediates 0x20-0x2F>* <final 0x40-0x7E>
                b'[' => {
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) { i += 1; }
                    if i < bytes.len() { i += 1; }
                }
                // OSC sequence: ESC ] ... (BEL or ST)
                b']' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                // Escape with intermediates: ESC <0x20-0x2F>* then one final 0x30-0x7E,
                // as ESC ( B selects a character set. Only that final byte is taken, so
                // a cut-off sequence swallows neither the text nor the newline after it.
                0x20..=0x2f => {
                    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) { i += 1; }
                    if i < bytes.len() && (0x30..=0x7e).contains(&bytes[i]) { i += 1; }
                }
                // 2-byte escape sequence
                0x30..=0x7e => { i += 1; }
                _ => {}
            }
            continue;
        }
        if bytes[i] == b'\r' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'\n' { i += 1; }
            if multiline { out.push('\n'); }
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch == '\n' || ch == '\t' {
            if multiline { out.push(ch); }
        } else if !ch.is_control() { out.push(ch); }
    }
    out
}

pub(crate) fn headline(text: &str) -> String {
    let first = text.lines().next().unwrap_or_default().replace(['\t', '\r'], " ");
    let first = first.trim();
    let mut shown: String = first.chars().filter(|c| !c.is_control()).take(60).collect();
    if first.chars().count() > 60 { shown.push('…'); }
    shown
}

pub(crate) fn goal_prompt(task: &str) -> String {
    crate::t!(
        "【目标】{task}\n请把上述内容作为当前目标：先确认理解并拆解步骤，再逐步执行，最后汇报结果与未完成项。",
        task = task
    )
}

pub(crate) fn next_turn_id() -> String {
    static NEXT_TURN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!("turn_{}", NEXT_TURN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

impl Running {
    pub(crate) fn status_label(&self, queued: usize) -> String {
        let elapsed = self.started.elapsed();
        let steer_pending = self.job.steering().counts().0;
        if steer_pending > 0 {
            if crate::i18n::current() == crate::i18n::Lang::En {
                format!(
                    "{} {}s · {} · steer {} · queued {} · Ctrl+C cancel",
                    spinner(elapsed),
                    elapsed.as_secs(),
                    self.status,
                    steer_pending,
                    queued
                )
            } else {
                format!(
                    "{} {}s · {} · 转向 {} · 排队 {} · Ctrl+C 取消",
                    spinner(elapsed),
                    elapsed.as_secs(),
                    self.status,
                    steer_pending,
                    queued
                )
            }
        } else {
            crate::t!("{} {}s · {} · 排队 {} · Ctrl+C 取消", spinner(elapsed), elapsed.as_secs(), self.status, queued)
        }
    }
}

/// Park local work under its original session; only an active turn continues in the background.
#[allow(clippy::too_many_arguments)]
pub(crate) fn park_for_session_switch<W: Write>(
    out: &mut Screen<W>,
    chat: &crate::Chat,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<Option<String>> {
    if peer.remote_busy() {
        cancel_for_session_switch(out, chat, running, queue, reply, state, peer)?;
        return Ok(None);
    }
    if let Some(old_id) = chat.id.clone() && (running.is_some() || !queue.is_empty()) {
        reply.finish(out)?;
        state.status.clear();
        let pending_approval = state.clear_approval();
        let pending_question = state.clear_question();
        let old_queue = std::mem::take(queue);
        if let SessionPeer::Host { broker, pending_approval_id, pending_question_id } = peer {
            *pending_approval_id = None;
            *pending_question_id = None;
            broker.publish(crate::broker::WireEvent::TurnDone);
        }
        let short: String = old_id.chars().take(8).collect();
        let notice = if running.is_some() {
            format!("原会话 {short} 已转入后台继续执行（输入 /resume {short} 可随时切回）")
        } else {
            format!("原会话 {short} 保留 {} 项排队任务，输入 /resume {short} 继续", old_queue.len())
        };
        background_runs.insert(
            old_id,
            BackgroundRun { running: running.take(), queue: old_queue, pending_approval, pending_question, notified_wait: false },
        );
        return Ok(Some(notice));
    }
    if running.is_some() || !queue.is_empty() {
        cancel_for_session_switch(out, chat, running, queue, reply, state, peer)?;
    }
    Ok(None)
}

/// `/fork`: the committed snapshot of the current session is copied into a new one
/// first, so nothing is parked unless the fork exists; a running turn is then parked
/// under the session it belongs to, while that is still the current one, and the page
/// opens on the fork with its history replayed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fork_session<W: Write>(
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
    let source = chat.id.clone().ok_or_else(|| crate::t!("尚无当前会话"))?;
    check_queue_switch(chat, queue, peer)?;
    let forked = chat
        .runtime
        .block_on(chat.store.fork(&source, if argument.is_empty() { crate::t!("会话分支") } else { argument }))?;
    let replay = chat.runtime.block_on(chat.store.load(&forked))?;
    let parked = if running.is_some() || !queue.is_empty() || peer.remote_busy() {
        park_for_session_switch(out, chat, running, queue, background_runs, reply, state, peer)?
    } else {
        None
    };
    chat.switch_after_park(Some(forked.clone()), parked.is_some());
    reset_session_page(out, state, chat)?;
    show_messages(out, &replay)?;
    state.restore_checklist(chat, &replay);
    line(out, &crate::t!("已分叉会话：{new}", new = safe(&forked)))?;
    if let Some(notice) = parked { line(out, &notice)?; }
    Ok(())
}

pub(crate) fn get_or_create_session(chat: &mut crate::Chat, schedule: &mut BoundSchedule, text: &str) -> Result<String> {
    if let Some(id) = &chat.id { return Ok(id.clone()); }
    let id = chat.runtime.block_on(chat.store.create(&session_title(text)))?;
    // Only a first turn materializes an anonymous session; explicit switches never inherit timers.
    schedule.materialize(&ScheduleScope::of(chat), &id);
    chat.id = Some(id.clone());
    chat.start_wakeups();
    Ok(id)
}

/// Refreshes the session state that depends on workspace trust: the cached
/// custom-command/skill catalog and the selected agent definition.
pub(crate) fn refresh_trust_dependents(chat: &mut crate::Chat, state: &mut State) -> Result<()> {
    state.catalog = Catalog::load(&chat.settings.root, chat.settings.tools.as_ref());
    crate::commands::refresh_active_agent(chat)
}

pub(crate) fn apply_permissions_action<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    state: &mut State,
    permissions: crate::permissions::Permissions,
    notice: &str,
    session: bool,
) -> Result<()> {
    if let Some(id) = &chat.id { chat.engine.clear_grants(id); }
    chat.settings.session_policy = session;
    chat.preset = None;
    chat.settings.set_permissions(permissions);
    chat.engine = chat.engine.clone().options(&chat.settings);
    let refresh = refresh_trust_dependents(chat, state);
    state.status.clear();
    state.idle = crate::idle_label(Some(chat));
    line(out, notice)?;
    if let Err(error) = refresh {
        failure(out, &error.to_string())?;
    }
    Ok(())
}

/// The prompt `/skills` and `/<skill>` fill the draft with or send: the skill's name and
/// its file, then the arguments.
pub(crate) fn skill_prompt(name: &str, _path: &str, argument: &str) -> String {
    let arg = argument.trim();
    if arg.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {arg}")
    }
}

pub(crate) fn expand_skill_turn(chat: &crate::Chat, skill: &crate::context::Skill, argument: &str) -> String {
    let tools = chat
        .settings
        .tools
        .clone()
        .unwrap_or_else(|| crate::tools::Tools::new(&chat.settings.root, false, false).unwrap());
    let arg = argument.trim();
    let task_line = if arg.is_empty() {
        crate::t!("请直接按此技能规范协助处理当前工作区任务。").to_owned()
    } else {
        arg.to_owned()
    };
    match load_skill_exact(&tools, skill) {
        Some(body) => format!(
            "[Skill: {}]\n{}\n\n{}",
            skill.name,
            body.trim(),
            task_line
        ),
        None => format!("/{} {}", skill.name, task_line),
    }
}

pub(crate) fn cancel_turn(
    out: &mut Screen<impl Write>, chat: &crate::Chat, running: &mut Option<Running>,
    reply: &mut Reply, state: &mut State, peer: &mut SessionPeer, discard_tools: bool,
) -> Result<()> {
    if let SessionPeer::Attached { client, remote_busy: true, .. } = peer {
        client.cancel();
        return Ok(());
    }
    let Some(mut active) = running.take() else { return Ok(()) };
    if active.task.is_finished() || !active.job.try_cancel() {
        *running = Some(active);
        return Ok(());
    }
    to_bottom(out, state)?;
    close_menu(out, state)?;
    out.restore()?;
    // End the canceled turn's thought thread after its flush, so the next
    // turn opens a fresh header (same order as a completed turn).
    if discard_tools { attached_turn_done(out, reply)?; } else { reply.finish(out)?; }
    match chat.runtime.block_on(&mut active.task) {
        Ok(Err(error)) if error != "已取消" => peer.report_error(out, error)?,
        Err(e) if !e.is_cancelled() => peer.report_error(out, e.to_string())?,
        _ => {
            let msg = crate::t!("已取消当前任务。");
            if let SessionPeer::Host { broker, .. } = peer {
                broker.publish(crate::broker::WireEvent::Line { text: msg.to_owned() });
            }
            line(out, msg)?;
        }
    }
    peer.finish_turn(state, Vec::new());
    Ok(())
}

pub(crate) fn enqueue(
    out: &mut Screen<impl Write>,
    state: &mut State,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    peer: &mut SessionPeer,
    text: String,
) -> Result<()> {
    if let SessionPeer::Attached { client, .. } = peer {
        if !client.submit(text.clone()) {
            state.draft = text;
            state.cursor = state.draft.len();
            failure(out, crate::t!("宿主队列已满或连接已断开；输入已保留，请稍后重试。"))?;
        }
        return Ok(());
    }
    if queue.len() >= 8 {
        state.draft = text;
        state.cursor = state.draft.len();
        failure(out, crate::t!("队列已满（8）；输入已保留，请稍后发送。"))?;
        return Ok(());
    }
    let prompt_copy = text.clone();
    // The prompt row opens the task (seq 1) under the session's envelope; the job
    // that runs it continues the same envelope, so its first event is seq 2.
    let head = chat.open_turn(&prompt_copy);
    queue_job(out, chat, schedule, queue, text, |id, prompt| Job::Turn { id, prompt })?;
    sync_session_peer(peer, chat.id.as_deref(), &chat.runtime, out)?;
    if let SessionPeer::Host { broker, .. } = peer {
        if let Some(task_id) = head.task_id {
            broker.publish_stamped(crate::broker::WireEvent::Prompt { text: prompt_copy }, &task_id, head.task_seq);
        } else {
            broker.publish(crate::broker::WireEvent::Prompt { text: prompt_copy });
        }
    }
    Ok(())
}

pub(crate) fn promote_queued_to_steer(
    queue: &mut std::collections::VecDeque<Job>,
    index_1based: usize,
    steer_fn: impl FnOnce(String) -> std::result::Result<(), String>,
) -> std::result::Result<(usize, String), String> {
    if queue.is_empty() {
        return Err(crate::t!("队列为空，没有可提升的跟进任务。").to_owned());
    }
    if index_1based == 0 || index_1based > queue.len() {
        return Err(format!("排队编号超出范围（1..={}）。", queue.len()));
    }
    let idx = index_1based - 1;
    let prompt = queue[idx]
        .steerable_prompt()
        .ok_or_else(|| "该排队项不支持提升为转向（仅普通对话 / /plan / /swarm / /boost 可提升）。".to_owned())?;
    steer_fn(prompt.clone())?;
    queue.remove(idx);
    Ok((index_1based, prompt))
}

/// Preserves previously accepted mid-turn steers when a turn exits before consuming them.
/// Inserts them ahead of later outer follow-ups in priority/FIFO order without ever
/// dropping or truncating existing queued items, even when `queue.len() >= 8`.
pub(crate) fn preserve_accepted_steers(
    queue: &mut std::collections::VecDeque<Job>,
    session_id: &str,
    leftovers: Vec<crate::engine::SteeringItem>,
) -> Vec<String> {
    let mut preserved = Vec::with_capacity(leftovers.len());
    for item in leftovers.into_iter().rev() {
        preserved.push(item.text.clone());
        queue.push_front(Job::Turn {
            id: session_id.to_owned(),
            prompt: item.text,
        });
    }
    preserved.reverse();
    preserved
}

/// Queues a turn after the room check: the session it belongs to, the line the user
/// sees for it, and the job the queue holds, built from the session and that line.
pub(crate) fn queue_job(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    text: String,
    job: impl FnOnce(String, String) -> Job,
) -> Result<()> {
    let id = get_or_create_session(chat, schedule, &text)?;
    user_line(out, &text)?;
    // The engine already holds the `-f` files for this turn; a later rebuild
    // (`/models`, `/connect`, `/cd`) must not attach them a second time.
    chat.settings.files.clear();
    queue.push_back(job(id, text));
    Ok(())
}

/// Shift+Tab (`Action::CycleMode`): the next execution mode, a fresh status
/// line and no unsent preset, which belonged to the mode just left.
pub(crate) fn cycle_mode(out: &mut Screen<impl Write>, chat: &mut crate::Chat, state: &mut State) -> Result<()> {
    chat.settings.select_execution(next_mode(chat.settings.execution));
    chat.engine = chat.engine.clone().options(&chat.settings);
    chat.preset = None;
    state.status.clear();
    state.idle = crate::idle_label(Some(chat));
    line(out, &crate::t!("已切换模式：{}", crate::label(chat.settings.execution)))?;
    Ok(())
}

/// `/goal <目标>`: the goal is queued as one turn like `/plan`; the `-f` files
/// the engine already holds for it are consumed exactly once.
pub(crate) fn goal(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    argument: &str,
) -> Result<()> {
    let task = argument.trim();
    if task.is_empty() { return Err(crate::t!("用法：/goal 目标").into()); }
    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
    let id = get_or_create_session(chat, schedule, task)?;
    user_line(out, &crate::t!("目标：{task}", task = task))?;
    chat.settings.files.clear();
    queue.push_back(Job::Turn { id, prompt: goal_prompt(task) });
    Ok(())
}

/// `/boost [--effort <level>] <任务>`: protects Prompt Cache by preserving the session's
/// current reasoning effort by default on models whose effort switch alters prefix/system
/// prompts (e.g. DeepSeek/Chat), while automatically upgrading to `high` on Responses /
/// GPT-6 Astra routes that send a stable `prompt_cache_key`.
pub(crate) fn boost(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    argument: &str,
) -> Result<()> {
    let (explicit_effort, task) = parse_boost_args(argument)?;
    if task.is_empty() {
        return line(out, crate::t!("用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>")).map_err(Into::into);
    }
    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
    let cache_safe = chat.engine.model().supports_cache_safe_effort();
    let agent_effort = chat.engine.agent().and_then(|agent| agent.effort);
    let chosen_effort = if agent_effort.is_some() {
        None
    } else if let Some(e) = explicit_effort {
        Some(e)
    } else if cache_safe {
        Some(crate::Effort::High)
    } else {
        None
    };
    let prompt = crate::commands::boost_prompt(task);
    queue_job(out, chat, schedule, queue, crate::t!("推进：{task}", task = task), move |id, _| Job::Boost {
        id,
        prompt,
        effort: chosen_effort,
    })?;
    if let Some(effort) = agent_effort {
        let effort = crate::label(effort);
        line(out, &crate::t!("当前 Agent 固定 effort {effort}，本次推进按 {effort} 运行。", effort = effort))?;
    } else if let Some(e) = explicit_effort {
        if !cache_safe && e != chat.settings.effort {
            let e_lbl = crate::label(e);
            line(
                out,
                &crate::t!(
                    "⚠ 当前模型切换推理强度可能破坏 Prompt Cache 并增加计费，已按显式参数使用 --effort {effort}。",
                    effort = e_lbl
                ),
            )?;
        }
    } else if !cache_safe {
        let cur = crate::label(chat.settings.effort);
        line(
            out,
            &crate::t!(
                "为保护 Prompt Cache，本次 /boost 保留当前推理强度（{effort}）；如需强制提升请用 /boost --effort high <任务>。",
                effort = cur
            ),
        )?;
    }
    Ok(())
}

pub(crate) fn copy_with(program: &[&str], text: &str) -> Clip {
    enum Phase {
        Spawned(u32),
        Failed(std::io::ErrorKind),
        Written,
        Exited(bool),
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let text = text.to_owned();
    let program: Vec<String> = program.iter().map(|word| word.to_string()).collect();
    std::thread::spawn(move || {
        let mut child = match std::process::Command::new(&program[0])
            .args(&program[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let _ = tx.send(Phase::Failed(error.kind()));
                return;
            }
        };
        let _ = tx.send(Phase::Spawned(child.id()));
        let mut stdin = child.stdin.take().unwrap();
        let written = stdin.write_all(text.as_bytes()).and_then(|()| stdin.flush());
        drop(stdin);
        if written.is_ok() { let _ = tx.send(Phase::Written); }
        let status = child.wait().is_ok_and(|status| status.success());
        let _ = tx.send(Phase::Exited(status));
    });
    let deadline = std::time::Instant::now() + CLIPBOARD_WAIT;
    let left = || deadline.saturating_duration_since(std::time::Instant::now());
    match rx.recv_timeout(CLIPBOARD_WAIT) {
        Ok(Phase::Spawned(pid)) => match rx.recv_timeout(left()) {
            Ok(Phase::Written) => match rx.recv_timeout(left()) {
                Ok(Phase::Exited(status)) => Clip::Exited(status),
                _ => Clip::Serving,
            },
            Ok(Phase::Exited(status)) => Clip::Exited(status),
            // Still writing after the whole window: the program never read its stdin.
            _ => {
                crate::platform::kill(pid);
                Clip::Stuck
            }
        },
        Ok(Phase::Failed(std::io::ErrorKind::NotFound)) => Clip::Missing,
        Ok(_) => Clip::Exited(false),
        Err(_) => Clip::Exited(false),
    }
}

pub(crate) fn brand(out:&mut Screen<impl Write>,state:&State,chat:Option<&crate::Chat>)->io::Result<()>{
 if out.density==Density::Plain{return Ok(())}
 let path=crate::platform::display_path(&crate::directory(chat));
 let model=chat.map_or_else(||crate::t!("未连接模型 · /connect 选择").to_owned(),|c|c.engine.model().name);
 let mode=chat.map_or_else(||"mode: auto · chat only".into(),|c|crate::permissions(&c.settings));
 let sigil=state.theme==Theme::Sigil;
 let compact=out.density==Density::Compact;
 let b=crate::render::banner(out.width,sigil,compact,out.color,&path,&model,&mode);
 // The banner's rows join the transcript whole, from the start of a row, so a repaint
 // at another width can find them and draw the frame again.
 let fresh=out.lines.back().is_none_or(|line|line.ends_with('\n'));
 let lines=b.lines().count();
 transcript(out,&b)?;
 out.banner=(out.color&&fresh&&out.lines.len()>=lines).then(||BannerMark{start:out.base+out.lines.len()-lines,lines,width:out.width,sigil,compact,path,model,mode});
 Ok(())
}

pub(crate) fn idle_status(mut idle: String, sandbox: &str) -> String {
    if sandbox.contains("不可用") || sandbox.to_ascii_lowercase().contains("unavailable") {
        idle.push_str(" · ");
        idle.push_str(sandbox);
    }
    idle
}

pub(crate) fn verbose_command(out: &mut Screen<impl Write>, verbose: bool) -> io::Result<()> {
    let replay = verbose && !out.verbose_tools;
    out.verbose_tools = verbose;
    out.density = Density::Rich;
    transcript(out, if verbose { "工具详情：展开" } else { "工具详情：折叠" })?;
    if replay {
        let history = std::mem::take(&mut out.tool_history);
        let shown = history.iter().try_for_each(|detail| detail.show(out));
        out.tool_history = history;
        shown?;
    }
    Ok(())
}

pub(crate) fn toggle_verbose(out: &mut Screen<impl Write>) -> io::Result<()> {
    verbose_command(out, !out.verbose_tools)
}

pub(crate) fn density_command(out:&mut Screen<impl Write>,state:&mut State,arg:&str)->Result<()>{
 out.density=match arg.trim(){
 "verbose" | "normal" => return Ok(verbose_command(out, arg.trim() == "verbose")?),
 "rich"=>Density::Rich,"compact"=>Density::Compact,"plain"=>Density::Plain,
 "" if out.color=>{let current=match out.density{
     Density::Rich if out.verbose_tools => "verbose",
     Density::Rich if out.collapse_tools => "normal",
     Density::Rich=>"rich",Density::Compact=>"compact",Density::Plain=>"plain"};
 open_picker(state,Picker::setting("/density","输出密度",&["normal","verbose","rich","compact","plain"],current));return Ok(())},
 _=>return Ok(line(out,"/density normal | verbose | rich | compact | plain")?)};
 out.verbose_tools = false;
 transcript(out,&format!("density: {arg}"))?;Ok(())
}

pub(crate) fn open_effort_picker(state: &mut State, chat: &crate::Chat) -> bool {
    let model = &chat.settings.model;
    let spec = crate::model::detect_effort_spec(model.effective_api(), &model.name, Some(&model.endpoint_scope()), &model.account_scope());
    if !spec.is_configurable() {
        return false;
    }
    let current = spec.clamp(chat.settings.effort);
    let current_label = spec.display_label(current);
    let labels: Vec<&'static str> = spec.levels.iter().map(|&e| spec.display_label(e)).collect();
    let mut picker = Picker::setting("/effort", crate::t!("选择思考强度"), &labels, current_label);
    picker.subtitle = model.name.clone();
    let active_idx = spec.levels.iter().position(|&e| e == current).unwrap_or(0);
    for (item, &level) in picker.items.iter_mut().zip(&spec.levels) {
        let desc = spec.level_description(level);
        item.note = if level == current {
            format!("{} · {desc}", crate::t!("[当前]"))
        } else {
            desc
        };
    }
    open_picker(state, picker);
    state.selected = active_idx;
    true
}

/// Shift+Tab: auto → accept-edits → plan → auto.
pub(crate) fn next_mode(mode: crate::Execution) -> crate::Execution {
    match mode {
        crate::Execution::Auto => crate::Execution::AcceptEdits,
        crate::Execution::AcceptEdits => crate::Execution::Plan,
        crate::Execution::Plan => crate::Execution::Auto,
    }
}

pub(crate) fn profile_argument(
    out: &mut Screen<impl Write>,
    argument: &str,
    current: Option<&str>,
) -> Result<Option<crate::model::Model>> {
    let mut words = argument.split_whitespace().collect::<Vec<_>>();
    if let Some((prefix, rest)) = argument.trim().split_once(char::is_whitespace) {
        if !matches!(prefix, "default" | "remove") {
            words = vec![argument.trim()];
        } else if prefix == "default" && rest.split_whitespace().next().is_some_and(|s| s.contains('/')) {
            words = vec![prefix, rest.trim()];
        }
    }
    match words.as_slice() {
        ["default", name] => {
            if crate::profiles::set_default(name).is_ok() {
                line(out, &crate::t!("已将 {name} 设为默认配置，下次启动时使用。", name = name))?;
                return Ok(None);
            }
            let model = crate::profiles::resolve_spec(name, current)?;
            if let Some(profile) = model.profile.as_deref() {
                crate::profiles::remember_last(profile, &model.name)?;
            }
            line(out, &crate::t!("已将 {name} 设为默认配置，下次启动时使用。", name = name))?;
            Ok(None)
        }
        ["remove", name] => {
            let was_default = crate::profiles::default_name()?.as_deref() == Some(*name);
            crate::profiles::remove(name)?;
            if was_default {
                line(out, &crate::t!("已移除 {name}，并清除默认配置；密钥文件保留。", name = name))?;
            } else { line(out, &crate::t!("已移除 {name}；密钥文件保留。", name = name))?; }
            Ok(None)
        }
        [name] => crate::profiles::resolve_spec(name, current).map(Some),
        ["default", ..] => Err(crate::t!("用法：/connect default NAME").into()),
        ["remove", ..] => Err(crate::t!("用法：/connect remove NAME").into()),
        _ => Err(crate::t!("用法：/connect NAME | /connect default NAME | /connect remove NAME").into()),
    }
}

pub(crate) async fn manual_update_check() -> Result<String> {
    match crate::update::check().await? {
        crate::update::Status::Latest => Ok(crate::t!("当前已是最新版本 Lyon {}", env!("CARGO_PKG_VERSION"))),
        crate::update::Status::Available(tag) => Ok(crate::i18n::render(
            "发现新版本 Lyon {tag}（当前 {}），使用 /update 更新",
            &[&env!("CARGO_PKG_VERSION")],
            &[("tag", &tag)],
        )),
    }
}

pub(crate) fn finish_connect(state: &mut State) -> Result<crate::model::Model> {
    state.connect.take().ok_or_else(|| crate::t!("接入已取消"))?.save()
}

pub(crate) fn harvest_connect(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<bool> {
    let Some(polled) = state.connect.as_mut().and_then(Connect::poll) else {
        return Ok(false);
    };
    state.selected = 0;
    if let Polled::Failed(error) = polled {
        close_menu(out, state)?;
        out.restore()?;
        if connect::is_discovery_auth_error(&error) {
            failure(
                out,
                &crate::t!(
                    "鉴权失败（{error}）：API Key 无效或与接口地址不匹配，按 Esc 返回重填。",
                    error = error
                ),
            )?;
        } else {
            failure(out, &crate::t!("发现模型失败：{error}；可直接输入模型 ID 保存。", error = error))?;
        }
    }
    Ok(true)
}

pub fn run_live(mode: Mode, color: bool, mut chat: crate::Chat, pick_effort: bool) -> Result<()> {
    let result = live_loop(mode, color, &mut chat, pick_effort);
    chat.switch_session(None);
    result
}

pub(crate) fn clear_view(out: &mut Screen<impl Write>, state: &mut State, chat: Option<&crate::Chat>) -> io::Result<()> {
    // The scrolled viewport, a text selection and a held page all belong to the
    // transcript being cleared; nothing of it may survive onto the new page.
    state.scroll = None;
    state.scroll_anchor = None;
    state.selection = None;
    out.held = false;
    // Inline shares the user's terminal history, even when the prompt is pinned.
    if out.inline || !out.color {
        return line(out, crate::t!("已清理当前输入，滚动历史保留。"));
    }
    out.forget();
    write!(out, "\x1b[r")?;
    execute!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
    reserve_prompt(out)?;
    queue!(out, cursor::SavePosition)?;
    brand(out, state, chat)
}

pub(crate) fn attached_remote_state(
    out: &mut Screen<impl Write>,
    state: &mut State,
    remote_busy: &mut bool,
    remote_status: &mut String,
    status: String,
    busy: bool,
) {
    if busy && !*remote_busy {
        out.tool_history.clear();
    }
    *remote_busy = busy;
    // The panel can persist edits inside its key handler, before action dispatch.
    if busy && state.permissions.take().is_some() { state.selected = 0; }
    *remote_status = status.clone();
    state.status = if busy { status } else { String::new() };
}

pub(crate) fn mouse_enabled() -> bool { mouse_enabled_for(std::env::var_os("LYON_RUST_MOUSE").as_deref()) }

/// Alternate full-screen mode supports autonomous mouse drag selection, auto-copy,
/// and wheel scroll, so mouse capture stays enabled unless `LYON_RUST_MOUSE=0`.
pub(crate) fn alt_mouse_enabled_for(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_none_or(|v| v != std::ffi::OsStr::new("0"))
}

pub(crate) fn enable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    mouse_capture_transition(&MOUSE_CAPTURE_ACTIVE, true, || execute!(out, EnableMouseCapture))
}

pub(crate) fn queue_enable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    mouse_capture_transition(&MOUSE_CAPTURE_ACTIVE, true, || queue!(out, EnableMouseCapture))
}

pub(crate) fn repaint(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    let (columns, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
    repaint_at(out, state, columns.max(1), rows.max(1))
}

pub(crate) fn repaint_at(out: &mut Screen<impl Write>, state: &mut State, columns: u16, rows: u16) -> io::Result<()> {
    let _frame_t0 = std::time::Instant::now();
    struct FrameGuard(std::time::Instant);
    impl Drop for FrameGuard {
        fn drop(&mut self) {
            if let Ok(mut tracker) = FRAME_BUDGET
                .get_or_init(|| std::sync::Mutex::new(lyon_tui::FrameBudgetTracker::with_capacity(128)))
                .lock()
            {
                tracker.record(self.0.elapsed());
            }
        }
    }
    let _frame_guard = FrameGuard(_frame_t0);
    out.rows = rows;
    out.evicted_rows = 0;
    out.dirty = false;
    if state.menu_rows != 0 && mouse_enabled() && !state.scrollable {
        queue_disable_mouse_capture(out)?;
    }
    state.menu_rows = 0;
    state.prompt_top = None;
    if out.inline && !out.pinned_dock {
        let width = usize::from(columns);
        out.restore_at(width, rows)?;
        out.width = width;
        return Ok(());
    }
    set_scroll_bottom(out, rows.saturating_sub(FOOTER))?;
    queue!(out, cursor::MoveTo(0, 0), Clear(ClearType::FromCursorDown))?;
    let width = usize::from(columns.max(1));
    // The banner was framed for the width it was drawn at: draw it again for this one
    // before the rows go out, so the replayed page fits the terminal.
    if width != out.width { out.reflow_banner(width); }
    out.column = 0;
    out.width = width;
    if rows <= FOOTER { return out.save(); }
    let mut remaining = usize::from(rows.saturating_sub(FOOTER + 1));
    let mut first = out.lines.len();
    let mut wraps = std::collections::VecDeque::new();
    for line in out.lines.iter().rev() {
        wraps.clear();
        let (height, col) = measure(line, width, 0, |offset| {
            wraps.push_back(offset);
            if wraps.len() > remaining + 1 { wraps.pop_front(); }
        });
        if first == out.lines.len() { out.column = col; }
        if height > remaining {
            let take = remaining + usize::from(!line.ends_with('\n'));
            if take != 0 {
                let offset = wraps[wraps.len() - take];
                out.writer.write_all(style_at(line, offset).as_bytes())?;
                out.writer.write_all(line[offset..].replace('\n', "\r\n").as_bytes())?;
            }
            break;
        }
        remaining -= height;
        first -= 1;
    }
    for line in out.lines.range(first..) {
        out.writer.write_all(line.replace('\n', "\r\n").as_bytes())?;
    }
    out.save()
}

pub(crate) fn reserve_prompt(out: &mut impl Write) -> io::Result<()> {
    let rows = terminal::size()?.1;
    set_scroll_bottom(out, rows.saturating_sub(FOOTER))
}

pub(crate) fn page_size(rows: u16) -> usize { usize::from(rows.saturating_sub(FOOTER + 2).clamp(1, 6)) }

pub(crate) fn click_completion(state: &mut State, _column: u16, row: u16) -> io::Result<()> {
    if state.menu_rows == 0 || std::env::var_os("LYON_RUST_MOUSE").is_some_and(|v| v == "0") {
        return Ok(());
    }
    let rows = terminal::size()?.1;
    let top = state.prompt_top.unwrap_or_else(|| rows.saturating_sub(FOOTER + state.menu_rows));
    if (top..top + state.menu_rows).contains(&row) {
        let size = page_size(rows);
        let index = state.selected / size * size + usize::from(row - top);
        if state.picker.is_some() || state.connect.is_some() || state.mcp.is_some() || state.permissions.is_some() {
            if index < state.entries().len() { state.selected = index; }
        } else { state.complete(index); }
    }
    Ok(())
}

pub(crate) fn plain_input(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    out.restore()?;
    if state.approval.is_some() || out.column != 0 { return out.flush(); }
    if let Some((view, items)) = update_view(state, usize::MAX) {
        writeln!(out, "\r\n{}\r", view.page)?;
        for (index, (name, note)) in items.iter().enumerate() {
            let mark = if index == view.selected { '>' } else { ' ' };
            writeln!(out, "{mark} {name}  {note}\r")?;
        }
        write!(out, "{}\r\n", view.hint)?;
        return out.flush();
    }
    if let Some(text) = &state.question_input {
        // The custom answer being typed, in place of the prompt.
        let text = clip(text, out.width.saturating_sub(2));
        write!(out, "\r> {text}")?;
        out.plain_draft = 2 + text.width();
        return out.flush();
    }
    if state.question.is_some() { return out.flush(); }
    let entries = state.entries();
    if let Some((name, desc)) = entries.get(state.selected) {
        write!(out, "\r\n[{}] {}\r\n", safe(name), safe(desc))?;
    } else if let Some(search) = &state.search { write!(out, "\r\n{}\r\n", safe(&search.hint()))?; }
    if let Some(connect) = &state.connect {
        let at = state.selected + 1;
        write!(out, "\r\n{}\r\n", safe(&connect.hint(&entries, at, at)))?;
    }
    let (text, _) = state.prompt();
    if state.paste_overflow {
        let warning = clip(paste_warning(), out.width.saturating_sub(1));
        write!(out, "\r{warning}")?;
        out.plain_draft = warning.width();
    } else if state.status.is_empty() || !text.is_empty() {
        let draft = text.replace('\n', "↵");
        let draft = clip(&draft, out.width.saturating_sub(3));
        write!(out, "\r› {draft}")?;
        out.plain_draft = 2 + draft.width();
    } else if !state.running_agent_titles.is_empty() {
        let divider = state.input_divider(out.width.saturating_sub(1), false);
        write!(out, "\r{divider}")?;
        out.plain_draft = divider.width();
    } else {
        let text = state.status_text();
        let status = clip(&text, out.width.saturating_sub(1));
        write!(out, "\r{status}")?;
        out.plain_draft = status.width();
    }
    out.flush()
}

pub(crate) fn choice_view(state: &mut State, width: usize) -> Option<ChoiceView> {
    question_view(state, width).map(|view| (view, state.question_rows())).or_else(|| update_view(state, width))
}

pub(crate) fn update_view(state: &mut State, width: usize) -> Option<ChoiceView> {
    let StartupUpdate::Prompt { notice, selected, page } = &mut state.update else {
        return None;
    };
    let mut header = crate::t!("发现新版本 Lyon v{}（当前 v{}）", notice.latest_version, env!("CARGO_PKG_VERSION"));
    if notice.recommended {
        header.push_str(" · ");
        header.push_str(crate::t!("包含重要修复"));
    }
    if !notice.notes.is_empty() {
        header.push_str(" · ");
        header.push_str(&safe(&notice.notes.replace(['\r', '\n', '\t'], " ")));
    }
    let items = vec![
        (format!("1. {}", crate::t!("立即更新")), crate::t!("下载并校验 SHA-256，原子替换当前程序").to_owned()),
        (format!("2. {}", crate::t!("本次跳过")), crate::t!("下次启动再提醒").to_owned()),
        (format!("3. {}", crate::t!("忽略此版本")), crate::t!("直到有更新版本发布").to_owned()),
    ];
    let hint = question_hint(false, items.len(), false);
    Some((list_view(&header, page, *selected, &hint, String::new(), width, true), items))
}

/// The hint under the question: the keys of the list for its mode, or of the input.
pub(crate) fn question_hint(multi: bool, options: usize, input: bool) -> String {
    if input {
        crate::i18n::text(QUESTION_HINT_INPUT).to_owned()
    } else if multi {
        crate::i18n::text(QUESTION_HINT_MULTI).to_owned()
    } else { crate::t!("↑↓ 选择 · Enter 确认 · 1-{options} 快捷 · Esc 取消", options = options) }
}

/// The question for the plain transcript: the header, the options (boxed in multi
/// mode), the custom row and the hint, each wrapped to `width`. The whole header
/// is printed, so the hint carries no paging suffix.
pub(crate) fn question_plain(question: &str, options: &[String], multi: bool, width: usize) -> Vec<String> {
    let mut rows = wrap(&question_head(question), width);
    for (index, option) in options.iter().enumerate() {
        rows.extend(wrap(&question_option(multi, index + 1, option, false), width));
    }
    rows.extend(wrap(
        &row_text(
            &format!("{}. {}", options.len() + 1, crate::i18n::text(QUESTION_CUSTOM)),
            crate::i18n::text(QUESTION_CUSTOM_NOTE),
        ),
        width,
    ));
    rows.extend(wrap(&question_hint(multi, options.len(), false), width));
    rows
}

/// The approval prompt for the plain transcript: the header, the three choices
/// and the hint, each wrapped to `width`. The whole header is printed, so the
/// hint carries no paging suffix.
pub(crate) fn approval_plain(tool: &str, summary: &str, width: usize, rule: Option<&str>, once_only: bool, sandbox_choice: SandboxChoice) -> Vec<String> {
    let mut rows = wrap(&approval_head(tool, summary), width);
    for (label, note) in approval_choices(tool.starts_with("mcp__"), rule, once_only, sandbox_choice) {
        rows.extend(wrap(&format!("{label}  {note}"), width));
    }
    rows.extend(wrap(&approval_hint(rule, once_only, sandbox_choice), width));
    rows
}

/// The line shown once a question is answered, wherever the answer came from.
pub(crate) fn answer_note(answer: &Option<String>) -> String {
    match answer {
        Some(text) => crate::t!("已回答：{text}", text = text),
        None => crate::t!("已取消提问").to_owned(),
    }
}

pub(crate) fn cells(text: &str, width: usize) -> Vec<String> {
    if width == 0 { return Vec::new(); }
    let mut rows = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let head = clip(rest, width);
        if head.is_empty() {
            let cluster = rest.graphemes(true).next().unwrap_or(rest);
            rows.push("?".into());
            rest = &rest[cluster.len()..];
            continue;
        }
        rows.push(head.to_owned());
        rest = &rest[head.len()..];
    }
    rows
}

impl ScrollLine<'_> {
    pub(crate) fn display(&self) -> &str { &self.plain[self.gutter..] }
}

/// Largest grapheme boundary at or before `byte`, never splitting a cluster.
pub(crate) fn floor_grapheme_boundary(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    if byte == text.len() { return text.len(); }
    let mut boundary = 0;
    for (index, _) in text.grapheme_indices(true) {
        if index > byte { break; }
        boundary = index;
    }
    boundary
}

pub(crate) fn viewport_top_anchor<W: Write>(out: &Screen<W>, top: usize) -> Option<TextAnchor> {
    screen_pos_to_anchor(out, top, 0, 0)
}

pub(crate) fn anchor_to_row<W: Write>(out: &Screen<W>, anchor: TextAnchor) -> Option<usize> {
    if anchor.line_abs < out.base { return Some(0); }
    let idx = anchor.line_abs - out.base;
    if idx >= out.lines.len() { return None; }
    let mut row = 0usize;
    for i in 0..idx { row += out.row_count(i); }
    let view = scroll_line(&out.lines[idx], out.row_count(idx), out.hides_gutter());
    let plain = view.display();
    let target = floor_grapheme_boundary(plain, anchor.byte.saturating_sub(view.gutter));
    let w = out.width.max(1);
    let mut subrow = 0usize;
    let mut col = 0usize;
    let mut pos = 0usize;
    while pos < plain.len() {
        let (bytes, cells) = cell_at(&plain[pos..], col, w);
        if col > 0 && cells > 0 && col + cells > w {
            subrow += 1;
            col = 0;
        }
        if pos >= target { break; }
        col += cells;
        pos += bytes;
    }
    Some(row + subrow)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn draw_scroll(out: &mut Screen<impl Write>, top: usize, rows: u16) -> io::Result<()> {
    draw_scroll_with_selection(out, top, rows, None)
}

pub(crate) fn highlight_plain_span(plain: &str, lo: usize, hi: usize) -> String {
    let lo = floor_grapheme_boundary(plain, lo);
    let hi = floor_grapheme_boundary(plain, hi);
    if lo >= hi { return plain.to_owned(); }
    format!("{}\x1b[7m{}\x1b[27m{}", &plain[..lo], &plain[lo..hi], &plain[hi..])
}
