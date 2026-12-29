#[allow(unused_imports)]
use super::*;

pub(crate) fn scroll_by_at(out: &mut Screen<impl Write>, state: &mut State, height: u16, rows: i32) -> io::Result<()> {
    let avail = usize::from(height.saturating_sub(FOOTER));
    let current = state
        .scroll_anchor
        .and_then(|a| anchor_to_row(out, a))
        .or_else(|| state.scroll.map(|top| top.saturating_sub(std::mem::take(&mut out.evicted_rows))));
    out.evicted_rows = 0;
    let next = scrolled(transcript_rows(out), avail, current, rows);
    if state.scroll.is_none() || next.is_none() { out.new_output = false; }
    if next == state.scroll && !out.dirty { return Ok(()); }
    state.scroll = next;
    if let Some(top) = next {
        if state.selection.is_none() { out.hide_gutter = true; }
        out.held = true;
        state.scroll_anchor = viewport_top_anchor(out, top);
        out.dirty = false;
        draw_scroll_with_selection(out, top, height, state.selection)?;
        // The footer must use the same grid as the review rows. A second size
        // query during a resize could otherwise silently exit review.
        if !out.color { return plain_input(out, state); }
        draw_title(out, state)?;
        draw_input_at(out, state, out.width as u16, height)
    } else {
        state.scroll_anchor = None;
        state.selection = None;
        out.held = false;
        repaint_at(out, state, out.width as u16, height)
    }
}

pub(crate) fn open_plugins_hub(state: &mut State, root: &Path, tools: Option<&crate::tools::Tools>) {
    let catalog = Catalog::load(root, tools);
    let lock = crate::plugins::discover(crate::plugins::load_lockfile);
    let mut items: Vec<Choice> = Vec::new();
    for (name, e) in &lock.plugins {
        let label = format!("[Plugin] {name}");
        let note = format!(
            "v{} · {} · skills:{} mcp:{} hooks:{} agents:{}",
            e.version,
            if e.enabled { "已启用" } else { "已停用" },
            e.skills,
            if e.mcp { "yes" } else { "no" },
            if e.hooks { "yes" } else { "no" },
            e.agents
        );
        items.push(Choice {
            key: format!("/plugins info {name}"),
            search: format!("plugin 插件 {name} {} {}", e.version, e.source),
            label,
            note,
        });
    }
    for skill in &catalog.skills {
        let desc = if skill.description.is_empty() {
            "Lyon 技能".to_owned()
        } else {
            skill.description.clone()
        };
        items.push(Choice {
            key: format!("skill:{}", skill.name),
            search: format!("skill 技能 {} {} {}", skill.name, skill.dir, desc),
            label: format!("[Skill] {}", skill.name),
            note: desc,
        });
    }
    for custom in &catalog.custom {
        items.push(Choice {
            key: format!("cmd:{}", custom.name),
            search: format!("command 命令 {} {}", custom.name, custom.description),
            label: format!("[Cmd] /{}", custom.name),
            note: custom.description.clone(),
        });
    }
    items.push(Choice {
        key: "/mcps".into(),
        search: "mcp 服务器 扩展 管理".into(),
        label: "[MCP] 管理 MCP 服务".into(),
        note: "查看、添加、启用或诊断 MCP 服务".into(),
    });
    items.push(Choice {
        key: "/agents".into(),
        search: "agent 代理 角色 切换".into(),
        label: "[Agent] 切换/查看代理角色".into(),
        note: "管理自定义子代理角色".into(),
    });
    items.push(Choice {
        key: "/hooks".into(),
        search: "hooks 钩子 工具拦截".into(),
        label: "[Hooks] 查看工具钩子".into(),
        note: "查看 pre_tool / post_tool 钩子配置".into(),
    });
    items.push(Choice {
        key: "/plugins reload".into(),
        search: "reload 重载 刷新 插件 扩展".into(),
        label: "[Action] 重载全部插件与扩展".into(),
        note: "重新加载本地 Hooks、Agents 与自定义命令".into(),
    });
    state.picker = Some(Picker::plugins_hub(items));
    state.selected = 0;
}

impl Drop for VoiceInstall {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl AbortOnDrop {
    pub(crate) fn new<T>(task: &tokio::task::JoinHandle<T>) -> Self {
        Self(Some(task.abort_handle()))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

pub(crate) fn retained_voice_config(cfg: &crate::voice::VoiceConfig) -> String {
    if cfg.needs_initial_setup() { "尚未配置语音模型".to_owned() }
    else { format!("已保留原有语音配置：{}", voice_config_summary(cfg)) }
}

/// Abandons the streaming side of a recording on every cancellation path
/// (Esc, Ctrl+C, barge-in, recorder failure, leaving `/voice live`, re-arm in
/// live mode): the in-flight preview task, which owns the session, is aborted,
/// the partial subtitle is dropped, the session is replaced by a fresh one and
/// the on-flag cleared, so the next recording inherits no committed clause,
/// cursor, VAD state or pending preview from the cancelled capture.
pub(crate) fn cancel_voice_streaming(
    stream_on: &mut bool,
    stream: &mut crate::voice::StreamSession,
    partial: &mut String,
    preview: &mut Option<PendingVoiceTick>,
) {
    if let Some((p, _guard)) = preview.take() {
        p.abort();
    }
    stream.abort_all_tasks();
    partial.clear();
    *stream = crate::voice::StreamSession::default();
    *stream_on = false;
}

/// Finalizes a streamed capture. `pending` is the streaming tick that was in
/// flight when the recorder stopped: it owns the session and may hold a frozen
/// clause, so it is awaited rather than dropped. The uncommitted tail is taken
/// from the freshest full recording (everything after the last committed sample,
/// including audio that arrived after the last VAD tick), decoded once, and a
/// tail that held speech but produced nothing under the warm preview is decoded
/// again with the full engine instead of being dropped. The final clause gets
/// its Layer 2 polish task like every clause before it.
pub(crate) async fn voice_stream_finish(
    mut session: crate::voice::StreamSession,
    pending: Option<PendingVoiceTick>,
    samples: Vec<i16>,
    cfg: crate::voice::VoiceConfig,
    model: Option<crate::model::Model>,
    ws: Option<std::path::PathBuf>,
) -> Result<crate::voice::TranscriptionResult> {
    let started = std::time::Instant::now();
    if let Some((task, _guard)) = pending
        && let Ok((returned, step)) = task.await {
            session = returned;
            if let Some(step) = step {
                if let Some(failed) = step.fallback {
                    let index = failed.index;
                    session.attach_fallback_with_audio(index, spawn_clause_fallback(tokio::runtime::Handle::current(), failed.pcm.clone(), &cfg, model.as_ref(), ws.as_deref()), failed.pcm);
                }
                if let Some(clause) = step.committed_now {
                    session.attach_polish(spawn_clause_polish(model.as_ref(), &clause, &cfg, ws.as_deref()));
                }
            }
        }
    let pcfg = cfg.clone();
    let uncommitted = samples.get(session.cursor()..).unwrap_or_default().to_vec();
    // Set when the full-engine re-decode of a failed warm tail itself failed
    // (typically a sub-250 ms voiced tail): the committed clauses stand as the
    // result and the whole-buffer fallback below is not retried for the same audio.
    let mut tail_fallback_failed = false;
    let mut retry_failures = 0usize;
    if !uncommitted.is_empty() {
        match session
            .finish(&uncommitted, |pcm| {
                let pcfg = pcfg.clone();
                async move { crate::voice_daemon::preview_partial_warm(&pcm, crate::voice::SAMPLE_RATE, &pcfg).await }
            })
            .await
        {
            crate::voice::FinishOutcome::Clause(clause) => {
                session.attach_polish(spawn_clause_polish(model.as_ref(), &clause, &cfg, ws.as_deref()));
            }
            crate::voice::FinishOutcome::Clauses(clauses) => {
                // Several clauses buffered after the last tick: each gets its own polish task.
                let handles = clauses.iter().map(|c| spawn_clause_polish(model.as_ref(), c, &cfg, ws.as_deref())).collect();
                session.attach_polishes(handles);
            }
            crate::voice::FinishOutcome::DecodeFailed { start, samples: len, committed } => {
                // Speech in the tail but no warm decode: re-decode from the failed
                // clause to the end of the buffer with the full engine, so the later
                // pending clauses and the final tail are not lost either. The
                // clauses drained before the failure are already committed in the
                // session and get their async polish slots like any other clause.
                session.attach_polishes(committed.iter().map(|c| spawn_clause_polish(model.as_ref(), c, &cfg, ws.as_deref())).collect());
                let tail = uncommitted.get(start..).filter(|t| t.len() >= len).unwrap_or(&uncommitted).to_vec();
                let tail_decode = tokio::time::timeout(FINAL_DECODE_TIMEOUT, crate::voice::transcribe_pcm(tail.clone(), &cfg, model.as_ref(), ws.as_deref()));
                match tail_decode.await.unwrap_or_else(|_| Err("识别超时".into())) {
                    Ok(res) => {
                        let text = crate::voice::filter_hallucination(&res.text).unwrap_or(res.text);
                        if !text.trim().is_empty() {
                            session.push_final_clause(&text, uncommitted.len());
                        }
                    }
                    // A voiced tail shorter than 250 ms (or any other conditioning
                    // failure) must not discard the clauses committed so far; the
                    // missing speech is reported below, and the error only surfaces
                    // when nothing at all was recognized.
                    Err(e) if session.committed_count() == 0 => return Err(e),
                    Err(_) => {
                        tail_fallback_failed = true;
                        retry_failures += 1;
                    }
                }
            }
            crate::voice::FinishOutcome::Nothing => {}
        }
    }
    let raw = session.committed_text();
    // Fallback clauses are essential: each gets its own bounded wait (they do not
    // compete with the optional polish budget), and any audio still undecoded is
    // transcribed again below, whatever else was already recognized: a short tail
    // clause must not be silently dropped because an earlier clause succeeded. The
    // retries share one more bounded budget so a stuck engine cannot stall the finish.
    // Each retry lands back in its own clause (`restore_clause`), so speech decoded
    // late keeps its place in the transcript instead of being appended at the end.
    let (polished, undecoded) = session.resolve_with(std::time::Duration::from_millis(2_500), std::time::Duration::from_millis(4_000)).await;
    let changed = polished != raw;
    let retry_by = std::time::Instant::now() + std::time::Duration::from_millis(4_000);
    for (attempted, (index, pcm)) in undecoded.iter().enumerate() {
        let left = retry_by.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            retry_failures += undecoded.len() - attempted;
            break;
        }
        match tokio::time::timeout(left, crate::voice::transcribe_pcm(pcm.clone(), &cfg, model.as_ref(), ws.as_deref())).await {
            Ok(Ok(res)) => {
                let extra = crate::voice::filter_hallucination(&res.text).unwrap_or(res.text);
                session.restore_clause(*index, &extra);
            }
            outcome => {
                // The retry produced no text (engine refusal, deadline or an
                // empty decode): the fallback task left running for this clause
                // is the last chance for its audio. A finished one is harvested
                // at once; a running one gets the remaining retry time, so speech
                // it recognized is not discarded together with the failed retry.
                let exhausted = outcome.is_err();
                let late = match session.take_fallback_task(*index) {
                    Some(task) if task.is_finished() => task.await.ok().flatten(),
                    Some(task) => {
                        let mut abort = AbortOnDrop::new(&task);
                        let left = retry_by.saturating_duration_since(std::time::Instant::now());
                        if left.is_zero() {
                            // Nothing to wait with, but the task is not lost: it
                            // is parked back so a later retry or resolve can get it.
                            abort.disarm();
                            session.park_fallback_task(*index, Some(task));
                            None
                        } else {
                            tokio::time::timeout(left, task).await.ok().and_then(|joined| joined.ok()).flatten()
                        }
                    }
                    None => None,
                };
                let late = late
                    .map(|text| crate::voice::filter_hallucination(&text).unwrap_or(text))
                    .filter(|text| !text.trim().is_empty());
                if let Some(text) = late {
                    session.restore_clause(*index, &text);
                } else {
                    retry_failures += if exhausted { undecoded.len() - attempted } else { 1 };
                    if exhausted {
                        break;
                    }
                }
            }
        }
    }
    tail_fallback_failed |= retry_failures > 0;
    let final_text = session.committed_text();
    let changed = changed || final_text != polished;
    let text = crate::voice::filter_hallucination(&final_text).unwrap_or(final_text.clone());
    let short = text.chars().filter(|c| !c.is_whitespace()).count() < 2;
    if short && !tail_fallback_failed {
        // The whole-buffer decode must hold real text: a result whose only content
        // was filler (removed by the local polish) is a failure, not a transcript.
        // Like every other engine call in this finish it is bounded: a hung
        // decoder surfaces as a failure instead of holding finalization open.
        let res = tokio::time::timeout(FINAL_DECODE_TIMEOUT, crate::voice::transcribe_pcm(samples, &cfg, model.as_ref(), ws.as_deref()))
            .await
            .map_err(|_| "语音识别失败：识别超时".to_owned())??;
        if res.text.trim().is_empty() {
            return Err("语音识别失败：没有识别到任何语音".into());
        }
        return Ok(res);
    }
    // Nothing recognizable came out of the whole capture: that is a failure,
    // not a transcript. A result whose only content is the diagnostic would be
    // auto-submitted by live mode and read back as if it were speech.
    let notice = (retry_failures > 0).then(|| format!("〔有 {retry_failures} 句未能识别〕"));
    if text.trim().is_empty() {
        let reason = notice.as_deref().unwrap_or("没有识别到任何语音");
        return Err(format!("语音识别失败：{reason}").into());
    }
    Ok(crate::voice::TranscriptionResult {
        text,
        raw_text: final_text,
        detected_language: cfg.lang_badge().to_owned(),
        backend_used: "local".into(),
        audio_ms: (samples.len() as f64 / (crate::voice::SAMPLE_RATE as f64 / 1000.0)) as u32,
        stt_ms: started.elapsed().as_millis() as u32,
        polished: changed,
        notice,
    })
}

pub(crate) fn is_voice_echo_artifact(text: &str, ms_since_tts_stop: Option<u64>) -> bool {
    let cleaned: String = text
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !c.is_ascii_punctuation()
                && !matches!(c, '，' | '。' | '！' | '？' | '、' | '；' | '：')
        })
        .collect();
    if cleaned.is_empty() {
        return true;
    }
    ms_since_tts_stop.is_some_and(|ms| ms < VOICE_ECHO_GUARD_MS)
        && cleaned.chars().count() < VOICE_ECHO_MIN_CHARS
}

pub(crate) fn voice_live_should_steer(
    voice_live: bool,
    busy: bool,
    incomplete: bool,
    overlapped_tts: bool,
    text: &str,
    ms_since_tts_stop: Option<u64>,
) -> bool {
    voice_live
        && busy
        && !incomplete
        && !overlapped_tts
        && !text.trim().is_empty()
        && !is_voice_echo_artifact(text, ms_since_tts_stop)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn voice_completion_autosends(
    cfg: &crate::voice::VoiceConfig,
    voice_live: bool,
    busy: bool,
    attached: bool,
    incomplete: bool,
) -> bool {
    !incomplete && (cfg.autosend || voice_live) && !busy && !attached
}

pub(crate) fn apply_preview_voice_transcription(
    state: &mut State,
    res: &crate::voice::TranscriptionResult,
) {
    let badge = format!(
        "✓ 语音识别 [{} · {:.1}s · {}ms{}]",
        res.detected_language,
        res.audio_ms as f32 / 1000.0,
        res.stt_ms,
        if res.polished { " · 精校" } else { "" }
    );
    insert_voice_completion_text(state, &res.text);
    let notice = res.notice.as_deref().map(|n| format!(" · {n}")).unwrap_or_default();
    state.ephemeral_hint = Some((
        format!("{badge}{notice} · 已填入输入框（连接模型后按 Enter 发送）"),
        std::time::Instant::now(),
    ));
}

pub(crate) fn select_voice_local<W: Write>(
    out: &mut Screen<W>,
    runtime: &tokio::runtime::Handle,
    install: &mut VoiceInstall,
    spec: &'static crate::voice::NativeModelSpec,
) -> Result<()> {
    let previous = crate::voice::VoiceConfig::load();
    let selected = local_voice_selection(&previous, spec.id);
    let effective = crate::voice::preferred_native_model_id(&selected);
    let spec = crate::voice::find_native_spec(effective).unwrap_or(spec);
    if voice_native_ready(spec.id) {
        let cfg = local_voice_selection(&previous, spec.id);
        match cfg.save() {
            Ok(()) => {
                install.cancel();
                line(
                out,
                &format!(
                    "✓ 已切换本地原生语音小模型 [{}]（已就绪，离线可用）。按 Alt+V / F8 录音；输入 /voice 更换配置。",
                    spec.id
                ),
                )?;
            }
            Err(error) => failure(out, &format!("无法保存语音配置：{error}（{}）", retained_voice_config(&previous)))?,
        }
    } else {
        install.start(runtime, spec.id);
        line(
            out,
            &format!(
                "正在后台下载本地原生语音小模型 [{}]（约 {} MiB，按地区自动选择 Gitee / GitHub 源；下载时终端仍可操作，就绪后自动启用）。",
                spec.id, spec.size_mb
            ),
        )?;
    }
    Ok(())
}
