#[allow(unused_imports)]
use super::*;

pub(crate) fn to_bottom(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    if state.scroll.take().is_some() {
        state.scroll_anchor = None;
        state.selection = None;
        out.held = false;
        repaint(out, state)?;
    }
    Ok(())
}

pub(crate) fn scroll_by(out: &mut Screen<impl Write>, state: &mut State, rows: i32) -> io::Result<()> {
    let (cols, height) = terminal::size()?;
    if grid_changed(out, cols, height) {
        resized(out, state, cols, height, out.color)?;
    }
    scroll_by_at(out, state, height.max(1), rows)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_skills_local<W: Write>(
    out: &mut Screen<W>,
    state: &mut State,
    root: &Path,
    existing_tools: Option<&crate::tools::Tools>,
    argument: String,
    color: bool,
) -> Result<()> {
    let trimmed = argument.trim();
    if let Some(rest) = trimmed.strip_prefix("external") {
        let sub = rest.trim().to_ascii_lowercase();
        match sub.as_str() {
            "" | "status" => {
                let on = crate::context::external_skills_enabled();
                line(out, &format!("外部第三方工具技能（.codex/.claude/.cursor/.gemini）：{}（用法：/skills external on|off）", if on { "已开启" } else { "已关闭（仅显示 Lyon 自有技能）" }))?;
            }
            "on" | "1" | "true" => {
                crate::context::set_external_skills(true)?;
                state.catalog = Catalog::load(root, existing_tools);
                line(out, "已开启外部第三方工具技能发现（将在 Lyon 自有技能之后显示并标注来源）。")?;
            }
            "off" | "0" | "false" => {
                crate::context::set_external_skills(false)?;
                state.catalog = Catalog::load(root, existing_tools);
                line(out, "已关闭外部第三方工具技能发现（/skills 仅显示 Lyon 自有与内置技能）。")?;
            }
            _ => line(out, "用法：/skills external [on|off|status]")?,
        }
        return Ok(());
    }
    let tools = existing_tools.cloned().map_or_else(
        || crate::tools::Tools::new(root, false, false),
        Ok,
    )?;
    // One reread serves the picker and the catalog alike: a skill installed since the
    // session opened is listed here and answers in the `/` menu and by `/<name>` too.
    let list = if state.snapshot {
        crate::context::skill_list(&tools)
    } else {
        state.catalog = Catalog::load(root, Some(&tools));
        state.catalog.skills.clone()
    };
    if list.is_empty() {
        line(out, crate::t!("未找到 SKILL.md"))?;
    } else if color {
        state.picker = Some(Picker::skills(list, argument));
        state.selected = 0;
    } else {
        for s in list {
            let desc = if s.description.is_empty() { String::new() } else { format!(" — {}", s.description) };
            line(out, &format!("/{} [{}]{desc}", s.name, s.source_badge()))?;
        }
    }
    Ok(())
}

impl VoiceInstall {
    pub(crate) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.target = None;
    }

    pub(crate) fn start(&mut self, runtime: &tokio::runtime::Handle, model_id: &str) {
        self.cancel();
        let generation = self.generation;
        let model = model_id.to_owned();
        self.target = Some(model_id.to_owned());
        self.task = Some(runtime.spawn(async move {
            let result = crate::voice::ensure_native_model_installed(&model).await;
            (generation, model, result)
        }));
    }

    #[cfg(test)]
    pub(crate) fn start_test(&mut self, runtime: &tokio::runtime::Handle, model_id: &str, result: VoiceInstallResult) {
        self.cancel();
        let generation = self.generation;
        let model = model_id.to_owned();
        self.target = Some(model_id.to_owned());
        self.task = Some(runtime.spawn(async move { (generation, model, result) }));
    }

    #[cfg(test)]
    pub(crate) fn start_test_gated(
        &mut self,
        runtime: &tokio::runtime::Handle,
        model_id: &str,
        gate: std::sync::Arc<tokio::sync::Notify>,
        result: VoiceInstallResult,
    ) {
        self.cancel();
        let generation = self.generation;
        let model = model_id.to_owned();
        self.target = Some(model_id.to_owned());
        self.task = Some(runtime.spawn(async move {
            gate.notified().await;
            (generation, model, result)
        }));
    }

    pub(crate) fn pending(&self) -> Option<&str> { self.target.as_deref() }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort.abort();
        }
    }
}

/// Writes a finished background install, or reports its failure. Failure leaves the
/// previously saved config untouched, so a failed selection never becomes the old choice.
pub(crate) fn poll_voice_install<W: Write>(
    out: &mut Screen<W>,
    install: &mut VoiceInstall,
    runtime: &tokio::runtime::Handle,
) -> Result<bool> {
    let Some(task) = install.task.as_ref() else {
        return Ok(false);
    };
    if !task.is_finished() {
        return Ok(false);
    }
    let task = install.task.take().unwrap();
    let finished = runtime.block_on(task);
    let (generation, model, result) = match finished {
        Ok(value) => value,
        Err(error) => {
            install.target = None;
            failure(out, &format!("后台下载本地语音模型失败：{error}（{}；输入 /voice 可重新选择）", retained_voice_config(&crate::voice::VoiceConfig::load())))?;
            return Ok(true);
        }
    };
    if generation != install.generation {
        // A newer selection already owns the configuration; drop this stale completion.
        return Ok(false);
    }
    install.target = None;
    match result {
        Ok((_, _, dir)) => {
            let previous = crate::voice::VoiceConfig::load();
            let mut cfg = local_voice_selection(&previous, &model);
            let effective = crate::voice::preferred_native_model_id(&cfg).to_owned();
            if effective != model && !voice_native_ready(&effective) {
                let kept = retained_voice_config(&previous);
                failure(
                    out,
                    &format!(
                        "本地原生语音小模型 [{}] 下载完成，但当前语言实际使用 [{}]（尚未就绪；{kept}；输入 /voice 重新选择）",
                        model, effective
                    ),
                )?;
                return Ok(true);
            }
            cfg.native_model = effective.clone();
            let dir = if effective == model {
                dir
            } else {
                crate::voice::native_model_dir(&effective).unwrap_or(dir)
            };
            match cfg.save() {
                Ok(()) => line(
                    out,
                    &format!(
                        "✓ 本地原生语音小模型 [{}] 已就绪：{}。按 Alt+V / F8 录音，或输入 /voice 更换配置。",
                        effective,
                        dir.display()
                    ),
                )?,
                Err(error) => failure(
                    out,
                    &format!("本地原生语音小模型 [{}] 下载完成但保存配置失败：{error}（{}）", effective, retained_voice_config(&previous)),
                )?,
            }
        }
        Err(error) => {
            let cfg = crate::voice::VoiceConfig::load();
            let kept = retained_voice_config(&cfg);
            failure(
                out,
                &format!(
                    "本地原生语音小模型 [{}] 下载失败：{error}（{kept}；输入 /voice 可重新选择）",
                    model
                ),
            )?;
        }
    }
    Ok(true)
}

#[cfg(test)]
pub(crate) fn voice_config_ready_with(
    cfg: &crate::voice::VoiceConfig,
    native_ready: impl Fn(&str) -> bool,
) -> bool {
    voice_config_ready_resolving(cfg, native_ready, crate::voice::voice_external_route_ready)
}

#[cfg(test)]
pub(crate) fn voice_config_ready(cfg: &crate::voice::VoiceConfig) -> bool {
    voice_config_ready_with(cfg, voice_native_ready)
}

pub(crate) fn voice_capture_ready_with(
    cfg: &crate::voice::VoiceConfig,
    local_ready: impl Fn(&crate::voice::VoiceConfig) -> bool,
    external_available: impl Fn(&crate::voice::VoiceConfig) -> bool,
    multimodal_ready: bool,
) -> bool {
    let backend = if cfg.source.eq_ignore_ascii_case("local") && cfg.backend == "auto" {
        "local"
    } else {
        cfg.backend.trim()
    };
    // The legacy HTTP STT and whisper-cli engines are gone: a config still
    // naming one (engine or whisper.cpp model path) is never capture-ready, whatever
    // a readiness probe says about the native runtime. A stale HTTP endpoint alone
    // is ignored: the native route never reads it and never falls back to it.
    let legacy_route = !matches!(
        cfg.local_engine.trim().to_ascii_lowercase().as_str(),
        "auto" | "native" | "sherpa-onnx" | ""
    ) || !cfg.local_model_path.trim().is_empty();
    match backend.to_ascii_lowercase().as_str() {
        "local" | "native" if legacy_route => false,
        "local" | "native" => local_ready(cfg),
        "external" | "openai" | "custom" => external_available(cfg),
        "multimodal" => multimodal_ready,
        "auto" => {
            if cfg.needs_initial_setup() {
                return false;
            }
            if cfg.source.eq_ignore_ascii_case("external") || !cfg.base_url.trim().is_empty() {
                external_available(cfg)
            } else {
                local_ready(cfg)
            }
        }
        _ => false,
    }
}

/// Whether `LYON_DARWIN_GLYPH_SHORTCUTS` turns the macOS glyph matches off.
pub(crate) fn darwin_glyph_opt_out(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
    })
}

/// macOS sends `√` for `Option+V` and `¬` for `Option+L` when the keyboard layout keeps
/// its own characters, so the glyph counts as the shortcut unless it is turned off.
pub(crate) fn darwin_glyph_shortcuts() -> bool {
    cfg!(target_os = "macos")
        && !darwin_glyph_opt_out(std::env::var("LYON_DARWIN_GLYPH_SHORTCUTS").ok().as_deref())
}

pub(crate) fn voice_record_shortcut_with(key: &KeyEvent, darwin_glyphs: bool) -> bool {
    key.code == KeyCode::F(8)
        || (matches!(key.code, KeyCode::Char('v' | 'V'))
            && key.modifiers.contains(KeyModifiers::ALT))
        || (darwin_glyphs
            && key.code == KeyCode::Char('√')
            && !key.modifiers.contains(KeyModifiers::CONTROL))
}

pub(crate) fn voice_record_shortcut(key: &KeyEvent) -> bool {
    voice_record_shortcut_with(key, darwin_glyph_shortcuts())
}

pub(crate) fn voice_live_shortcut_with(key: &KeyEvent, darwin_glyphs: bool) -> bool {
    (matches!(key.code, KeyCode::Char('l' | 'L')) && key.modifiers.contains(KeyModifiers::ALT))
        || (darwin_glyphs
            && key.code == KeyCode::Char('¬')
            && !key.modifiers.contains(KeyModifiers::CONTROL))
}

pub(crate) fn voice_live_shortcut(key: &KeyEvent) -> bool {
    voice_live_shortcut_with(key, darwin_glyph_shortcuts())
}

pub(crate) fn voice_usage() -> &'static str {
    if cfg!(target_os = "macos") {
        "用法：/voice 打开语音配置（内置 SenseVoice-Small 离线模型，自动安装）· Option+V / F8 录音（Enter 结束 · Esc 取消；字形 √ 同效）· Option+L 或 /voice live（免提连续对话；字形 ¬ 同效）· LYON_DARWIN_GLYPH_SHORTCUTS=off 只认 Option 组合键 · /voice setup | lang | speak | reflex | subtitles | daemon | autosend | polish | vad | glossary | config | help · /voice <音频路径>"
    } else {
        "用法：/voice 打开语音配置（内置 SenseVoice-Small 离线模型，自动安装）· Alt+V / F8 录音（Enter 结束 · Esc 取消）· Alt+L 或 /voice live（免提连续对话）· /voice setup | lang | speak | reflex | subtitles | daemon | autosend | polish | vad | glossary | config | help · /voice <音频路径>"
    }
}

pub(crate) fn insert_voice_completion_text(state: &mut State, text: &str) {
    if !state.draft.is_empty() && !state.draft.ends_with([' ', '\n']) {
        state.insert_voice_completion(" ");
    }
    state.insert_voice_completion(text);
}

/// Streams recognized partial speech directly into `state.draft` ("边输入边识别")
/// while preserving any pre-existing draft text captured in `base`.
pub(crate) fn apply_voice_live_draft(state: &mut State, base: Option<&str>, partial: &str) {
    let prefix = base.unwrap_or("");
    let live = partial.trim();
    state.draft = if live.is_empty() {
        prefix.to_owned()
    } else if prefix.is_empty() {
        live.to_owned()
    } else if prefix.ends_with([' ', '\n']) {
        format!("{prefix}{live}")
    } else {
        format!("{prefix} {live}")
    };
    state.cursor = state.draft.len();
    state.completed = false;
    state.dismissed = false;
    state.history_at = None;
}

impl VoiceCaptureSlot for Option<crate::voice::LiveRecorder> {
    fn has_recording(&self) -> bool {
        self.is_some()
    }

    fn finish_recording(&mut self) -> std::result::Result<Vec<i16>, String> {
        let recorder = self.take().ok_or_else(|| "没有正在进行的录音".to_owned())?;
        recorder.finish().map_err(|error| error.to_string())
    }

    fn cancel_recording(&mut self) {
        if let Some(recorder) = self.take() {
            recorder.cancel();
        }
    }
}

pub(crate) fn voice_capture_key_action(
    state: &State,
    key: &KeyEvent,
    recording: bool,
    transcribing: bool,
) -> Option<VoiceKeyAction> {
    if (recording || transcribing) && voice_record_shortcut(key) {
        return Some(VoiceKeyAction::IgnoreShortcut);
    }
    if recording
        && key.kind == KeyEventKind::Press
        && matches!(key.code, KeyCode::Esc | KeyCode::Enter)
        && !voice_key_yields_to_dialog(state, key)
    {
        return Some(if key.code == KeyCode::Esc {
            VoiceKeyAction::CancelCapture
        } else {
            VoiceKeyAction::FinishCapture
        });
    }
    if transcribing
        && key.kind == KeyEventKind::Press
        && key.code == KeyCode::Esc
        && !voice_key_yields_to_dialog(state, key)
        && voice_esc_cancels(state, true, key)
    {
        return Some(VoiceKeyAction::CancelTranscription);
    }
    None
}

pub(crate) fn voice_reflex_allowed_for_capture(
    cfg: &crate::voice::VoiceConfig,
    voice_live: bool,
    incomplete: bool,
    overlapped_tts: bool,
) -> bool {
    !overlapped_tts && voice_reflex_allowed(cfg, voice_live, incomplete)
}

pub(crate) fn voice_capture_overlapped_tts(capture_tts_epoch: u64, current_tts_epoch: u64) -> bool {
    capture_tts_epoch != current_tts_epoch
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn voice_idle_should_autosend(
    cfg: &crate::voice::VoiceConfig,
    voice_live: bool,
    busy: bool,
    attached: bool,
    incomplete: bool,
    text: &str,
    tts_speaking: bool,
    overlapped_tts: bool,
    ms_since_tts_stop: Option<u64>,
) -> bool {
    if !voice_completion_autosends(cfg, voice_live, busy, attached, incomplete) {
        return false;
    }
    if voice_live && (tts_speaking || overlapped_tts) {
        return false;
    }
    let echo_ms = if tts_speaking || overlapped_tts {
        Some(0)
    } else {
        ms_since_tts_stop
    };
    !is_voice_echo_artifact(text, echo_ms)
}

pub(crate) fn voice_esc_cancels(state: &State, pending_voice: bool, key: &KeyEvent) -> bool {
    pending_voice && state.picker.is_none() && key.code == KeyCode::Esc
}

/// Whether `/voice live` must let Enter or Esc through to an open approval,
/// question or update prompt instead of finishing or cancelling the capture.
/// The recorder keeps running like on the Alt+V shortcut: the dialog owns the
/// key, and the user answers it without losing the live session.
pub(crate) fn voice_key_yields_to_dialog(state: &State, key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Esc | KeyCode::Enter)
        && (state.approval.is_some() || state.question.is_some() || state.update.prompting())
}

pub(crate) fn show_voice_config<W: Write>(
    out: &mut Screen<W>,
    state: &mut State,
    cfg: &crate::voice::VoiceConfig,
    pending: Option<&str>,
    color: bool,
) -> Result<()> {
    if color {
        state.picker = Some(voice_config_picker(cfg, pending));
        state.selected = 0;
        return Ok(());
    }
    if cfg.needs_initial_setup() {
        line(out, "尚未配置语音模型。内置 SenseVoice-Small 将自动安装（/voice setup；按 Alt+V / F8 使用已就绪配置录音）：")?;
    } else {
        line(
            out,
            &format!(
                "语音配置：当前 {}（按 Alt+V / F8 使用已就绪配置录音；输入 /voice 打开此配置）：",
                voice_config_summary(cfg)
            ),
        )?;
    }
    if let Some(id) = pending {
        line(out, &format!("后台正在下载内置语音模型 [{id}]，下载完成后自动启用。"))?;
    }
    line(out, "内置离线语音模型（固定一个，无需选择）：")?;
    let active_native = crate::voice::preferred_native_model_id(cfg);
    for spec in crate::voice::NATIVE_MODELS {
        let ready = voice_native_ready(spec.id);
        let mark = if cfg.source.eq_ignore_ascii_case("local") && active_native == spec.id {
            "▸"
        } else {
            " "
        };
        line(
            out,
            &format!(
                "  {mark} {}  [{} · ~{} MiB] {}",
                spec.id,
                if ready { "已安装" } else { "未安装" },
                spec.size_mb,
                spec.label
            ),
        )?;
    }
    line(out, &format!("  语音源固定为内置本地模型；无需选择。实时字幕 350ms · 停顿自动断句 · 二层精校{}", if cfg.polish { "开" } else { "关" }))?;
    Ok(())
}
