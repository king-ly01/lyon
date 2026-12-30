#[allow(unused_imports)]
use super::*;

pub(crate) fn draw_scroll_with_selection(
    out: &mut Screen<impl Write>,
    top: usize,
    rows: u16,
    selection: Option<Selection>,
) -> io::Result<()> {
    let avail = usize::from(rows.saturating_sub(FOOTER));
    if avail == 0 { return Ok(()); }
    let norm_sel = selection.and_then(|s| {
        if s.start == s.end {
            None
        } else if s.start <= s.end {
            Some((s.start, s.end))
        } else { Some((s.end, s.start)) }
    });
    let hide_gutter = out.hides_gutter();
    queue!(out.writer, cursor::Hide)?;
    for y in 0..avail {
        queue!(out.writer, cursor::MoveTo(0, y as u16), Clear(ClearType::CurrentLine))?;
    }
    let mut row = 0;
    let bottom = top.saturating_add(avail);
    for (i, line) in out.lines.iter().enumerate() {
        if row >= bottom { break; }
        let count = out.row_count(i);
        if row + count > top && count != 0 {
            let skip = top.saturating_sub(row);
            let stop = bottom - row;
            let abs = out.base + i;
            let line_selected = norm_sel.and_then(|(s, e)| {
                if abs < s.line_abs || abs > e.line_abs {
                    None
                } else {
                    Some((if abs == s.line_abs { s.byte } else { 0 }, if abs == e.line_abs { e.byte } else { usize::MAX }))
                }
            });
            queue!(out.writer, cursor::MoveTo(0, row.saturating_sub(top) as u16))?;
            if let Some((sel_lo, sel_hi)) = line_selected {
                let view = scroll_line(line, count, hide_gutter);
                let plain = view.display();
                let mut start = 0;
                let mut end = plain.len();
                if skip != 0 || stop < count {
                    let mut index = 0;
                    measure(plain, out.width, 0, |offset| {
                        index += 1;
                        if index == skip { start = offset; }
                        if index == stop { end = offset; }
                    });
                }
                let slice = &plain[start..end];
                let lo = sel_lo.saturating_sub(view.gutter).saturating_sub(start).min(slice.len());
                let hi = sel_hi.saturating_sub(view.gutter).saturating_sub(start).min(slice.len());
                write!(out.writer, "{}\x1b[0m", highlight_plain_span(slice, lo, hi))?;
            } else {
                let mut start = 0;
                let mut end = line.len() - usize::from(line.ends_with('\n'));
                if skip != 0 || stop < count {
                    let mut index = 0;
                    measure(line, out.width, 0, |offset| {
                        index += 1;
                        if index == skip { start = offset; }
                        if index == stop { end = offset; }
                    });
                }
                // Position once per logical line: cursor motion between its rows breaks selection.
                let text = &line[start..end];
                // In compact history, omit only the display gutter of unwrapped prose,
                // whether or not a selection is active, so dragging never shifts text.
                let text = if hide_gutter && count == 1 {
                    text.strip_prefix(crate::render::PROSE_GUTTER)
                        .unwrap_or(text)
                } else {
                    text
                };
                write!(out.writer, "{}{}\x1b[0m", style_at(line, start), text)?;
                if line.contains("\x1b]8;") { write!(out.writer, "\x1b]8;;\x1b\\")?; }
            }
        }
        row += count;
    }
    Ok(())
}

pub(crate) fn handle_desktop_local<W: Write>(out: &mut Screen<W>, argument: &str) -> Result<()> {
    let arg = argument.trim();
    let (sub, rest) = split(arg);
    match sub.to_ascii_lowercase().as_str() {
        "" | "status" | "observe" => {
            let obs = crate::desktop::observe_screen(rest.eq_ignore_ascii_case("--image") || rest.eq_ignore_ascii_case("image"));
            line(out, &format!(
                "Lyonfall 原生桌面感知 [{} · frame #{} · {} · {}ms]",
                obs.platform,
                obs.frame_seq,
                if obs.frame_changed { "画面已更新" } else { "画面无变化" },
                obs.elapsed_ms
            ))?;
            for l in obs.ui_summary.lines() {
                line(out, l)?;
            }
            if let Some(ref p) = obs.screenshot_path {
                line(out, &format!("截图已保存：{p}"))?;
            }
            line(out, "子命令：/desktop windows · /desktop observe [image] · /desktop reflex <口语指令> · /desktop note <内容>")?;
        }
        "windows" | "list" => {
            let wins = crate::desktop::list_windows();
            if wins.is_empty() {
                line(out, "未检测到可见桌面窗口（无头 SSH 环境正常）。")?;
            } else {
                line(out, &format!("可见桌面窗口（共 {} 个）：", wins.len()))?;
                for w in wins.iter().take(20) {
                    line(out, &format!("  {}. [{}] {}", w.index, w.process, w.title))?;
                }
            }
        }
        "note" => {
            if rest.trim().is_empty() {
                line(out, &format!("本地笔记路径：{}（用法：/desktop note <内容>）", crate::desktop::notes_file_path().display()))?;
            } else {
                let path = crate::desktop::save_local_note(rest.trim())?;
                line(out, &format!("✓ 已保存笔记到 {}：{}", path.display(), rest.trim()))?;
            }
        }
        "reflex" => {
            if rest.trim().is_empty() {
                line(out, "用法：/desktop reflex <自然语言指令>（如：往下翻一页 / 列出窗口 / 看看屏幕 / 记一下 明天开会）")?;
            } else if let Some(intent) = crate::desktop::match_reflex(rest.trim()) {
                match crate::desktop::execute_reflex(&intent) {
                    Ok(outcome) => line(out, &format!("⚡ 反射执行 [{}ms]：{}", outcome.elapsed_ms, outcome.summary))?,
                    Err(e) => failure(out, &e.to_string())?,
                }
            } else {
                line(out, &format!("「{}」不属于本地毫秒反射规则，将交由 Lyon 智能体规划执行。", rest.trim()))?;
            }
        }
        _ => {
            if let Some(intent) = crate::desktop::match_reflex(arg) {
                match crate::desktop::execute_reflex(&intent) {
                    Ok(outcome) => line(out, &format!("⚡ 反射执行 [{}ms]：{}", outcome.elapsed_ms, outcome.summary))?,
                    Err(e) => failure(out, &e.to_string())?,
                }
            } else {
                line(out, "用法：/desktop [windows | observe [image] | reflex <口语指令> | note <内容>]")?;
            }
        }
    }
    Ok(())
}

pub(crate) fn local_voice_selection(previous: &crate::voice::VoiceConfig, id: &str) -> crate::voice::VoiceConfig {
    crate::voice::VoiceConfig {
        schema_version: crate::voice::VOICE_SCHEMA_VERSION,
        source: "local".into(), native_model: id.into(), model: id.into(), backend: "local".into(),
        local_engine: "native".into(), external_profile: String::new(),
        base_url: String::new(), api_key: String::new(),
        local_model_path: String::new(), local_http_url: String::new(), ..previous.clone()
    }
}

pub(crate) fn voice_native_ready(id: &str) -> bool {
    crate::voice::sherpa_bin_path().is_some() && crate::voice::native_model_dir(id).is_some()
}

/// Whether the streaming state belongs to a capture that no longer has a
/// recorder (live mode switched off from `/voice`, a barge-in, a failed device):
/// it must then be reset here, or the next recording inherits its clauses and
/// cursor offsets. A recorder always implies its stream is current.
pub(crate) fn voice_stream_orphaned(rec_present: bool, stream_on: bool) -> bool {
    stream_on && !rec_present
}

pub(crate) fn voice_stop_action(committed: usize, preview_pending: bool) -> VoiceStopAction {
    if committed > 0 || preview_pending {
        VoiceStopAction::FinalizeStream
    } else {
        VoiceStopAction::FinalizePlain
    }
}

pub(crate) fn spawn_voice_preview<F>(runtime: &tokio::runtime::Handle, future: F) -> PendingVoiceTick
where
    F: std::future::Future<Output = (crate::voice::StreamSession, Option<crate::voice::StreamStep>)>
        + Send
        + 'static,
{
    let task = runtime.spawn(future);
    let guard = AbortOnDrop::new(&task);
    (task, guard)
}

/// Decodes a clause the warm path could not handle with the full engine, in the
/// background, for the placeholder `StreamStep::fallback` left in the session.
/// `None` (no model, or no usable text) keeps the placeholder empty. `runtime` is
/// the handle of the runtime that owns the task: the terminal loop is synchronous
/// and has no runtime entered, so `tokio::spawn` would panic there.
pub(crate) fn spawn_clause_fallback(
    runtime: tokio::runtime::Handle,
    pcm: Vec<i16>,
    cfg: &crate::voice::VoiceConfig,
    model: Option<&crate::model::Model>,
    ws: Option<&std::path::Path>,
) -> Option<tokio::task::JoinHandle<Option<String>>> {
    let model = model?;
    let model = model.clone();
    let cfg = cfg.clone();
    let ws = ws.map(std::path::Path::to_path_buf);
    Some(runtime.spawn(async move {
        let res = crate::voice::transcribe_pcm(pcm, &cfg, Some(&model), ws.as_deref()).await.ok()?;
        let text = crate::voice::filter_hallucination(&res.text).unwrap_or(res.text);
        (!text.trim().is_empty()).then_some(text)
    }))
}

pub(crate) fn spawn_clause_polish(
    model: Option<&crate::model::Model>,
    clause: &str,
    cfg: &crate::voice::VoiceConfig,
    ws: Option<&std::path::Path>,
) -> Option<tokio::task::JoinHandle<Option<String>>> {
    let model = model?;
    if !crate::voice::polish_allowed(cfg, model) {
        return None;
    }
    let client = model
        .configure_client(reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)))
        .build()
        .ok()?;
    let model = model.clone();
    let cfg = cfg.clone();
    let ws = ws.map(std::path::Path::to_path_buf);
    let clause = clause.to_owned();
    let epoch = crate::voice::current_policy_epoch();
    Some(tokio::spawn(async move {
        crate::voice::polish_clause_async_at(&client, &model, &clause, &cfg, ws.as_deref(), epoch).await
    }))
}

#[cfg(test)]
pub(crate) fn voice_config_ready_resolving(
    cfg: &crate::voice::VoiceConfig,
    native_ready: impl Fn(&str) -> bool,
    external_ready: impl Fn(&crate::voice::VoiceConfig) -> bool,
) -> bool {
    if cfg.needs_initial_setup() {
        return false;
    }
    if cfg.source.eq_ignore_ascii_case("external") || !cfg.base_url.trim().is_empty() {
        return external_ready(cfg);
    }
    if cfg.source.eq_ignore_ascii_case("local") {
        return native_ready(crate::voice::preferred_native_model_id(cfg));
    }
    false
}

pub(crate) fn voice_capture_ready(
    cfg: &crate::voice::VoiceConfig,
    active_model: Option<&crate::model::Model>,
) -> bool {
    voice_capture_ready_with(
        cfg,
        crate::voice::voice_local_capture_ready,
        crate::voice::voice_external_route_available,
        active_model.is_some(),
    )
}

pub(crate) fn voice_config_summary(cfg: &crate::voice::VoiceConfig) -> String {
    if cfg.needs_initial_setup() {
        return "尚未配置".to_owned();
    }
    if cfg.source.eq_ignore_ascii_case("external") && cfg.external_configured() {
        let profile = if cfg.external_profile.trim().is_empty() {
            "自定义地址"
        } else {
            cfg.external_profile.as_str()
        };
        let model = if cfg.model.trim().is_empty() {
            String::new()
        } else {
            format!(" · {}", cfg.model)
        };
        return format!("外部({profile}{model})");
    }
    if cfg.source.eq_ignore_ascii_case("local") {
        let id = crate::voice::preferred_native_model_id(cfg);
        return format!("本地({id}{})", if voice_native_ready(id) { "" } else { " · 未就绪" });
    }
    if !cfg.base_url.trim().is_empty() {
        return "外部(自定义地址)".to_owned();
    }
    cfg.source.clone()
}

pub(crate) fn voice_config_picker(_cfg: &crate::voice::VoiceConfig, pending: Option<&str>) -> Picker {
    let spec = &crate::voice::NATIVE_MODELS[0];
    let ready = voice_native_ready(spec.id);
    let status = if pending == Some(spec.id) {
        "后台下载中"
    } else if ready {
        "已安装 · 离线可用"
    } else {
        "未安装 · 选中后后台下载"
    };
    let items = vec![Choice {
        key: format!("setup {}", spec.id),
        label: format!("内置 {} [{}]", spec.id, status),
        note: format!("~{} MiB · {}", spec.size_mb, spec.label),
        search: format!("local 本地 setup {} {}", spec.id, spec.label),
    }];
    Picker {
        kind: Pick::Setting("/voice", "语音模型配置"),
        query: String::new(),
        subtitle: "Lyon 只内置一个离线语音模型；无需选择，安装即用".into(),
        items,
    }
}

/// Restores `state.draft` back to the pre-recording draft captured in `base`
/// (on cancellation, or right before inserting finalized transcription text so
/// live preview and final transcript can never duplicate).
pub(crate) fn restore_voice_draft_base(state: &mut State, base: &mut Option<String>) {
    if let Some(saved) = base.take() {
        state.draft = saved;
        state.cursor = state.draft.len();
    }
}

impl VoiceTranscriptGate {
    pub(crate) fn issue(&mut self) -> u64 {
        self.epoch
    }

    pub(crate) fn cancel(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub(crate) fn accepts(&self, token: u64) -> bool {
        token == self.epoch
    }
}

pub(crate) fn handle_voice_key_event<S: VoiceCaptureSlot>(
    state: &mut State,
    key: &KeyEvent,
    capture: &mut S,
    stt_pending: bool,
    draft_base: &mut Option<String>,
    gate: &mut VoiceTranscriptGate,
) -> VoiceKeyOutcome {
    match voice_capture_key_action(state, key, capture.has_recording(), stt_pending) {
        Some(VoiceKeyAction::IgnoreShortcut) => VoiceKeyOutcome::Consumed,
        Some(VoiceKeyAction::FinishCapture) => match capture.finish_recording() {
            Ok(samples) => VoiceKeyOutcome::Finished {
                samples,
                token: gate.issue(),
            },
            Err(error) => {
                gate.cancel();
                restore_voice_draft_base(state, draft_base);
                VoiceKeyOutcome::FinishFailed(error.to_string())
            }
        },
        Some(VoiceKeyAction::CancelCapture) => {
            capture.cancel_recording();
            gate.cancel();
            restore_voice_draft_base(state, draft_base);
            VoiceKeyOutcome::CancelledRecording
        }
        Some(VoiceKeyAction::CancelTranscription) => {
            gate.cancel();
            restore_voice_draft_base(state, draft_base);
            VoiceKeyOutcome::CancelledTranscription
        }
        None => VoiceKeyOutcome::NotHandled,
    }
}

pub(crate) fn voice_live_can_rearm(
    voice_live: bool,
    has_recorder: bool,
    has_stt: bool,
    has_modal_or_menu: bool,
    tts_speaking: bool,
    ms_since_tts_stop: Option<u64>,
) -> bool {
    voice_live
        && !has_recorder
        && !has_stt
        && !has_modal_or_menu
        && !tts_speaking
        && !ms_since_tts_stop.is_some_and(|ms| ms < VOICE_ECHO_GUARD_MS)
}

/// A desktop reflex acts on speech as heard; with clauses missing the transcript
/// is not what was said, so no reflex fires on it whatever the mode.
pub(crate) fn voice_reflex_allowed(cfg: &crate::voice::VoiceConfig, voice_live: bool, incomplete: bool) -> bool {
    !incomplete && (cfg.reflex_enabled || voice_live)
}

pub(crate) fn apply_live_voice_transcription(
    state: &mut State,
    res: &crate::voice::TranscriptionResult,
    badge: &str,
) {
    // Only recognized speech goes into the draft; a diagnostic about failed
    // clauses is shown in the hint and would otherwise be sent as dictation.
    insert_voice_completion_text(state, &res.text);
    let notice = res.notice.as_deref().map(|n| format!(" · {n}")).unwrap_or_default();
    state.ephemeral_hint = Some((
        format!("{badge}{notice} · 按 Enter 发送（/voice autosend on 或 /voice live 可免提直发）"),
        std::time::Instant::now(),
    ));
}

pub(crate) fn voice_key_route(
    has_recorder: bool,
    has_transcription: bool,
    state: &State,
    key: &KeyEvent,
) -> Option<VoiceKeyRoute> {
    if (has_recorder || has_transcription) && voice_record_shortcut(key) {
        return Some(VoiceKeyRoute::IgnoreShortcut);
    }
    let press = key.kind == KeyEventKind::Press;
    if has_recorder
        && press
        && matches!(key.code, KeyCode::Esc | KeyCode::Enter)
        && !voice_key_yields_to_dialog(state, key)
    {
        return Some(if key.code == KeyCode::Esc {
            VoiceKeyRoute::CancelRecording
        } else {
            VoiceKeyRoute::FinishRecording
        });
    }
    if has_transcription
        && press
        && !voice_key_yields_to_dialog(state, key)
        && voice_esc_cancels(state, true, key)
    {
        return Some(VoiceKeyRoute::CancelTranscription);
    }
    if press
        && !has_recorder
        && !has_transcription
        && !state.has_modal_or_menu()
        && voice_record_shortcut(key)
    {
        return Some(VoiceKeyRoute::StartRecording);
    }
    None
}

pub fn preview(mode: Mode, db: Option<&Path>, color: bool) -> Result<Option<crate::model::Model>> {
    #[cfg(windows)]
    let mut input = windows_input::Input::default();
    #[cfg(not(windows))]
    let mut input = unix_input::Input::default();
    // Register synchronously, before raw mode; poll the notification on the UI tick.
    #[cfg(unix)]
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    #[cfg(unix)]
    let shutdown = runtime.spawn(runtime.block_on(async { crate::platform::terminate() })?);
    #[cfg(unix)]
    let mut job_control = tty::JobControl::new(runtime.handle())?;
    #[cfg(unix)]
    let mut discovery_runtime = Some(runtime);
    #[cfg(windows)]
    let mut discovery_runtime: Option<tokio::runtime::Runtime> = None;
    let mut refresh: Option<tokio::task::JoinHandle<Result<(usize, usize)>>> = None;
    let guard = Terminal::enter(mode, color, false)?;
    let mut out = Screen::new(io::BufWriter::new(io::stdout()), color);
    out.expanded=false;
    out.set_mode(mode);
    out.pinned_dock = mode == Mode::Inline && color && tty::pinned_dock_enabled();
    let mut state = State {
        snapshot: db.is_some(),
        idle: crate::idle_label(None),
        // A snapshot is a read-only viewer with its five commands; a plain preview
        // resolves custom commands and skills of the current directory like a session.
        catalog: if db.is_some() { Catalog::default() } else { Catalog::load(&std::env::current_dir()?, None) },
        ..State::default()
    };
    // Like the live loop, the page opens on a banner the screen can draw again at
    // another width.
    brand(&mut out, &state, None)?;
    let mut voice_rec: Option<crate::voice::LiveRecorder> = None;
    let mut voice_stt: Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>> = None;
    let mut voice_live = false;
    let mut voice_draft_base: Option<String> = None;
    let mut voice_gate = VoiceTranscriptGate::default();
    let mut voice_stt_token: u64 = 0;
    let mut voice_tick: usize = 0;
    let mut voice_install = VoiceInstall::default();
    loop {
        #[cfg(unix)]
        if shutdown.is_finished() { return Err(crate::t!("已终止").into()); }
        #[cfg(unix)]
        job_control.tick(&guard, &mut out, &mut state)?;
        if let Some(rt) = &discovery_runtime
            && refresh.as_ref().is_some_and(|task| task.is_finished())
        {
            out.restore()?;
            match rt.block_on(refresh.take().unwrap())? {
                Ok((refreshed, total)) => line(&mut out, &format!("已刷新 {refreshed} 个供应商，共缓存 {total} 个模型"))?,
                Err(error) => failure(&mut out, &error.to_string())?,
            }
        }
        if let Some(rt) = &discovery_runtime
            && let Some(result) = state.update.poll(rt.handle())
        {
            out.restore()?;
            update_result(&mut out, result)?;
        }
        if let Some(ref rec) = voice_rec {
            if let Some(err) = rec.failed() {
                if let Some(r) = voice_rec.take() { r.cancel(); }
                voice_gate.cancel();
                restore_voice_draft_base(&mut state, &mut voice_draft_base);
                state.status.clear();
                out.restore()?;
                failure(&mut out, &err)?;
            } else if rec.auto_stopped() {
                let r = voice_rec.take().unwrap();
                let cfg = crate::voice::VoiceConfig::load();
                let ws = std::env::current_dir()?;
                if discovery_runtime.is_none() {
                    discovery_runtime = Some(tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?);
                }
                match r.finish() {
                    Ok(samples) => {
                        state.status = format!("◌ 正在高精度识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                        voice_stt_token = voice_gate.issue();
                        voice_stt = Some(discovery_runtime.as_ref().unwrap().spawn(async move {
                            crate::voice::transcribe_pcm(samples, &cfg, None, Some(&ws)).await
                        }));
                    }
                    Err(e) => {
                        voice_gate.cancel();
                        restore_voice_draft_base(&mut state, &mut voice_draft_base);
                        state.status.clear();
                        out.restore()?;
                        failure(&mut out, &e.to_string())?;
                    }
                }
            } else {
                voice_tick = voice_tick.wrapping_add(1);
                let cfg = crate::voice::VoiceConfig::load();
                let secs = rec.elapsed_ms() as f32 / 1000.0;
                let vu = crate::voice::vu_meter(rec.level(), voice_tick);
                state.status = format!("🎙 录音中 [{}] {}  {secs:.1}s · Enter 结束 · Esc 取消", cfg.lang_badge(), vu);
            }
        }
        if voice_stt.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
            && let Some(rt) = &discovery_runtime
        {
            let task = voice_stt.take().unwrap();
            if !voice_gate.accepts(voice_stt_token) {
                state.status.clear();
            } else {
            state.status.clear();
            match rt.block_on(task) {
                Ok(Ok(res)) => {
                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
                    apply_preview_voice_transcription(&mut state, &res);
                }
                Ok(Err(e)) => {
                    out.restore()?;
                    failure(&mut out, &e.to_string())?;
                }
                Err(e) => {
                    out.restore()?;
                    failure(&mut out, &e.to_string())?;
                }
            }
            }
        }
        if let Some(rt) = &discovery_runtime {
            poll_voice_install(&mut out, &mut voice_install, rt.handle())?;
        }
        // The grid is asked every tick: a font zoom changes it without a resize event.
        if let Ok((cols, rows)) = terminal::size()
            && grid_changed(&out, cols, rows)
        {
            resized(&mut out, &mut state, cols, rows, color)?;
        }
        draw_input_row(&mut out, &mut state)?;
        if harvest_connect(&mut out, &mut state)? { continue; }
        let wait = if state.connect.as_ref().is_some_and(Connect::discovering) {
            8
        } else if voice_rec.is_some() || voice_stt.is_some() || voice_install.pending().is_some() {
            40
        } else {
            200
        };
        input.guard(state.approval.is_some() || state.question.is_some() || state.update.prompting());
        let Some(event) = input.next(wait)? else {
            continue;
        };
        if let Event::Resize(cols, rows) = event {
            let (cols, rows) = terminal::size().unwrap_or((cols, rows));
            if grid_changed(&out, cols, rows) { resized(&mut out, &mut state, cols, rows, color)?; }
        }
        let action = match event {
            // Production Enter/Esc/shortcut lifecycle. Keep key-release Enter
            // out of draft submission while a capture is active.
            Event::Key(key)
                if voice_capture_key_action(&state, &key, voice_rec.is_some(), voice_stt.is_some()).is_some()
                    || (voice_rec.is_some()
                        && key.code == KeyCode::Enter
                        && !voice_key_yields_to_dialog(&state, &key)) =>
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
                    VoiceKeyOutcome::Finished { samples, token } => {
                        let cfg = crate::voice::VoiceConfig::load();
                        let ws = std::env::current_dir()?;
                        if discovery_runtime.is_none() {
                            discovery_runtime = Some(tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?);
                        }
                        state.status = format!("◌ 正在高精度识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                        voice_stt_token = token;
                        voice_stt = Some(discovery_runtime.as_ref().unwrap().spawn(async move {
                            crate::voice::transcribe_pcm(samples, &cfg, None, Some(&ws)).await
                        }));
                    }
                    VoiceKeyOutcome::FinishFailed(e) => {
                        state.status.clear();
                        out.restore()?;
                        failure(&mut out, &e)?;
                    }
                    VoiceKeyOutcome::CancelledRecording | VoiceKeyOutcome::CancelledTranscription => {
                        if let Some(task) = voice_stt.take() { task.abort(); }
                        state.status.clear();
                        out.restore()?;
                        line(&mut out, "已取消语音录音/识别。")?;
                    }
                }
                continue;
            }
            Event::Key(key) if (voice_rec.is_some() || voice_stt.is_some())
                && key.kind == KeyEventKind::Press
                && !voice_key_yields_to_dialog(&state, &key)
                && key.code == KeyCode::Char('c')
                && key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(rec) = voice_rec.take() { rec.cancel(); }
                if let Some(task) = voice_stt.take() { task.abort(); }
                voice_gate.cancel();
                restore_voice_draft_base(&mut state, &mut voice_draft_base);
                state.status.clear();
                out.restore()?;
                line(&mut out, "已取消语音录音/识别。")?;
                continue;
            }
            Event::Key(key) if !state.snapshot && !state.has_modal_or_menu()
                && key.kind == KeyEventKind::Press
                && matches!(key.code, KeyCode::Char('l' | 'L'))
                && key.modifiers.contains(KeyModifiers::ALT) => Action::Preview("/voice live".into()),
            Event::Key(key)
                if voice_record_shortcut(&key)
                    && key.kind == KeyEventKind::Press
                    && voice_rec.is_none()
                    && voice_stt.is_none()
                    && !state.snapshot =>
            {
                Action::Preview("/voice record".into())
            }
            Event::Key(key) => state.key(key),
            Event::Paste(text) => {
                state.insert(&text);
                Action::None
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                click_completion(&mut state, mouse.column, mouse.row)?;
                Action::None
            }
            _ => Action::None,
        };
        if matches!(action, Action::None) { continue; }
        close_menu(&mut out, &mut state)?;
        out.restore()?;
        if let Action::Connect = action {
            match finish_connect(&mut state) {
                Ok(model) => {
                    if let Some(profile) = model.profile.as_deref() {
                        let _ = crate::profiles::remember_last(profile, &model.name);
                    }
                    prepare_live_page(&mut out)?;
                    line(
                        &mut out,
                        &crate::t!("已选择 {}，下次发送时使用。", model.profile.as_deref().unwrap_or(&model.name)),
                    )?;
                    out.flush()?;
                    return Ok(Some(model));
                }
                Err(error) => failure(&mut out, &error.to_string())?,
            }
            continue;
        }
        let (command, argument) = match action {
            Action::Run(command) => (command, String::new()),
            Action::Preview(text) if text.starts_with('/') => match state.resolve(&text) {
                Resolved::Builtin(command, argument) => (command, argument.to_owned()),
                Resolved::Custom(custom, argument) => {
                    let prompt = custom.prompt(argument);
                    if argument.is_empty() {
                        state.fill_draft(prompt);
                    } else { line(&mut out, &crate::t!("仅预览，未发送：{prompt}", prompt = prompt))?; }
                    continue;
                }
                Resolved::Skill(skill, argument) => {
                    let prompt = skill_prompt(&skill.name, &skill.location, argument);
                    if argument.is_empty() {
                        state.fill_draft(prompt);
                    } else { line(&mut out, &crate::t!("仅预览，未发送：{prompt}", prompt = prompt))?; }
                    continue;
                }
                Resolved::Unknown(name) => {
                    let text = state.unknown(name);
                    line(&mut out, &text)?;
                    continue;
                }
            },
            Action::Preview(text) if !text.is_empty() => {
                line(&mut out, &crate::t!("仅预览，未发送：{text}", text = text))?;
                continue;
            }
            _ => continue,
        };
        match command {
            Command::Exit => {
                line(&mut out, crate::t!("已退出。"))?;
                out.flush()?;
                return Ok(None);
            }
            Command::Clear => clear_view(&mut out, &mut state, None)?,
            Command::Help if argument.is_empty() && out.color && !state.snapshot => {
                open_help(&mut state, None);
            }
            Command::Help => {
                line(&mut out, crate::t!("可用命令："))?;
                for text in help_lines(&state, &argument) { line(&mut out, &text)?; }
            }
            Command::Local("/update") if db.is_none() => {
                if discovery_runtime.is_none() { discovery_runtime = Some(crate::runtime()?); }
                if let Err(e) = start_update(&mut out, &mut state, &argument, discovery_runtime.as_ref().unwrap().handle()) {
                    failure(&mut out, &e.to_string())?;
                }
            }
            Command::Connect | Command::Models if db.is_some() => {
                line(
                    &mut out,
                    crate::t!(
                        "预览模式不连接模型。请配置 lyon-rust/profiles.json 或 LYON_RUST_BASE_URL 与 LYON_RUST_MODEL 后启动实时会话。"
                    ),
                )?;
            }
            Command::Models if argument == "refresh" => {
                if discovery_runtime.is_none() { discovery_runtime = Some(crate::runtime()?); }
                if refresh.is_none() {
                    let rt = discovery_runtime.as_ref().unwrap();
                    refresh = Some(rt.spawn(crate::profiles::refresh_cached_models()));
                }
                line(&mut out, "正在刷新供应商模型列表…")?;
            }
            Command::Models if argument.is_empty() => {
                open_profile_picker(&mut out, &mut state, None, None)?;
            }
            Command::Connect if argument.is_empty() => {
                let handle = match &discovery_runtime {
                    Some(discovery_runtime) => discovery_runtime.handle().clone(),
                    None => {
                        let built = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
                        let handle = built.handle().clone();
                        discovery_runtime = Some(built);
                        handle
                    }
                };
                if !color { guard.enable_paste()?; }
                state.connect = Some(Connect::start(handle));
            }
            Command::Connect | Command::Models => match profile_argument(&mut out, &argument, None) {
                Ok(Some(model)) => {
                    if let Some(profile) = model.profile.as_deref() {
                        let _ = crate::profiles::remember_last(profile, &model.name);
                    }
                    prepare_live_page(&mut out)?;
                    out.flush()?;
                    return Ok(Some(model));
                }
                Ok(None) => (),
                Err(error) => failure(&mut out, &error.to_string())?,
            },
            Command::Local("/language") => {
                let color = out.color;
                language_command(&mut out, &mut state, &argument, color)?;
                state.idle = crate::idle_label(None);
            }
            Command::CopyMode => {
                let status = copy_mode(&argument);
                line(&mut out, status)?;
            }
            cmd @ (Command::Local("/verbose" | "/density") | Command::Themes) =>
                    display_command(&mut out, &mut state, None, cmd, &argument)?,
            Command::List => {
                let mut listing = Vec::new();
                let result = match db {
                    Some(path) => history::show(path, true, None, None, false, &mut listing),
                    None => Err(crate::t!("请用 --db 或 LYON_RUST_DB 指定数据库副本").into()),
                };
                match result {
                    Ok(()) if listing.is_empty() => { line(&mut out, crate::t!("当前目录没有会话。"))? }
                    Ok(()) => line(&mut out, &String::from_utf8_lossy(&listing))?,
                    Err(error) => failure(&mut out, &error.to_string())?,
                }
            }
            Command::Status => line(&mut out, crate::t!("预览模式 · 未连接模型"))?,
            // A plain preview has no store to add worktrees to; the listing is read-only.
            Command::Worktrees if argument.trim().is_empty() || argument.trim() == "list" => {
                let current = std::env::current_dir()?;
                match crate::commands::worktrees(&current, None, &argument) {
                    Ok(text) => line(&mut out, &text)?,
                    Err(error) => failure(&mut out, &error.to_string())?,
                }
            }
            Command::Local("/skills") if db.is_none() => {
                let root = std::env::current_dir()?;
                handle_skills_local(&mut out, &mut state, &root, None, argument, color)?;
            }
            Command::Local("/voice") if db.is_none() => {
                // Continuous conversation requires the connected turn loop. Never
                // start a one-shot microphone while advertising hands-free mode.
                if split(argument.trim()).0.eq_ignore_ascii_case("live") {
                    line(&mut out, "连续语音对话需要先连接模型。预览中可按 Alt+V / F8 单次录音。")?;
                    continue;
                }
                let root = std::env::current_dir()?;
                let handle = match &discovery_runtime {
                    Some(rt) => rt.handle().clone(),
                    None => {
                        let built = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
                        let handle = built.handle().clone();
                        discovery_runtime = Some(built);
                        handle
                    }
                };
                handle_voice_local(
                    &mut out,
                    &mut state,
                    &root,
                    &handle,
                    None,
                    &mut voice_rec,
                    &mut voice_stt,
                    &mut voice_live,
                    &mut voice_tick,
                    &mut voice_install,
                    false,
                    &argument,
                    color,
                )?;
            }
            Command::Local("/desktop") if db.is_none() => {
                handle_desktop_local(&mut out, &argument)?;
            }
            Command::Local("/plugins" | "/plugin") if db.is_none() => {
                let root = std::env::current_dir()?;
                let trimmed = argument.trim();
                if trimmed.is_empty() && color {
                    open_plugins_hub(&mut state, &root, None);
                } else {
                    let catalog = Catalog::load(&root, None);
                    let lock = crate::plugins::discover(crate::plugins::load_lockfile);
                    let project_agents = crate::tools::Tools::new(&root, false, false)
                        .ok()
                        .and_then(|t| t.open_dir(".lyon/agents").ok());
                    let preview_agents = crate::agents::load(crate::agents::global_dir().ok().as_deref(), project_agents.as_ref()).unwrap_or_default();
                    let rows = crate::mcp::configured_rows().unwrap_or_default();
                    let hooks = crate::hooks::path().and_then(|p| crate::hooks::Hooks::load_with_plugins(&p)).unwrap_or_default();
                    let mut parts = trimmed.splitn(2, char::is_whitespace);
                    let sub = parts.next().unwrap_or("").to_ascii_lowercase();
                    let rest = parts.next().unwrap_or("").trim();
                    match sub.as_str() {
                        "install" | "update" | "remove" | "uninstall" | "verify" => {
                            let result = crate::permissions::load(&root, &crate::permissions::Change::default())
                                .and_then(|policy| crate::commands::plugin_operation(&sub, rest, policy))
                                .unwrap_or_else(|err| format!("/plugins {sub}: {err}"));
                            state.catalog = Catalog::load(&root, None);
                            line(&mut out, &result)?;
                        }
                        "reload" => {
                            // Preview has no running agent. The catalog and agents above
                            // were loaded for this command, never from the old picker.
                            if rest.is_empty() {
                                line(&mut out, &format!("Lyon 扩展（已重载） Skills:{} Agents:{} Plugins:{}",
                                    catalog.skills.len(), preview_agents.len(), lock.plugins.len()))?;
                            } else { line(&mut out, "用法：/plugins reload")?; }
                        }
                        "" | "list" => {
                            line(&mut out, "Lyon 扩展")?;
                            line(&mut out, &format!("  - Skills：{} 项 · 用 /skills 选择或 /plugins search <词> 查询", catalog.skills.len()))?;
                            line(&mut out, &format!("  - Agents：{} 个 · 用 /agents 切换", preview_agents.len()))?;
                            line(&mut out, &format!("  - Commands：{} 个自定义命令", catalog.custom.len()))?;
                            line(&mut out, &format!("  - MCP：{} 个 · Hooks：{} 个", rows.len(), hooks.labels().count()))?;
                            line(&mut out, &format!("  - Plugins：{} 个已安装 · /plugins search <词> · /plugins info <名称>", lock.plugins.len()))?;
                        }
                        _ => {
                            let (action, query) = match sub.as_str() {
                                "info" | "show" => ("info", rest),
                                "search" | "find" | "query" | "s" | "q" => ("search", rest),
                                _ => ("search", trimmed),
                            };
                            let text = crate::commands::extension_query(action, query, &catalog,
                                &preview_agents, &lock, &rows, &hooks).unwrap_or_else(|e| e.to_string());
                            line(&mut out, &text)?;
                        }
                    }
                }
            }
            Command::Editor | Command::Terminal => child(&guard, &mut out, &mut state, &std::env::current_dir()?, command)?,
            _ => line(&mut out, crate::t!("此命令需要实时会话。请先用 /connect NAME 选择模型。"))?,
        }
    }
}
