use super::*;

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_voice_local<W: Write>(
    out: &mut Screen<W>,
    state: &mut State,
    root: &Path,
    runtime: &tokio::runtime::Handle,
    active_model: Option<crate::model::Model>,
    voice_rec: &mut Option<crate::voice::LiveRecorder>,
    voice_stt: &mut Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>>,
    voice_live: &mut bool,
    voice_tick: &mut usize,
    voice_install: &mut VoiceInstall,
    running: bool,
    argument: &str,
    color: bool,
) -> Result<()> {
    if state.snapshot {
        line(out, "快照视图为只读，语音配置与录音不可用。")?;
        return Ok(());
    }
    let arg = argument.trim();
    let (sub, rest) = split(arg);
    let sub_low = sub.to_ascii_lowercase();
    let mut cfg = crate::voice::VoiceConfig::load();
    let start_recording = |out: &mut Screen<W>,
                           voice_rec: &mut Option<crate::voice::LiveRecorder>,
                           voice_tick: &mut usize,
                           cfg: &crate::voice::VoiceConfig|
     -> Result<()> {
        crate::voice_daemon::prewarm_in_background(runtime, cfg.clone());
        match crate::voice::LiveRecorder::start(cfg) {
            Ok(rec) => {
                *voice_tick = 0;
                line(out, &format!("🎙 开始语音录音（采集：{} · 语音源：{} · 语言：{} · 实时字幕：{} · 模式：{}）——{}按 Enter 结束（Esc 取消）。",
                    rec.backend(),
                    if cfg.source.eq_ignore_ascii_case("external") { format!("外部({})", cfg.external_profile) } else { format!("本地({})", crate::voice::preferred_native_model_id(cfg)) },
                    cfg.lang_badge(),
                    if cfg.streaming_subtitles { "开" } else { "关" },
                    if cfg.autosend && active_model.is_some() { "自动发送" } else { "填入输入框" },
                    if cfg.vad_auto_stop { "说完停顿自动结束，或" } else { "" }
                ))?;
                *voice_rec = Some(rec);
            }
            Err(e) => failure(out, &e.to_string())?,
        }
        Ok(())
    };
    match sub_low.as_str() {
        "" => {
            if voice_rec.is_some() {
                // Already recording: maintain the active recording (Enter finishes, Esc cancels).
            } else if voice_stt.is_some() || !voice_capture_ready(&cfg, active_model.as_ref()) {
                // Pending transcription or model not installed yet: show setup/config without
                // interrupting an active transcription.
                show_voice_config(out, state, &cfg, voice_install.pending(), color)?;
            } else {
                // Built-in SenseVoice-Small is ready: bare `/voice` starts recording directly.
                start_recording(out, voice_rec, voice_tick, &cfg)?;
            }
        }
        "record" => {
            if voice_rec.is_some() {
                // Shortcut repeats while recording only maintain the active recording.
            } else if voice_stt.is_some() {
                line(out, "语音正在识别中，请稍候或按 Esc 取消。")?;
            } else if !voice_capture_ready(&cfg, active_model.as_ref()) {
                if cfg.local_http_url.trim().is_empty() {
                    show_voice_config(out, state, &cfg, voice_install.pending(), color)?;
                } else {
                    line(
                        out,
                        &format!(
                            "语音未就绪：{}。/voice config 查看配置，或 /voice setup 切换到内置离线模型。",
                            voice_config_summary(&cfg)
                        ),
                    )?;
                }
            } else {
                start_recording(out, voice_rec, voice_tick, &cfg)?;
            }
        }
        "live" => {
            let r = rest.trim().to_ascii_lowercase();
            let enable = match r.as_str() {
                "off" | "0" | "false" | "stop" => false,
                "on" | "1" | "true" | "start" => true,
                "" => !*voice_live,
                _ => {
                    line(out, "用法：/voice live [on|off]（或按 Alt+L 切换免提连续实时对话）")?;
                    return Ok(());
                }
            };
            if !enable {
                *voice_live = false;
                if let Some(rec) = voice_rec.take() {
                    rec.cancel();
                }
                crate::voice_daemon::stop_speaking();
                if !running { state.status.clear(); }
                line(out, "✓ 已关闭免提连续实时语音对话（/voice live off）。")?;
            } else {
                if !voice_capture_ready(&cfg, active_model.as_ref()) {
                    show_voice_config(out, state, &cfg, voice_install.pending(), color)?;
                    return Ok(());
                }
                crate::voice_daemon::prewarm_in_background(runtime, cfg.clone());
                match crate::voice::LiveRecorder::start(&cfg) {
                    Ok(rec) => {
                        *voice_live = true;
                        *voice_tick = 0;
                        line(out, &format!(
                            "🎙 已开启免提连续实时语音（LIVE · 采集：{} · 语言：{} · 本地反射：{} · 播报：{}）——直接说话即可，喊「停一下」随时打断，喊「关闭麦克风」或按 Esc 退出。",
                            rec.backend(),
                            cfg.lang_badge(),
                            if cfg.reflex_enabled { "开" } else { "关" },
                            if cfg.speak_replies { "开" } else { "关" }
                        ))?;
                        *voice_rec = Some(rec);
                    }
                    Err(e) => failure(out, &e.to_string())?,
                }
            }
        }
        "speak" | "tts" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("语音结果播报（TTS）：{}（用法：/voice speak on|off|stop）",
                    if cfg.speak_replies { "开启（精简 1-2 句播报）" } else { "关闭" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.speak_replies = true;
                    cfg.save()?;
                    line(out, "已开启低延迟原生语音播报（回复完成时仅播报 1-2 句核心结论，按键或语音打断毫秒静音）。")?;
                }
                "off" | "0" | "false" => {
                    cfg.speak_replies = false;
                    cfg.save()?;
                    crate::voice_daemon::stop_speaking();
                    line(out, "已关闭语音播报。")?;
                }
                "stop" | "mute" => {
                    crate::voice_daemon::stop_speaking();
                    line(out, "已静音当前语音播报。")?;
                }
                _ => line(out, "用法：/voice speak on|off|stop")?,
            }
        }
        "reflex" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("Lyonfall 本地毫秒反射（翻页/窗口/笔记/打断）：{}（用法：/voice reflex on|off）",
                    if cfg.reflex_enabled { "开启" } else { "关闭" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.reflex_enabled = true;
                    cfg.save()?;
                    line(out, "已开启本地毫秒反射：口语控制指令（翻页/缩放/笔记/看屏/停一下）不走大模型 <10ms 直达。")?;
                }
                "off" | "0" | "false" => {
                    cfg.reflex_enabled = false;
                    cfg.save()?;
                    line(out, "已关闭本地反射：所有语音文字均按普通消息处理。")?;
                }
                _ => line(out, "用法：/voice reflex on|off")?,
            }
        }
        "subtitles" | "stream" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("边说边出实时字幕：{}（用法：/voice subtitles on|off）",
                    if cfg.streaming_subtitles { "开启" } else { "关闭" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.streaming_subtitles = true;
                    cfg.save()?;
                    line(out, "已开启边说边出实时字幕。")?;
                }
                "off" | "0" | "false" => {
                    cfg.streaming_subtitles = false;
                    cfg.save()?;
                    line(out, "已关闭实时字幕预览。")?;
                }
                _ => line(out, "用法：/voice subtitles on|off")?,
            }
        }
        "daemon" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("常驻热语音引擎：{}", crate::voice_daemon::daemon_status()))?,
                "start" | "warm" => {
                    line(out, "正在预热启动常驻本地语音引擎…")?;
                    out.flush()?;
                    match runtime.block_on(crate::voice_daemon::ensure_daemon_running(&cfg)) {
                        Ok((port, model_id)) => line(out, &format!("✓ 常驻语音引擎已热启动：{} @ 127.0.0.1:{}（后续识别 0ms 重载）。", model_id, port))?,
                        Err(e) => failure(out, &e.to_string())?,
                    }
                }
                "stop" => {
                    crate::voice_daemon::stop_daemon();
                    line(out, "✓ 已停止常驻本地语音引擎并释放内存。")?;
                }
                "restart" => {
                    crate::voice_daemon::stop_daemon();
                    match runtime.block_on(crate::voice_daemon::ensure_daemon_running(&cfg)) {
                        Ok((port, model_id)) => line(out, &format!("✓ 常驻语音引擎已重启：{} @ 127.0.0.1:{}。", model_id, port))?,
                        Err(e) => failure(out, &e.to_string())?,
                    }
                }
                _ => line(out, "用法：/voice daemon [status | start | stop | restart]")?,
            }
        }
        "setup" | "install" | "model" | "models" | "use-local" => {
            // One built-in model: clean legacy voice assets, ensure SenseVoice-Small is installed.
            if let Ok(root) = crate::voice::voice_data_dir_checked() {
                let _ = crate::voice::cleanup_legacy_voice_assets_in(&root);
            }
            let pending_id = voice_install.pending().map(str::to_owned);
            let ready = voice_native_ready(crate::voice::BUILTIN_MODEL_ID);
            if ready {
                if cfg.needs_initial_setup() || !cfg.source.eq_ignore_ascii_case("local") {
                    local_voice_selection(&cfg, crate::voice::BUILTIN_MODEL_ID).save()?;
                }
                crate::voice_daemon::prewarm_in_background(runtime, cfg.clone());
                line(out, &format!(
                    "✓ 内置语音模型 [{}] 已就绪（离线可用 · 350ms 流式字幕 · 停顿自动断句 · 二层精校{}）。按 Alt+V / F8 录音。",
                    crate::voice::BUILTIN_MODEL_ID,
                    if cfg.polish { "开" } else { "关" }
                ))?;
            } else if let Some(id) = pending_id {
                line(out, &format!("正在后台下载内置语音模型 [{id}]（约 {} MiB）…", crate::voice::NATIVE_MODELS[0].size_mb))?;
            } else {
                select_voice_local(out, runtime, voice_install, &crate::voice::NATIVE_MODELS[0])?;
            }
        }
        "lang" | "language" => {
            if rest.trim().is_empty() {
                if color {
                    state.picker = Some(Picker::voice_languages(&cfg.language));
                    state.selected = 0;
                } else {
                    line(out, &format!("当前语音语言：{}（用法：/voice lang auto|zh|en|ja|ko|fr|de|es|...）", cfg.lang_badge()))?;
                }
            } else {
                let norm = crate::voice::normalize_language(rest);
                if !crate::voice::is_valid_language_code(&norm) {
                    failure(out, &format!("无效的语言代码：{rest}（示例：auto / zh / en / ja / ko / fr / de / es / ru）"))?;
                } else {
                    cfg.language = norm;
                    cfg.save()?;
                    line(out, &format!("已设置语音识别语言：{}", cfg.lang_badge()))?;
                }
            }
        }
        "translate" => {
            let target = rest.trim();
            if target.is_empty() {
                line(out, &format!("语音翻译目标：{}（用法：/voice translate off|zh|en|<lang>）",
                    if cfg.translate_to.is_empty() { "关闭（保留原语种）" } else { &cfg.translate_to }
                ))?;
            } else if matches!(target.to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false") {
                cfg.translate_to.clear();
                if !cfg.polish {
                    cfg.consent_endpoint.clear();
                    cfg.consent_model.clear();
                }
                crate::voice::revoke_polish_policy();
                cfg.save()?;
                line(out, "已关闭语音翻译（保持说话原语种输出）。")?;
            } else {
                let norm = crate::voice::normalize_language(target);
                if !crate::voice::is_valid_language_code(&norm) || norm == "auto" {
                    failure(out, &format!("无效的目标语言：{target}"))?;
                } else {
                    cfg.translate_to = norm;
                    crate::voice::revoke_polish_policy();
                    cfg.save()?;
                    line(out, &format!("已开启语音翻译目标：{}", cfg.lang_badge()))?;
                    line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                }
            }
        }
        "autosend" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("语音自动发送：{}（用法：/voice autosend on|off）",
                    if cfg.autosend { "开启（识别后直接发送）" } else { "关闭（填入输入框待确认）" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.autosend = true;
                    cfg.save()?;
                    line(out, "已开启语音自动发送：识别完成后直接发送消息。")?;
                }
                "off" | "0" | "false" => {
                    cfg.autosend = false;
                    cfg.save()?;
                    line(out, "已关闭语音自动发送：识别完成后填入输入框，按 Enter 发送。")?;
                }
                _ => line(out, "用法：/voice autosend on|off")?,
            }
        }
        "polish" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => {
                    line(out, &format!("语音二阶段代码术语精校：{}（用法：/voice polish on|off）",
                        if cfg.polish { "开启" } else { "关闭" }
                    ))?;
                    line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                }
                "on" | "1" | "true" => {
                    cfg.polish = true;
                    cfg.save()?;
                    line(out, "已开启语音二阶段代码术语精校（严格保留原语种与原意）。")?;
                    line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                }
                "off" | "0" | "false" => {
                    cfg.polish = false;
                    if cfg.translate_to.trim().is_empty() {
                        cfg.consent_endpoint.clear();
                        cfg.consent_model.clear();
                    }
                    crate::voice::revoke_polish_policy();
                    cfg.save()?;
                    line(out, "已关闭语音二阶段精校（直出 STT 原始转写），并已撤销在途请求。")?;
                }
                _ => line(out, "用法：/voice polish on|off")?,
            }
        }
        "consent" | "privacy" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => {
                    line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                }
                "on" | "1" | "true" | "confirm" => {
                    if let Some(model) = active_model.as_ref() {
                        line(out, &crate::voice::privacy_disclosure(&cfg, Some(model)))?;
                        cfg.consent_endpoint = crate::voice::endpoint_identity(model);
                        cfg.consent_model = model.name.clone();
                        cfg.save()?;
                        line(out, &format!(
                            "已确认语音文本仅发送至 {}（模型 {}），用于精校/翻译；模型或端点变化后需重新确认。",
                            cfg.consent_endpoint, cfg.consent_model
                        ))?;
                    } else {
                        failure(out, "未配置当前聊天模型，无法确认语音文本外部发送。")?;
                    }
                }
                "off" | "0" | "false" | "revoke" => {
                    cfg.consent_endpoint.clear();
                    cfg.consent_model.clear();
                    crate::voice::revoke_polish_policy();
                    cfg.save()?;
                    line(out, "已撤销语音文本外部发送授权，并取消在途精校/翻译请求。")?;
                }
                _ => line(out, "用法：/voice consent [status|on|off]")?,
            }
        }
        "vad" => {
            let r = rest.trim().to_ascii_lowercase();
            if r == "on" || r == "true" {
                cfg.vad_auto_stop = true;
                cfg.save()?;
                line(out, &format!("已开启语音停顿自动结束（静音 {}ms）。", cfg.vad_silence_ms))?;
            } else if r == "off" || r == "false" {
                cfg.vad_auto_stop = false;
                cfg.save()?;
                line(out, "已关闭语音停顿自动结束（需手动按 Enter 结束，Esc 取消）。")?;
            } else if let Ok(ms) = r.parse::<u32>() {
                cfg.vad_auto_stop = true;
                cfg.vad_silence_ms = crate::voice::clamp_vad_ms(ms);
                cfg.save()?;
                line(out, &format!("已设置停顿自动结束时长：{}ms。", cfg.vad_silence_ms))?;
            } else {
                line(out, &format!("VAD 自动结束：{}（{}ms，用法：/voice vad on|off|<ms>）",
                    if cfg.vad_auto_stop { "开" } else { "关" }, cfg.vad_silence_ms
                ))?;
            }
        }
        "glossary" => {
            let (gcmd, gval) = split(rest);
            match gcmd.to_ascii_lowercase().as_str() {
                "" | "list" => {
                    let list = crate::voice::load_glossary();
                    if list.is_empty() {
                        line(out, "自定义语音热词表为空（用法：/voice glossary add 词1,词2）")?;
                    } else {
                        line(out, &format!("自定义语音热词（{} 项）：{}", list.len(), list.join(" · ")))?;
                    }
                }
                "add" if !gval.trim().is_empty() => {
                    let n = crate::voice::add_glossary_terms(gval)?;
                    line(out, &format!("已新增 {n} 条语音热词（将自动注入 STT 上下文提升识别精度）。"))?;
                }
                "clear" => {
                    crate::voice::clear_glossary()?;
                    line(out, "已清空自定义语音热词表。")?;
                }
                _ => line(out, "用法：/voice glossary [list | add 词1,词2 | clear]")?,
            }
        }
        "config" => {
            if color {
                show_voice_config(out, state, &cfg, voice_install.pending(), true)?;
            } else {
                line(out, &format!("语音配置：当前 {}", voice_config_summary(&cfg)))?;
                if let Some(id) = voice_install.pending() {
                    line(out, &format!("后台正在下载本地原生语音小模型 [{id}]，完成后自动启用。"))?;
                }
                line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                line(out, &format!("Lyon Voice 2.0 诊断：{}", crate::voice::diagnose()))?;
                line(out, voice_usage())?;
            }
        }
        "status" | "doctor" => {
            line(out, &format!("语音配置：当前 {}", voice_config_summary(&cfg)))?;
            if let Some(id) = voice_install.pending() {
                line(out, &format!("后台正在下载本地原生语音小模型 [{id}]，完成后自动启用。"))?;
            }
            line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
            line(out, &format!("Lyon Voice 2.0 诊断：{}", crate::voice::diagnose()))?;
            line(out, voice_usage())?;
        }
        "help" | "?" => {
            line(out, voice_usage())?;
        }
        _ => {
            let p = Path::new(arg);
            let full = if p.is_absolute() { p.to_path_buf() } else { root.join(p) };
            if !full.is_file() {
                failure(out, &format!("未找到音频文件或未知子命令：{arg}（输入 /voice help 查看用法）"))?;
            } else {
                match crate::voice::load_audio_file(&full) {
                    Ok((bytes, fname, mime, audio_ms)) => {
                        let ws = root.to_path_buf();
                        line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                        state.status = format!("◌ 正在高精度识别音频 [{}]… (Esc 取消)", cfg.lang_badge());
                        *voice_stt = Some(runtime.spawn(async move {
                            crate::voice::transcribe_audio_bytes(&bytes, fname, mime, audio_ms, &cfg, active_model.as_ref(), Some(&ws)).await
                        }));
                    }
                    Err(e) => failure(out, &e.to_string())?,
                }
            }
        }
    }
    Ok(())
}
