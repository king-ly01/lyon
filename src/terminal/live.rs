use super::*;

pub(crate) fn live_loop(mode: Mode, color: bool, chat: &mut crate::Chat, pick_effort: bool) -> Result<()> {
    #[cfg(windows)]
    let mut input = windows_input::Input::default();
    #[cfg(not(windows))]
    let mut input = unix_input::Input::default();
    let terminate = chat.runtime.block_on(async { crate::platform::terminate() })?;
    let shutdown = chat.runtime.spawn(terminate);
    #[cfg(unix)]
    let mut job_control = tty::JobControl::new(&chat.runtime)?;
    let guard = Terminal::enter(mode, color, true)?;
    let mut out = Screen::new(io::BufWriter::new(io::stdout()), color);
    out.collapse_tools = true;
    out.expanded = chat.settings.thinking;
    out.set_mode(mode);
    out.pinned_dock = mode == Mode::Inline && color && tty::pinned_dock_enabled();
    let mut state = State {
        live: true,
        update: StartupUpdate::Checking(chat.runtime.spawn(crate::update::startup_check())),
        tools: chat.settings.tools.clone(),
        scrollable: color && mode == Mode::Alternate,
        catalog: Catalog::load(&chat.settings.root, chat.settings.tools.as_ref()),
        ..State::default()
    };
    // The banner opens the page through `brand`, so it is drawn for the width the
    // screen knows and a later repaint at another width can draw it again.
    brand(&mut out, &state, Some(chat))?;
    if pick_effort && color {
        open_effort_picker(&mut state, chat);
    }
    if state.scrollable && alt_mouse_enabled() { enable_mouse_capture(&mut out)?; }
    if let Some(id) = &chat.id {
        let history = chat.runtime.block_on(chat.store.load(id))?;
        show_messages(&mut out, &history)?;
        state.restore_checklist(chat, &history);
    }
    let mut queue = std::collections::VecDeque::new();
    let mut running: Option<Running> = None;
    let mut background_runs: std::collections::HashMap<String, BackgroundRun> = std::collections::HashMap::new();
    let mut peer = SessionPeer::None;
    sync_session_peer(&mut peer, chat.id.as_deref(), &chat.runtime, &mut out)?;
    type ModelRefreshTask = (tokio::task::JoinHandle<Result<(usize, usize)>>, bool);
    let mut discovery: Option<tokio::task::JoinHandle<Result<String>>> = None;
    let mut model_refresh: Option<ModelRefreshTask> = None;
    let mut voice_rec: Option<crate::voice::LiveRecorder> = None;
    let mut voice_rec_tts_epoch: u64 = crate::voice_daemon::tts_epoch();
    let mut voice_stt_tts_epoch: u64 = voice_rec_tts_epoch;
    let mut voice_stt: Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>> = None;
    let mut voice_preview: Option<PendingVoiceTick> = None;
    let mut voice_partial = String::new();
    let mut voice_draft_base: Option<String> = None;
    let mut voice_gate = VoiceTranscriptGate::default();
    let mut voice_stt_token: u64 = 0;
    let mut voice_last_preview = std::time::Instant::now();
    // Streaming session: clauses frozen on VAD pauses + live tail preview.
    let mut voice_stream = crate::voice::StreamSession::default();
    let mut voice_stream_on = false;
    let mut voice_live = false;
    let mut voice_tick: usize = 0;
    let mut voice_install = VoiceInstall::default();
    let mut reply = Reply::default();
    let mut input_changed = true;
    let mut loading_throttle = LoadingThrottle::default();
    // The `/schedule` timers, bound to the session and workspace that created them,
    // and the prompts that fired while the screen was busy or the queue full.
    let mut schedule = BoundSchedule::new();
    let mut last_scope = ScheduleScope::of(chat);
    // Debounce inline footer redraws during rapid Ctrl+wheel zoom resizes so
    // half-reflowed terminal frames never leave duplicated divider lines behind.
    let mut inline_resize_until: Option<std::time::Instant> = None;
    loop {
        if shutdown.is_finished() { return Err(crate::t!("已终止").into()); }
        #[cfg(unix)]
        job_control.tick(&guard, &mut out, &mut state)?;
        sync_session_peer(&mut peer, chat.id.as_deref(), &chat.runtime, &mut out)?;
        let now = std::time::Instant::now();
        let loading = state.connect.as_ref().is_some_and(Connect::discovering)
            || state.mcp.as_ref().is_some_and(McpPanel::loading);
        let mut redraw = input_changed || loading_throttle.should_redraw(loading, now);
        if running.is_none() && !peer.is_attached() && let Some(id) = chat.id.as_deref() {
            while let Some(notice) = chat.engine.task_notice(id) {
                out.restore()?;
                progress(&mut out, &notice)?;
                redraw = true;
            }
        }
        let mut remote_cancel = false;
        if let SessionPeer::Host { broker, pending_approval_id, pending_question_id } = &mut peer {
            while let Some(cmd) = broker.try_recv() {
                match cmd {
                    crate::broker::RemoteCommand::Submit { prompt } => {
                        close_menu(&mut out, &mut state)?;
                        out.restore()?;
                        reply.finish(&mut out)?;
                        if queue.len() < 8 {
                            let prompt_copy = prompt.clone();
                            let head = chat.open_turn(&prompt_copy);
                            queue_job(&mut out, chat, &mut schedule, &mut queue, prompt, |id, prompt| {
                                Job::Turn { id, prompt }
                            })?;
                            if let Some(task_id) = head.task_id {
                                broker.publish_stamped(
                                    crate::broker::WireEvent::Prompt { text: prompt_copy },
                                    &task_id,
                                    head.task_seq,
                                );
                            } else {
                                broker.publish(crate::broker::WireEvent::Prompt { text: prompt_copy });
                            }
                            redraw = true;
                        }
                    }
                    crate::broker::RemoteCommand::Steer {
                        turn_id,
                        prompt,
                        source,
                        priority,
                        mode,
                        reply: steer_reply,
                    } => {
                        if steer_reply.is_closed() {
                            continue;
                        }
                        close_menu(&mut out, &mut state)?;
                        out.restore()?;
                        reply.finish(&mut out)?;
                        if let Some(resp) = admit_remote_steer(
                            running.as_ref(),
                            &turn_id,
                            prompt.clone(),
                            source,
                            priority,
                            mode,
                            &steer_reply,
                        ) {
                            if resp.accepted {
                                if let Some(active) = &running {
                                    let pending = active.job.steering().counts().0;
                                    let msg = format!("↪ 远端转向已加入（待生效 {pending}）：{}", headline(&prompt));
                                    line(&mut out, &msg)?;
                                    state.status = active.status_label(queue.len());
                                    broker.publish(crate::broker::WireEvent::State {
                                        status: state.status.clone(),
                                        queued: queue.len(),
                                        busy: true,
                                    });
                                    redraw = true;
                                }
                            } else if resp.status == 409 && let Some(err) = resp.error {
                                let msg = format!("转向请求被拒绝：{err}");
                                failure(&mut out, &msg)?;
                                broker.publish(crate::broker::WireEvent::Error { text: msg });
                            }
                        }
                    }
                    crate::broker::RemoteCommand::Approve { id, decision } => {
                        if *pending_approval_id == Some(id)
                            && let Some(crate::engine::Approval {
                                name,
                                summary: _,
                                rule: _,
                                sandbox_choice: _, once_only: _,
                                reply: tx,
                            }) = state.clear_approval()
                        {
                            *pending_approval_id = None;
                            let note = decision_note(&name, &decision);
                            let _ = tx.attached(decision);
                            out.restore()?;
                            reply.finish(&mut out)?;
                            line(&mut out, &note)?;
                            broker.publish(crate::broker::WireEvent::ApprovalResolved { id, decision: note });
                            redraw = true;
                        }
                    }
                    crate::broker::RemoteCommand::AnswerQuestion { id, answer } => {
                        if *pending_question_id == Some(id)
                            && let Some(crate::engine::Question { reply: tx, .. }) = state.clear_question()
                        {
                            *pending_question_id = None;
                            let note = answer_note(&answer);
                            let _ = tx.send(answer);
                            out.restore()?;
                            reply.finish(&mut out)?;
                            line(&mut out, &note)?;
                            broker.publish(crate::broker::WireEvent::QuestionResolved { id });
                            redraw = true;
                        }
                    }
                    crate::broker::RemoteCommand::SetEffort { effort } => {
                        let spec = crate::model::detect_effort_spec(
                            chat.settings.model.effective_api(),
                            &chat.settings.model.name,
                            Some(&chat.settings.model.endpoint_scope()),
                            &chat.settings.model.account_scope(),
                        );
                        if spec.is_configurable() {
                            chat.settings.effort = spec.clamp(effort);
                            chat.settings.model.explicit_off = effort == crate::Effort::None;
                            chat.engine = chat.engine.clone().options(&chat.settings);
                            state.idle = idle_status(crate::idle_label(Some(chat)), &chat.settings.sandbox_status());
                            redraw = true;
                        }
                    }
                    // A remote `Cancel` takes the same path as the local Ctrl+C:
                    // the turn's pending thought header and tool batch, the page's
                    // turn state and the board all end with the turn, and the
                    // host publishes `TurnDone` exactly once.
                    crate::broker::RemoteCommand::Cancel => {
                        remote_cancel = true;
                        break;
                    }
                }
            }
        }
        if remote_cancel {
            cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
            redraw = true;
        }
        let mut promote_host = false;
        if let SessionPeer::Attached { client, pending_approval_id, pending_question_id, remote_busy, remote_status } =
            &mut peer
        {
            while let Some(ev) = client.try_recv() {
                redraw = true;
                out.restore()?;
                match ev {
                    crate::broker::WireEvent::Prompt { text } => {
                        reply.finish(&mut out)?;
                        user_line(&mut out, &text)?;
                    }
                    crate::broker::WireEvent::Progress(event) => {
                        state.task_progress(&event);
                        state.record_activity(&event);
                        reply.update(&mut out, event, remote_status)?;
                    }
                    crate::broker::WireEvent::Line { text } => {
                        reply.finish(&mut out)?;
                        line(&mut out, &text)?;
                    }
                    crate::broker::WireEvent::Error { text } => {
                        reply.finish(&mut out)?;
                        failure(&mut out, &text)?;
                    }
                    crate::broker::WireEvent::Subagents { snapshots, queued } => {
                        redraw |= state.activity.sync_agents(&snapshots, queued);
                        redraw |= state.board.update(snapshots.clone());
                        redraw |= state.board.set_queued(queued);
                        let titles = snapshots
                            .iter()
                            .filter(|s| s.status == "running")
                            .map(|s| s.role.clone())
                            .collect();
                        redraw |= state.set_running_agent_titles(titles);
                        let counts = (
                            queued,
                            snapshots.iter().filter(|s| s.status == "done").count(),
                        );
                        redraw |= state.agent_counts != counts;
                        state.agent_counts = counts;
                    }
                    crate::broker::WireEvent::State { status, queued: _, busy } => {
                        attached_remote_state(&mut out, &mut state, remote_busy, remote_status, status, busy);
                    }
                    crate::broker::WireEvent::ApprovalRequested { id, name, summary, rule, once_only, sandbox_choice } => {
                        *pending_approval_id = Some(id);
                        to_bottom(&mut out, &mut state)?;
                        if sandbox_choice.is_required() {
                            state.clear_approval();
                            line(&mut out, rule_book::local("请在主终端确认无沙箱运行", "Review this unsandboxed command in the host terminal"))?;
                            continue;
                        }
                        let (dummy_tx, _dummy_rx) = tokio::sync::oneshot::channel();
                        state.open_approval(crate::engine::Approval {
                            rule,
                            once_only, sandbox_choice: SandboxChoice::None,
                            name,
                            summary,
                            reply: crate::engine::ApprovalReply::new(dummy_tx),
                        });
                    }
                    crate::broker::WireEvent::ApprovalResolved { id, decision } => {
                        if *pending_approval_id == Some(id) {
                            *pending_approval_id = None;
                            state.clear_approval();
                        }
                        reply.finish(&mut out)?;
                        line(&mut out, &decision)?;
                    }
                    crate::broker::WireEvent::QuestionRequested { id, question, options, multi } => {
                        *pending_question_id = Some(id);
                        to_bottom(&mut out, &mut state)?;
                        state.clear_question();
                        state.question_checked = vec![false; options.len()];
                        let (dummy_tx, _dummy_rx) = tokio::sync::oneshot::channel();
                        state.question = Some(crate::engine::Question { question, options, multi, reply: dummy_tx });
                    }
                    crate::broker::WireEvent::QuestionResolved { id } => {
                        if *pending_question_id == Some(id) {
                            *pending_question_id = None;
                            state.clear_question();
                        }
                        reply.finish(&mut out)?;
                    }
                    crate::broker::WireEvent::TurnDone => {
                        attached_turn_done(&mut out, &mut reply)?;
                        *remote_busy = false;
                        state.board = board::Board::default();
                        state.activity.clear_tools();
                        state.set_running_agent_titles(Vec::new());
                        state.agent_counts = (0, 0);
                        state.status.clear();
                        *pending_approval_id = None;
                        *pending_question_id = None;
                        state.clear_approval();
                        state.clear_question();
                    }
                    // The panel window is a sidecar; its restore outcome needs no terminal state.
                    crate::broker::WireEvent::WindowRestored { .. } => {}
                    crate::broker::WireEvent::HostClosing => { promote_host = true; }
                }
            }
            if client.is_closed() { promote_host = true; }
        }
        if promote_host {
            peer = SessionPeer::None;
            reply.finish(&mut out)?;
            state.board = board::Board::default();
            state.activity.clear_tools();
            state.set_running_agent_titles(Vec::new());
            state.agent_counts = (0, 0);
            state.status.clear();
            state.clear_approval();
            state.clear_question();
            out.restore()?;
            line(&mut out, "原宿主终端已退出，已切换为本地模式")?;
            sync_session_peer(&mut peer, chat.id.as_deref(), &chat.runtime, &mut out)?;
            redraw = true;
        }
        if let Some(result) = state.update.poll(&chat.runtime) {
            close_menu(&mut out, &mut state)?;
            out.restore()?;
            reply.finish(&mut out)?;
            update_result(&mut out, result)?;
            redraw = true;
        }
        if model_refresh.as_ref().is_some_and(|(task, _)| task.is_finished()) {
            let (task, announce) = model_refresh.take().unwrap();
            match chat.runtime.block_on(task)? {
                Ok((refreshed, total)) => {
                    if let Some(picker) = state.picker.as_mut()
                        && picker.kind == Pick::Profile
                        && let Ok(choices) = crate::profiles::picker_choices()
                        && !choices.is_empty()
                    {
                        let active = chat.engine.model();
                        let mut updated = profile_picker(choices, active.profile.as_deref(), Some(active.name.as_str()));
                        let selected_key = picker.matches().get(state.selected).map(|&idx| picker.items[idx].key.clone());
                        let query = picker.query.clone();
                        updated.query = query;
                        let matches = updated.matches();
                        if let Some(key) = selected_key
                            && let Some(pos) = matches.iter().position(|&idx| updated.items[idx].key == key)
                        {
                            state.selected = pos;
                        } else if matches.is_empty() {
                            state.selected = 0;
                        } else if state.selected >= matches.len() {
                            state.selected = matches.len() - 1;
                        }
                        *picker = updated;
                        redraw = true;
                    }
                    if announce {
                        close_menu(&mut out, &mut state)?;
                        out.restore()?;
                        reply.finish(&mut out)?;
                        line(&mut out, &format!("已刷新 {refreshed} 个供应商，共缓存 {total} 个模型"))?;
                        redraw = true;
                    }
                }
                Err(error) if announce => {
                    close_menu(&mut out, &mut state)?;
                    out.restore()?;
                    reply.finish(&mut out)?;
                    failure(&mut out, &error.to_string())?;
                    redraw = true;
                }
                Err(_) => (),
            }
        }
        if discovery.as_ref().is_some_and(|task| task.is_finished()) {
            close_menu(&mut out, &mut state)?;
            out.restore()?;
            reply.finish(&mut out)?;
            match chat.runtime.block_on(discovery.take().unwrap())? {
                Ok(summary) => line(&mut out, &summary)?,
                Err(error) => failure(&mut out, &error.to_string())?,
            }
            redraw = true;
        }
        if running.is_none() && !peer.is_attached()
            && let Some(job) = queue.pop_front()
        {
            reply.clear_pending_tools();
            out.tool_history.clear();
            reply.usage=Default::default();
            let active = start_job(chat, job);
            state.status = active.status_label(queue.len());
            if let SessionPeer::Host { broker, .. } = &peer {
                broker.publish(crate::broker::WireEvent::State {
                    status: state.status.clone(), queued: queue.len(), busy: true,
                });
            }
            running = Some(active);
            redraw = true;
        } else if let Some(active) = running.as_mut() {
            let finished = active.task.is_finished();
            let mut notes = Vec::new();
            while let Ok(notice) = active.notices.try_recv() {
                match classify(&notice) {
                    Notice::Line(text) => {
                        // In interactive color/dock mode, task checklist items live exclusively in
                        // the ephemeral bottom dock (`task_panel_lines`) — never spam static
                        // duplicate `☐/◐/☑` blocks into permanent scrollback on every update.
                        // Preserve `☑ 已保存全局允许规则` / `☑ Global approval saved` notices!
                        let is_approval_saved = text.contains("已保存全局允许规则")
                            || text.contains("Global approval saved");
                        let is_static_task_spam = out.color
                            && (out.pinned_dock || !out.inline)
                            && text.starts_with(['☐', '◐', '☑', '⊘'])
                            && !is_approval_saved;
                        if !is_static_task_spam && notes.last() != Some(&text) {
                            notes.push(text);
                        }
                    }
                    Notice::Status(status) => {
                        // Status text is the local timer/status label: always kept for the
                        // redraw, never broadcast as a semantic event on its own. The
                        // transcript announcement goes through the gate below, which sees
                        // the full label (status, tool, queue) on every loop pass.
                        active.status = status.clone();
                    }
                    Notice::Finished => {
                        // Completion is a fact of its own and never waits for the
                        // interval; whatever was pending is dropped with the turn.
                        if let Some(fact) = active.gate.poll(std::time::Instant::now(), &notice, true)
                            && notes.last() != Some(&fact)
                        {
                            notes.push(fact);
                        }
                    }
                    Notice::Ignore => (),
                }
            }
            // The gate is the only path from status text to the transcript. It is
            // polled on every pass with the label currently on screen (status, tool
            // and queue, without the timer or spinner): a changed fact inside the
            // quiet interval is held and the tick on a later pass releases it, so a
            // pending fact can never stay silent. An unchanged fact is silent.
            if !finished {
                let label = active.status_label(queue.len());
                if let Some(fact) = active.gate.poll(std::time::Instant::now(), &label, false)
                    && notes.last() != Some(&fact)
                {
                    notes.push(fact);
                }
            }
            if !notes.is_empty() || !active.events.is_empty() || finished {
                redraw = true;
                out.restore()?;
                if !notes.is_empty() { reply.finish(&mut out)?; }
                for item in notes { progress(&mut out, &item)?; }
                for _ in 0..256 {
                    let Ok(event) = active.events.try_recv() else {
                        break;
                    };
                    if let SessionPeer::Host { broker, .. } = &peer {
                        let stamp = active.envelope.stamp();
                        broker.publish_stamped(crate::broker::WireEvent::Progress(event.clone()), &active.task_id, stamp.task_seq);
                    }
                    redraw |= state.task_progress(&event);
                    redraw |= state.record_activity(&event);
                    reply.update(&mut out, event, &mut active.status)?;
                }
            }
            if !finished
                && state.approval.is_none()
                && state.question.is_none()
                && let Ok(approval) = active.approvals.try_recv()
            {
                to_bottom(&mut out, &mut state)?;
                if let SessionPeer::Host { broker, pending_approval_id, .. } = &mut peer {
                    let id = broker.next_approval_id();
                    *pending_approval_id = Some(id);
                    broker.publish(crate::broker::WireEvent::ApprovalRequested {
                        rule: approval.rule.clone(),
                        once_only: approval.once_only,
                        sandbox_choice: approval.sandbox_choice,
                        id,
                        name: approval.name.clone(),
                        summary: approval.summary.clone(),
                    });
                }
                state.open_approval(approval);
                if !color {
                    out.restore()?;
                    reply.finish(&mut out)?;
                    let approval = state.approval.as_ref().unwrap();
                    let rows = approval_plain(&approval.name, &approval.summary, out.width, approval.rule.as_deref(), approval.once_only, approval.sandbox_choice);
                    for row in &rows { transcript(&mut out, row)?; }
                }
                redraw = true;
            }
            // The model's question waits for the user like an approval does; the tools run
            // one at a time, so never both are pending, and the guards keep it so.
            if !finished
                && state.approval.is_none()
                && state.question.is_none()
                && let Ok(question) = active.questions.try_recv()
            {
                to_bottom(&mut out, &mut state)?;
                if let SessionPeer::Host { broker, pending_question_id, .. } = &mut peer {
                    // Questions share the approval counter: one id space for everything
                    // a remote terminal may be asked to settle.
                    let id = broker.next_approval_id();
                    *pending_question_id = Some(id);
                    broker.publish(crate::broker::WireEvent::QuestionRequested {
                        id,
                        question: question.question.clone(),
                        options: question.options.clone(),
                        multi: question.multi,
                    });
                }
                state.clear_question();
                state.question_checked = vec![false; question.options.len()];
                if !color {
                    out.restore()?;
                    reply.finish(&mut out)?;
                    let rows = question_plain(&question.question, &question.options, question.multi, out.width);
                    for row in &rows { transcript(&mut out, row)?; }
                }
                state.question = Some(question);
                redraw = true;
            }
            let done = finished && active.events.is_empty();
            let status = active.status_label(queue.len());
            if state.status != status {
                redraw = true;
                if !done && let SessionPeer::Host { broker, .. } = &peer {
                    broker.publish(crate::broker::WireEvent::State {
                        status: status.clone(),
                        queued: queue.len(),
                        busy: true,
                    });
                }
            }
            state.status = status;
            if done {
                reply.flush_pending_tools(&mut out)?;
                // A finished turn ends its thought thread too: the next turn's first
                // `Thinking` opens a new header instead of continuing the old one
                // silently (or hiding it behind the previous turn's header).
                attached_turn_done(&mut out, &mut reply)?;
                let mut active = running.take().unwrap();
                let mut history = Vec::new();
                let elapsed_secs = active.started.elapsed().as_secs_f64();
                match chat.runtime.block_on(&mut active.task) {
                    Ok(Ok(())) => {
                        history = active.job.agent_snapshots();
                        let spoken_reply = reply.take_spoken();
                        let vcfg = crate::voice::VoiceConfig::load();
                        if vcfg.speak_replies && !spoken_reply.is_empty() {
                            if voice_live {
                                if let Some(rec) = voice_rec.take() {
                                    rec.cancel();
                                }
                                cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                                restore_voice_draft_base(&mut state, &mut voice_draft_base);
                            }
                            crate::voice_daemon::speak_async(&spoken_reply);
                        }
                        let used = reply.usage;
                        let d=out.density.effective(out.width);
                        if d!=Density::Plain{
                        let mut footer=format!("{elapsed_secs:.1}s");if used.total()>0{footer+=&format!(" · {} tokens",if d==Density::Compact{crate::format_tokens_short(used.total())}else{used.total().to_string()})}
                        if d==Density::Rich{
                        if used.prompt>0&&used.cached>0{footer+=&format!(" · 缓存 {}%",(used.cached.saturating_mul(100)/used.prompt).min(100))}
                        if !background_runs.is_empty(){footer+=&format!(" · 后台 {}",background_runs.len())}
                        footer=format!("{}\n{footer}","─".repeat(crate::render::cols(out.width).min(72)));
                        }
                        let footer = if history.is_empty() { footer } else {
                            let n = history.len();
                            let suffix = if crate::i18n::current() == crate::i18n::Lang::En {
                                format!(" · {n} subagents (Ctrl+A)")
                            } else {
                                format!(" · 子代理 {n} (Ctrl+A)")
                            };
                            // Keep the rule line first; the suffix joins the stats line.
                            match footer.rsplit_once('\n') {
                                Some((rule, stats)) => format!("{rule}\n{stats}{suffix}"),
                                None => format!("{footer}{suffix}"),
                            }
                        };
                        let footer=crate::render::paint(&footer,1,out.color);
                        transcript(&mut out,&footer)?;
                        }
                    }
                    Ok(Err(error)) => peer.report_error(&mut out, error)?,
                    Err(error) => peer.report_error(&mut out, error.to_string())?,
                }
                peer.finish_turn(&mut state, history);
                let leftovers = active.job.steering().close_and_drain_remaining();
                if !leftovers.is_empty() {
                    let seed = leftovers[0].text.clone();
                    if let Ok(id) = get_or_create_session(chat, &mut schedule, &seed) {
                        let preserved = preserve_accepted_steers(&mut queue, &id, leftovers);
                        for prompt in preserved {
                            user_line(&mut out, &prompt)?;
                            if let SessionPeer::Host { broker, .. } = &peer {
                                broker.publish(crate::broker::WireEvent::Prompt { text: prompt });
                            }
                        }
                    }
                }
                if !queue.is_empty() {
                    input_changed = true;
                    continue;
                }
            }
        }
        if !background_runs.is_empty() && poll_background_runs(&mut out, chat, &mut background_runs)? {
            redraw = true;
        }
        // A timer that fired leaves the schedule at once; its prompt waits in `pending`
        // while a picker, an approval, a question, the provider list or the MCP panel
        // is open, or the queue is full, so the draft is never touched for it.
        let mut current_scope = ScheduleScope::of(chat);
        schedule.harvest_fired(&current_scope);
        if schedule.has_pending()
            && queue.len() < 8
            && !state.update.prompting()
            && state.picker.is_none()
            && state.approval.is_none()
            && state.question.is_none()
            && state.connect.is_none()
            && state.mcp.is_none()
            && state.permissions.is_none()
        {
            close_menu(&mut out, &mut state)?;
            out.restore()?;
            reply.finish(&mut out)?;
            while queue.len() < 8
                && let Some((id, prompt)) = schedule.pop_matching(&current_scope)
            {
                line(&mut out, &crate::t!("定时任务 #{id} 触发", id = id))?;
                enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, prompt)?;
                current_scope = ScheduleScope::of(chat);
            }
            // The queued prompt starts on the next pass.
            input_changed = true;
            continue;
        }
        if state.connect.is_some() { redraw |= harvest_connect(&mut out, &mut state)?; }
        if state.mcp.is_some() { redraw |= harvest_mcp(&mut state); }
        redraw |= state.show_update(running.is_some() || !queue.is_empty() || discovery.is_some() || schedule.has_pending());
        let is_attached = matches!(peer, SessionPeer::Attached { .. });
        if let Some(active) = &running {
            let counts = active.job.agent_counts();
            let snaps = active.job.agent_snapshots();
            redraw |= state.activity.sync_agents(&snaps, counts.0);
            redraw |= state.board.update(snaps.clone());
            redraw |= state.board.set_queued(counts.0);
            if state.turn_active && state.activity.has_subagents() {
                // Elapsed times and counts must keep ticking while agents are live.
                redraw = true;
            }
            if let SessionPeer::Host { broker, .. } = &peer
                && broker.publish_subagents(&snaps, counts.0)
            {
                redraw = true;
            }
        } else if !is_attached {
            state.activity.sync_agents(&[], 0);
            if let SessionPeer::Host { broker, .. } = &peer {
                broker.publish_subagents(&[], 0);
            }
        }
        state.activity.sync_background(
            background_runs.iter().filter_map(|(id, bg)| {
                let active = bg.running.as_ref()?;
                Some((id.as_str(), active.status.as_str(), active.started.elapsed()))
            }),
        );
        redraw |= state.activity.prune();
        if state.activity.has_live() {
            state.activity.advance_tick();
            redraw = true;
        }
        if !is_attached {
            let titles = running.as_ref().map(|active| active.job.running_agent_titles()).unwrap_or_default();
            redraw |= state.set_running_agent_titles(titles);
            let counts = running.as_ref().map(|active| active.job.agent_counts()).unwrap_or_default();
            redraw |= counts != state.agent_counts;
            state.agent_counts = counts;
        }
        // Windows Terminal's font zoom (Ctrl+Scroll, Ctrl+Plus/Minus) changes the grid
        // without a resize event. Poll through the same erase/debounce path.
        if let Ok((cols, rows)) = terminal::size()
            && grid_changed(&out, cols, rows)
        {
            resized(&mut out, &mut state, cols, rows, color)?;
            if out.inline && !out.pinned_dock {
                inline_resize_until = Some(std::time::Instant::now() + INLINE_RESIZE_QUIET);
            } else { redraw = true; }
        }
        let settling_inline_resize = if out.inline && !out.pinned_dock
            && let Some(until) = inline_resize_until
        {
            if std::time::Instant::now() >= until {
                inline_resize_until = None;
                redraw = true;
                false
            } else { true }
        } else {
            false
        };
        // A stream cannot outlive its recorder. Disabling live mode (or any other
        // path that drops the recorder outside the capture loop) must reset the
        // streaming session and abort its pending preview here, otherwise the next
        // recording inherits stale clauses and cursor offsets.
        if voice_stream_orphaned(voice_rec.is_some(), voice_stream_on) {
            cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
            restore_voice_draft_base(&mut state, &mut voice_draft_base);
            input_changed = true;
        }
        if let Some(ref rec) = voice_rec {
            if !voice_stream_on {
                voice_stream_on = true;
                if voice_draft_base.is_none() {
                    voice_draft_base = Some(state.draft.clone());
                }
                voice_rec_tts_epoch = crate::voice_daemon::tts_epoch();
                voice_stream = crate::voice::StreamSession::default();
            }
            if let Some(err) = rec.failed() {
                if let Some(r) = voice_rec.take() { r.cancel(); }
                voice_gate.cancel();
                cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                restore_voice_draft_base(&mut state, &mut voice_draft_base);
                voice_live = false;
                if running.is_none() { state.status.clear(); }
                out.restore()?;
                failure(&mut out, &err)?;
                redraw = true;
            } else if rec.auto_stopped() {
                let r = voice_rec.take().unwrap();
                voice_partial.clear();
                voice_stream_on = false;
                let cfg = crate::voice::VoiceConfig::load();
                let model = chat.engine.model();
                let ws = chat.settings.root.clone();
                match r.finish() {
                    Ok(samples) if voice_stop_action(voice_stream.committed_count(), voice_preview.is_some()) == VoiceStopAction::FinalizeStream => {
                        state.status = format!("◌ 正在收尾语音识别 [{}]… (Esc 取消)", cfg.lang_badge());
                        let cfg2 = cfg.clone();
                        let pending = voice_preview.take();
                        let session = std::mem::take(&mut voice_stream);
                        voice_stt_tts_epoch = voice_rec_tts_epoch;
                        voice_stt_token = voice_gate.issue();
                        voice_stt = Some(chat.runtime.spawn(async move {
                            voice_stream_finish(session, pending, samples, cfg2, Some(model), Some(ws)).await
                        }));
                    }
                    Ok(samples) => {
                        state.status = format!("◌ 正在极速识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                        cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                        voice_stt_tts_epoch = voice_rec_tts_epoch;
                        voice_stt_token = voice_gate.issue();
                        voice_stt = Some(chat.runtime.spawn(async move {
                            crate::voice::transcribe_pcm(samples, &cfg, Some(&model), Some(&ws)).await
                        }));
                    }
                    Err(e) => {
                        voice_gate.cancel();
                        cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                        restore_voice_draft_base(&mut state, &mut voice_draft_base);
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        failure(&mut out, &e.to_string())?;
                    }
                }
                redraw = true;
            } else {
                // Harvest a completed streaming tick (~100-350ms warm daemon): the
                // session comes back with the step, a frozen clause starts its
                // Layer 2 polish task, and the live preview feeds barge-in.
                if voice_preview.as_ref().is_some_and(|(task, _)| task.is_finished()) {
                    let (task, _guard) = voice_preview.take().unwrap();
                    if let Ok((session, step)) = chat.runtime.block_on(task) {
                        voice_stream = session;
                        if let Some(step) = step {
                            if let Some(failed) = step.fallback {
                                // A clause the warm path gave up on: the full engine
                                // fills its placeholder in the background.
                                let cfg = crate::voice::VoiceConfig::load();
                                let handle = spawn_clause_fallback(chat.runtime.clone(), failed.pcm.clone(), &cfg, Some(&chat.engine.model()), Some(&chat.settings.root));
                                voice_stream.attach_fallback_with_audio(failed.index, handle, failed.pcm);
                            }
                            if let Some(clause) = step.committed_now {
                                voice_partial = voice_stream.committed_text();
                                apply_voice_live_draft(&mut state, voice_draft_base.as_deref(), &voice_partial);
                                let cfg = crate::voice::VoiceConfig::load();
                                let active_model = chat.engine.model();
                                if crate::voice::polish_allowed(&cfg, &active_model)
                                    && let Ok(client) = active_model
                                        .configure_client(
                                            reqwest::Client::builder()
                                                .timeout(std::time::Duration::from_secs(30)),
                                        )
                                        .build()
                                {
                                    let model = active_model;
                                    let ws = chat.settings.root.clone();
                                    let epoch = crate::voice::current_policy_epoch();
                                    let h = chat.runtime.spawn(async move {
                                        crate::voice::polish_clause_async_at(&client, &model, &clause, &cfg, Some(&ws), epoch).await
                                    });
                                    voice_stream.attach_polish(Some(h));
                                }
                            } else if let Some(partial) = step.preview {
                                // Instant barge-in detection on live partial stream!
                                if matches!(crate::desktop::match_reflex(&partial), Some(crate::desktop::ReflexIntent::BargeInStop))
                                    && (running.is_some() || peer.remote_busy() || crate::voice_daemon::is_speaking())
                                {
                                    crate::voice_daemon::stop_speaking();
                                    if running.is_some() || peer.remote_busy() {
                                        cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
                                    }
                                    if let Some(r) = voice_rec.take() { r.cancel(); }
                                    cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
                                    out.restore()?;
                                    line(&mut out, "⚡ 语音打断：已立即停止当前任务与播报。")?;
                                    redraw = true;
                                    continue;
                                }
                                // The uncommitted tail is its own clause: join it like one, so an
                                // English committed clause and an English partial never glue
                                // together (`maximum` + `value` must stay two words).
                                voice_partial = crate::voice::join_clauses(&[voice_stream.committed_text(), partial]);
                                apply_voice_live_draft(&mut state, voice_draft_base.as_deref(), &voice_partial);
                            }
                        }
                    }
                }
                // Real-time streaming: every PREVIEW_INTERVAL_MS only the
                // uncommitted tail is decoded (warm daemon, non-blocking); a
                // VAD pause or a max-length clause freezes the text and
                // advances the cursor so it is never decoded again. The decode
                // runs as a task so this loop (and its barge-in handling) never
                // blocks on it; the session travels with the task and comes
                // back when it is harvested above.
                let cfg = crate::voice::VoiceConfig::load();
                if cfg.streaming_subtitles
                    && voice_preview.is_none()
                    && voice_last_preview.elapsed() >= std::time::Duration::from_millis(crate::voice::PREVIEW_INTERVAL_MS)
                    && let Some((_, tail)) = rec.snapshot_pcm_from(voice_stream.cursor(), 0)
                {
                    voice_last_preview = std::time::Instant::now();
                    let pcfg = cfg.clone();
                    let mut session = std::mem::take(&mut voice_stream);
                    // `voice_stream` is a fresh default until the task is harvested;
                    // nothing reads it in between (the stop paths wait for the task).
                    voice_preview = Some(spawn_voice_preview(&chat.runtime, async move {
                        let step = session.tick(&tail, |pcm| async move {
                            crate::voice_daemon::preview_partial_warm(&pcm, crate::voice::SAMPLE_RATE, &pcfg).await
                        }).await;
                        (session, step)
                    }));
                }
                voice_tick = voice_tick.wrapping_add(1);
                let secs = rec.elapsed_ms() as f32 / 1000.0;
                let vu = crate::voice::vu_meter(rec.level(), voice_tick);
                let mode_tag = if voice_live { "LIVE" } else { "录音中" };
                let sub_snip = if voice_partial.is_empty() {
                    String::new()
                } else {
                    let tail: String = voice_partial.chars().rev().take(48).collect::<String>().chars().rev().collect();
                    format!(" · 「{tail}」")
                };
                state.status = format!(
                    "🎙 {mode_tag} [{}] {} {secs:.1}s{sub_snip} · Enter 结束 · Esc 取消",
                    cfg.lang_badge(),
                    vu
                );
                redraw = true;
            }
        }
        if voice_stt.as_ref().is_some_and(tokio::task::JoinHandle::is_finished) {
            let task = voice_stt.take().unwrap();
            if !voice_gate.accepts(voice_stt_token) {
                if running.is_none() { state.status.clear(); }
            } else {
            restore_voice_draft_base(&mut state, &mut voice_draft_base);
            if running.is_none() { state.status.clear(); }
            let cfg = crate::voice::VoiceConfig::load();
            let mut voice_enqueued = false;
            match chat.runtime.block_on(task) {
                Ok(Ok(res)) => {
                    let badge = format!(
                        "✓ 语音识别 [{} · {:.1}s · {}ms{}]",
                        res.detected_language,
                        res.audio_ms as f32 / 1000.0,
                        res.stt_ms,
                        if res.polished { " · 精校" } else { "" }
                    );
                    // 1. Check `<10ms` Lyonfall colloquial reflex & barge-in first!
                    // A transcript with missing clauses is incomplete: acting on
                    // it (a desktop reflex) or sending it without the user reading
                    // the notice would act on speech that was never heard. The
                    // text goes to the draft for confirmation instead.
                    let incomplete = res.notice.is_some();
                    let overlapped_tts = voice_live
                        && voice_capture_overlapped_tts(
                            voice_stt_tts_epoch,
                            crate::voice_daemon::tts_epoch(),
                        );
                    let reflex = if voice_reflex_allowed_for_capture(&cfg, voice_live, incomplete, overlapped_tts) {
                        crate::desktop::match_reflex(&res.text)
                    } else {
                        None
                    };
                    match reflex {
                        Some(crate::desktop::ReflexIntent::BargeInStop) => {
                            crate::voice_daemon::stop_speaking();
                            if running.is_some() || peer.remote_busy() {
                                cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
                            }
                            out.restore()?;
                            line(&mut out, &format!("⚡ 语音打断（{}）：已停止当前任务与播报。", res.text))?;
                        }
                        Some(crate::desktop::ReflexIntent::ExitLiveMode) => {
                            voice_live = false;
                            cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                            restore_voice_draft_base(&mut state, &mut voice_draft_base);
                            crate::voice_daemon::stop_speaking();
                            out.restore()?;
                            line(&mut out, "✓ 已退出连续实时语音对话（/voice live）。")?;
                        }
                        Some(intent) => {
                            out.restore()?;
                            match crate::desktop::execute_reflex(&intent) {
                                Ok(outcome) => {
                                    line(&mut out, &format!("⚡ 反射执行 [{}ms]（{}）：{}", outcome.elapsed_ms, res.text, outcome.summary))?;
                                    if cfg.speak_replies {
                                        if voice_live {
                                            if let Some(rec) = voice_rec.take() {
                                                rec.cancel();
                                            }
                                            cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                                            restore_voice_draft_base(&mut state, &mut voice_draft_base);
                                        }
                                        crate::voice_daemon::speak_async(&outcome.summary);
                                    }
                                }
                                Err(e) => failure(&mut out, &format!("反射执行失败（{}）：{e}", res.text))?,
                            }
                        }
                        None if overlapped_tts => {
                            // Unconditionally discard captures overlapping reply TTS regardless
                            // of text length (never trigger reflex, busy steer, idle autosend, or draft).
                        }
                        None => {
                            let turn_busy = running.is_some() || peer.remote_busy();
                            let tts_speaking = crate::voice_daemon::is_speaking();
                            let echo_ms = if tts_speaking {
                                Some(0)
                            } else {
                                crate::voice_daemon::ms_since_tts_stop()
                            };
                            if voice_live && turn_busy && !incomplete {
                                crate::voice_daemon::stop_speaking();
                                if voice_live_should_steer(voice_live, turn_busy, incomplete, overlapped_tts, &res.text, echo_ms) {
                                    out.restore()?;
                                    let shown = res.notice.as_deref().map(|n| format!("{} {n}", res.text)).unwrap_or_else(|| res.text.clone());
                                    line(&mut out, &format!("{badge} · 🎙 {shown}"))?;
                                    match submit_steer(
                                        &mut out,
                                        &mut state,
                                        running.as_ref(),
                                        &mut peer,
                                        res.text.clone(),
                                        crate::engine::SteeringSource::Voice,
                                        false,
                                    )? {
                                        SteerOutcome::Accepted => {
                                            if let Some(active) = &running {
                                                state.status = active.status_label(queue.len());
                                            }
                                        }
                                        SteerOutcome::Closed => {
                                            enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, res.text)?;
                                            voice_enqueued = true;
                                        }
                                        SteerOutcome::Failed => {}
                                    }
                                }
                            } else if voice_idle_should_autosend(
                                &cfg,
                                voice_live,
                                running.is_some(),
                                peer.is_attached(),
                                incomplete,
                                &res.text,
                                tts_speaking,
                                overlapped_tts,
                                echo_ms,
                            ) {
                                out.restore()?;
                                let shown = res.notice.as_deref().map(|n| format!("{} {n}", res.text)).unwrap_or_else(|| res.text.clone());
                                line(&mut out, &format!("{badge} · {shown}"))?;
                                enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, res.text)?;
                                voice_enqueued = true;
                            } else if !(voice_live && (tts_speaking || overlapped_tts || is_voice_echo_artifact(&res.text, echo_ms))) {
                                apply_live_voice_transcription(&mut state, &res, &badge);
                            }
                        }
                    }
                }
                Ok(Err(e)) => {
                    if !voice_live {
                        out.restore()?;
                        failure(&mut out, &e.to_string())?;
                    }
                }
                Err(e) => {
                    out.restore()?;
                    failure(&mut out, &e.to_string())?;
                }
            }
            // In continuous `/voice live` mode, immediately rearm mic (idle or busy) when TTS
            // is silent and past the acoustic echo-guard window so continuous mid-turn voice
            // steering works for multiple consecutive instructions without falling back to draft.
            if voice_live_can_rearm(
                voice_live,
                voice_rec.is_some(),
                voice_stt.is_some(),
                state.has_modal_or_menu(),
                crate::voice_daemon::is_speaking(),
                crate::voice_daemon::ms_since_tts_stop(),
            ) {
                if voice_capture_ready(&cfg, Some(&chat.engine.model()))
                    && let Ok(rec) = crate::voice::LiveRecorder::start(&cfg)
                {
                    voice_tick = 0;
                    cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
                    voice_rec = Some(rec);
                } else {
                    voice_live = false;
                }
            }
            redraw = true;
            if voice_enqueued {
                input_changed = true;
                continue;
            }
            }
        }
        // Continuous `/voice live` auto-rearm (both busy mid-turn steering and idle) once TTS
        // finishes and the acoustic echo-guard window clears.
        if voice_live_can_rearm(
            voice_live,
            voice_rec.is_some(),
            voice_stt.is_some(),
            state.has_modal_or_menu(),
            crate::voice_daemon::is_speaking(),
            crate::voice_daemon::ms_since_tts_stop(),
        ) {
            let cfg = crate::voice::VoiceConfig::load();
            if !voice_capture_ready(&cfg, Some(&chat.engine.model())) {
                voice_live = false;
            } else if let Ok(rec) = crate::voice::LiveRecorder::start(&cfg) {
                voice_tick = 0;
                cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                restore_voice_draft_base(&mut state, &mut voice_draft_base);
                voice_rec = Some(rec);
                redraw = true;
            }
        }
        if poll_voice_install(&mut out, &mut voice_install, &chat.runtime)? {
            redraw = true;
        }
        // Panel keystrokes can persist changes before an Action is returned.
        if peer.remote_busy() {
            state.permissions = None;
            state.mcp = None;
        }
        state.turn_active = running.is_some() || peer.remote_busy();
        if !state.turn_active && (!state.task_steps.is_empty() || !state.checklist.is_empty()) {
            state.task_steps.clear();
            state.checklist.clear();
            redraw = true;
        }
        if redraw && !settling_inline_resize {
            if running.is_none() {
                state.idle = idle_status(crate::idle_label(Some(chat)), &chat.settings.sandbox_status());
            }
            if let Some(top) = state.scroll
                && std::mem::take(&mut out.dirty)
            {
                out.new_output = true;
                let (_, rows) = terminal::size()?;
                let avail = usize::from(rows.saturating_sub(FOOTER));
                let anchored_top = state
                    .scroll_anchor
                    .and_then(|a| anchor_to_row(&out, a))
                    .unwrap_or_else(|| top.saturating_sub(std::mem::take(&mut out.evicted_rows)));
                out.evicted_rows = 0;
                state.scroll = scrolled(transcript_rows(&out), avail, Some(anchored_top), 0);
                if let Some(top) = state.scroll {
                    state.scroll_anchor = viewport_top_anchor(&out, top);
                    draw_scroll_with_selection(&mut out, top, rows, state.selection)?;
                } else {
                    state.scroll_anchor = None;
                    state.selection = None;
                    out.held = false;
                    repaint(&mut out, &mut state)?;
                }
            }
            let streaming_inline = out.inline
                && !out.pinned_dock
                && running.is_some()
                && reply.started
                && state.draft.is_empty()
                && state.approval.is_none()
                && state.question.is_none()
                && state.picker.is_none()
                && state.connect.is_none()
                && state.mcp.is_none()
                && state.permissions.is_none()
                && state.search.is_none()
                && !state.update.prompting()
                && !state.board.active()
                && !state.activity.has_subagents();
            if streaming_inline {
                out.flush()?;
            } else { draw_input_row(&mut out, &mut state)?; }
            let loading_now = state.connect.as_ref().is_some_and(Connect::discovering)
                || state.mcp.as_ref().is_some_and(McpPanel::loading);
            loading_throttle.mark_drawn(loading_now, std::time::Instant::now());
        }
        input_changed = false;
        let wait = if running.is_some() {
            8
        } else if voice_rec.is_some() || voice_stt.is_some() || voice_install.pending().is_some() {
            40
        } else if state.activity.has_live() {
            100
        } else if peer.remote_busy() {
            16
        } else if peer.is_attached() {
            50
        } else if state.connect.as_ref().is_some_and(Connect::discovering)
            || state.mcp.as_ref().is_some_and(McpPanel::loading)
        {
            LOADING_POLL_MS
        } else {
            200
        };
        let wait = if let Some(until) = inline_resize_until {
            wait.min(
                u64::try_from(until.saturating_duration_since(std::time::Instant::now()).as_millis()).unwrap_or(wait).max(1),
            )
        } else {
            wait
        };
        // No later than the next timer, so a fired prompt goes out on time.
        let wait = schedule.next_deadline().map_or(wait, |deadline| {
            wait.min(
                u64::try_from(deadline.saturating_duration_since(std::time::Instant::now()).as_millis()).unwrap_or(wait),
            )
            .max(1)
        });
        input.guard(state.approval.is_some() || state.question.is_some() || state.update.prompting());
        let Some(event) = input.next(wait)? else {
            continue;
        };
        input_changed = !match &event {
            Event::FocusGained | Event::FocusLost => true,
            Event::Key(KeyEvent { kind: KeyEventKind::Release, .. }) => true,
            Event::Mouse(m) => {
                if !out.inline
                    && matches!(m.kind, MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left))
                {
                    false
                } else {
                    matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Up(_) | MouseEventKind::Drag(_))
                }
            }
            _ => false,
        };
        if let Event::Resize(cols, rows) = event {
            let (cols, rows) = terminal::size().unwrap_or((cols, rows));
            // The event may carry a grid the poll above already repainted, or one the
            // poll catches on the next pass: only a grid the screen has not drawn for
            // does anything, so neither path repaints twice.
            if grid_changed(&out, cols, rows) {
                resized(&mut out, &mut state, cols, rows, color)?;
                if out.inline && !out.pinned_dock {
                    inline_resize_until = Some(std::time::Instant::now() + INLINE_RESIZE_QUIET);
                }
            }
        } else if input_changed { inline_resize_until = None; }
        let scrolled = state.scroll.is_some();
        let highlighted = state.approval_selected;
        let action = include!("live/action.rs");
        if let Action::Scroll(rows) = action {
            if rows < 0 && state.scroll == Some(0) && !out.inline {
                let _ = load_older_history_page(&mut out, chat, &mut state, 20);
            }
            scroll_by(&mut out, &mut state, rows)?;
            continue;
        }
        if scrolled && state.scroll.is_none() {
            state.scroll_anchor = None;
            state.selection = None;
            out.held = false;
            repaint(&mut out, &mut state)?;
        }
        if matches!(action, Action::None) { continue; }
        close_menu(&mut out, &mut state)?;
        out.restore()?;
        let status = matches!(action, Action::Run(Command::Status))
            || matches!(&action, Action::Preview(text) if matches!(state.parse(text), Some((Command::Status, _))));
        if status && (reply.started || !reply.thought_text.is_empty()) {
            // Status is out-of-band: separate its output without closing an open Markdown fence
            // or flushing a thought that has not received its Thought event yet.
            if reply.started && (!reply.edge.is_empty() || !reply.newline) {
                transcript(&mut out, &reply.edge)?;
                reply.edge.clear();
                reply.newline = true;
            }
        } else {
            reply.finish(&mut out)?;
        }
        let mut exiting = false;
        let busy = running.is_some() || !queue.is_empty();
        // Timer and voice submissions can create a session between key events.
        let action_scope = ScheduleScope::of(chat);
        let mut reset_workspace = false;
        let result: Result<()> = include!("live/result.rs");
        if let Err(error) = result { failure(&mut out, &error.to_string())?; }
        state.tools.clone_from(&chat.settings.tools);
        state.mentions = None;
        // `/cd`, `/project`, `/new`, `/resume`, `/continue`, `/fork` moved the
        // session or workspace: drop scheduled prompts bound to the old context.
        let next_scope = ScheduleScope::of(chat);
        if reset_workspace || next_scope != last_scope || next_scope != action_scope {
            state.checklist.clear();
            state.task_steps.clear();
            if let Some(id) = &chat.id && let Ok(history) = chat.runtime.block_on(chat.store.load(id)) {
                state.restore_checklist(chat, &history);
            }
            let cancelled = schedule.cancel_except((!reset_workspace).then_some(&next_scope));
            if cancelled > 0 {
                line(&mut out, &crate::t!("已取消 {count} 个原会话定时任务。", count = cancelled))?;
            }
            last_scope = next_scope;
        }
        // `/cd` and `/project` moved the session: the project's commands and skills
        // are the new directory's from the next keystroke on.
        if state.catalog.root != chat.settings.root {
            state.catalog = Catalog::load(&chat.settings.root, chat.settings.tools.as_ref());
        }
        if exiting {
            for (_, bg) in background_runs.drain() {
                if let Some(active) = &bg.running { let _ = active.job.try_cancel(); }
                drop(bg);
            }
            drop(running);
            line(&mut out, crate::t!("已退出。"))?;
            out.flush()?;
            return Ok(());
        }
    }
}
