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
        let action = match event {
            // While recording or transcribing, Alt+V / F8 (including OS key-repeat when
            // held or pressed repeatedly) ONLY keeps the active capture and never
            // stops/restarts it or opens another recording. Enter finishes, Esc cancels
            // the recording or a pending transcription, unless a dialog owns the key.
            Event::Key(key)
                if voice_capture_key_action(&state, &key, voice_rec.is_some(), voice_stt.is_some()).is_some() =>
            {
                let outcome = handle_voice_key_event(
                    &mut state,
                    &key,
                    &mut voice_rec,
                    voice_stt.is_some(),
                    &mut voice_draft_base,
                    &mut voice_gate,
                );
                match outcome {
                    VoiceKeyOutcome::Consumed | VoiceKeyOutcome::NotHandled => {}
                    VoiceKeyOutcome::CancelledRecording => {
                        crate::voice_daemon::stop_speaking();
                        cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                        voice_live = false;
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        line(&mut out, "已取消语音录音（已退出连续语音模式）。")?;
                        input_changed = true;
                    }
                    VoiceKeyOutcome::CancelledTranscription => {
                        if let Some(t) = voice_stt.take() { t.abort(); }
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        line(&mut out, "已取消语音识别。")?;
                        input_changed = true;
                    }
                    VoiceKeyOutcome::FinishFailed(e) => {
                        crate::voice_daemon::stop_speaking();
                        cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        failure(&mut out, &e)?;
                        input_changed = true;
                    }
                    VoiceKeyOutcome::Finished { samples, token } => {
                        crate::voice_daemon::stop_speaking();
                        let cfg = crate::voice::VoiceConfig::load();
                        let model = chat.engine.model();
                        let ws = chat.settings.root.clone();
                        if voice_stop_action(voice_stream.committed_count(), voice_preview.is_some()) == VoiceStopAction::FinalizeStream {
                            state.status = format!("◌ 正在收尾语音识别 [{}]… (Esc 取消)", cfg.lang_badge());
                            let cfg2 = cfg.clone();
                            let pending = voice_preview.take();
                            let session = std::mem::take(&mut voice_stream);
                            voice_stt_tts_epoch = voice_rec_tts_epoch;
                            voice_stt_token = token;
                            voice_stt = Some(chat.runtime.spawn(async move {
                                voice_stream_finish(session, pending, samples, cfg2, Some(model), Some(ws)).await
                            }));
                        } else {
                            state.status = format!("◌ 正在高精度识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                            cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                            voice_stt_tts_epoch = voice_rec_tts_epoch;
                            voice_stt_token = token;
                            voice_stt = Some(chat.runtime.spawn(async move {
                                crate::voice::transcribe_pcm(samples, &cfg, Some(&model), Some(&ws)).await
                            }));
                        }
                        input_changed = true;
                    }
                }
                Action::None
            }
            Event::Key(key)
                if key.kind == KeyEventKind::Press
                    && !state.has_modal_or_menu()
                    && matches!(key.code, KeyCode::Char('l' | 'L'))
                    && key.modifiers.contains(KeyModifiers::ALT) =>
            {
                Action::Preview("/voice live".into())
            }
            Event::Key(key)
                if matches!(
                    voice_key_route(voice_rec.is_some(), voice_stt.is_some(), &state, &key),
                    Some(VoiceKeyRoute::StartRecording)
                ) =>
            {
                Action::Preview("/voice record".into())
            }
            Event::Key(key) if key.code == KeyCode::Char('o')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && key.kind == KeyEventKind::Press => { Action::Preview("/verbose".into()) }
            Event::Key(key)
                if key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.kind != KeyEventKind::Release =>
            {
                if state.update.prompting() {
                    state.update = StartupUpdate::Done;
                    continue;
                }
                if state.approval.is_none() && (state.mcp.take().is_some() || state.permissions.take().is_some()) {
                    state.selected = 0;
                    continue;
                }
                if let Some(rec) = voice_rec.take() {
                    rec.cancel();
                    voice_gate.cancel();
                    cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
                    voice_live = false;
                    crate::voice_daemon::stop_speaking();
                    if running.is_none() { state.status.clear(); }
                    out.restore()?;
                    line(&mut out, "已取消语音录音。")?;
                    continue;
                }
                if crate::voice_daemon::is_speaking() {
                    crate::voice_daemon::stop_speaking();
                    continue;
                }
                if let Some(task) = voice_stt.take() {
                    task.abort();
                    voice_gate.cancel();
                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
                    if running.is_none() { state.status.clear(); }
                    out.restore()?;
                    line(&mut out, "已取消语音识别。")?;
                    continue;
                }
                if running.is_some() || peer.remote_busy() {
                    cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, false)?;
                    continue;
                }
                if state.mcp.take().is_some() || state.permissions.take().is_some() {
                    state.selected = 0;
                    continue;
                }
                if let Some(task) = discovery.take() {
                    task.abort();
                    to_bottom(&mut out, &mut state)?;
                    close_menu(&mut out, &mut state)?;
                    out.restore()?;
                    line(&mut out, crate::t!("已取消 MCP 发现。"))?;
                    continue;
                }
                if state.connect.take().is_some() {
                    state.selected = 0;
                    continue;
                }
                if let Some(picker) = state.picker.take() {
                    state.close_picker(picker);
                    continue;
                }
                if state.search.take().is_some() { continue; }
                state.handle_ctrl_c_idle()
            }
            Event::Key(key)
                if key.code == KeyCode::Esc
                    && key.kind != KeyEventKind::Release
                    && !state.has_modal_or_menu()
                    && (running.is_some() || peer.remote_busy()) =>
            {
                cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
                Action::None
            }
            Event::Key(key) => {
                let asked = (!color && state.question.is_some()).then(|| {
                    (
                        state.question_selected,
                        state.question_rows(),
                        state.question_input.clone(),
                    )
                });
                let was_slash = state.draft.starts_with('/');
                let action = state.key(key);
                // The `/` menu opens on a `/` typed, recalled from history, or filled in by
                // a picker: the catalog is reread once for that opening, never per keystroke.
                state.reread_on_slash_open(was_slash, &chat.settings.root, chat.settings.tools.as_ref());
                if let Some(id) = state.board.cancel.take()
                    && let Some(active) = &running
                {
                    active.job.cancel_agent(id);
                }
                if let Some(approval) = state.approval.as_ref()
                    && !color
                    && state.approval_selected != highlighted
                {
                    // The plain transcript cannot redraw the list, so the row the
                    // highlight moved to is printed instead.
                    let choices = approval_choices(
                        approval.name.starts_with("mcp__"),
                        approval.rule.as_deref(),
                        approval.once_only,
                        approval.sandbox_choice,
                    );
                    transcript(&mut out, &format!("> {}", choices[state.approval_selected].0))?;
                }
                if let Some((selected, rows, input)) = asked {
                    question_plain_note(&mut out, &state, selected, &rows, input.as_deref(), key.code)?;
                }
                action
            }
            Event::Mouse(_) if state.approval.is_some() || state.question.is_some() || state.update.prompting() => {
                Action::None
            }
            Event::Paste(text) => {
                if scrolled { state.scroll = None; }
                // A pasted `/` opens the menu the same way.
                let was_slash = state.draft.starts_with('/');
                state.insert(&text);
                state.reread_on_slash_open(was_slash, &chat.settings.root, chat.settings.tools.as_ref());
                Action::None
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                if state.menu_rows > 0
                    && state.prompt_top.is_some_and(|top| {
                        mouse.row >= top && mouse.row < top + state.menu_rows
                    })
                {
                    click_completion(&mut state, mouse.column, mouse.row)?;
                } else if !out.inline && state.scrollable {
                    let (_, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
                    begin_mouse_selection(&mut out, &mut state, rows, mouse.column, mouse.row)?;
                } else { click_completion(&mut state, mouse.column, mouse.row)?; }
                Action::None
            }
            Event::Mouse(mouse)
                if !out.inline
                    && state.scrollable
                    && mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                    && state.selection.is_some_and(|s| s.dragging) =>
            {
                let (_, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
                let avail = usize::from(rows.saturating_sub(FOOTER));
                if avail > 0 {
                    let mut top = state.scroll.unwrap_or_else(|| transcript_rows(&out).saturating_sub(avail));
                    if mouse.row == 0 {
                        if top == 0 {
                            let _ = load_older_history_page(&mut out, chat, &mut state, 20);
                            top = state.scroll.unwrap_or(0);
                        }
                        top = top.saturating_sub(2);
                    } else if usize::from(mouse.row) >= avail.saturating_sub(1) {
                        let max_top = transcript_rows(&out).saturating_sub(avail);
                        top = top.saturating_add(2).min(max_top);
                    }
                    state.scroll = Some(top);
                    state.scroll_anchor = viewport_top_anchor(&out, top);
                    out.held = true;
                    let clamped_row = mouse.row.min(avail.saturating_sub(1) as u16);
                    if let Some(anchor) = screen_pos_to_anchor(&out, top, mouse.column, clamped_row)
                        && let Some(sel) = state.selection.as_mut()
                    {
                        sel.end = anchor;
                    }
                    draw_scroll_with_selection(&mut out, top, rows, state.selection)?;
                }
                Action::None
            }
            Event::Mouse(mouse)
                if !out.inline
                    && state.scrollable
                    && mouse.kind == MouseEventKind::Up(MouseButton::Left)
                    && state.selection.is_some_and(|s| s.dragging) =>
            {
                let (_, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
                let avail = usize::from(rows.saturating_sub(FOOTER));
                let top = state.scroll.unwrap_or_else(|| transcript_rows(&out).saturating_sub(avail));
                if let Some(mut sel) = state.selection {
                    sel.dragging = false;
                    if sel.start != sel.end {
                        let text = extract_selection_text(&out, sel);
                        if !text.is_empty() {
                            let _ = clipboard(&mut out, &text);
                            let chars = text.chars().count();
                            state.ephemeral_hint = Some((
                                crate::t!("已自动复制选区（{chars} 字符）", chars = chars),
                                std::time::Instant::now(),
                            ));
                        }
                        state.selection = Some(sel);
                    } else { state.selection = None; }
                    draw_scroll_with_selection(&mut out, top, rows, state.selection)?;
                }
                Action::None
            }
            Event::Mouse(mouse)
                if state.scrollable
                    && alt_mouse_enabled()
                    && matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) =>
            {
                Action::Scroll(if mouse.kind == MouseEventKind::ScrollUp { -WHEEL_ROWS } else { WHEEL_ROWS })
            }
            _ => Action::None,
        };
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
        let result: Result<()> = (|| {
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
        })();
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
