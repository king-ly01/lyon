// Part action of `live.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

match event {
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
        }
