#[allow(unused_imports)]
use super::*;

#[test]
pub(crate) fn terminal53_voice_escape_dismisses_picker_before_canceling_stt() -> Result<()> {
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let waiting = gate.clone();
    let mut stt: Option<tokio::task::JoinHandle<Result<TranscriptionResult>>> = Some(handle.spawn(async move {
        waiting.notified().await;
        Ok(TranscriptionResult {
            text: "late".into(),
            raw_text: "late".into(),
            detected_language: "en".into(),
            backend_used: "test".into(),
            audio_ms: 0,
            stt_ms: 0,
            polished: false,
            notice: None,
        })
    }));
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let mut state = State { live: true, ..Default::default() };
    let mut picker = voice_config_picker(&VoiceConfig::default(), None);
    picker.query = "model".into();
    state.picker = Some(picker);
    state.selected = 1;
    assert!(
        !voice_esc_cancels(&state, true, &esc),
        "Esc with the voice picker open dismisses the picker first"
    );
    let action = state.key(esc);
    assert!(matches!(action, Action::None));
    assert!(state.picker.is_none(), "voice picker dismissed");
    assert!(
        stt.is_some() && !stt.as_ref().unwrap().is_finished(),
        "pending transcription survives picker dismissal"
    );

    // Without a picker, Esc keeps its normal cancel behavior.
    assert!(voice_esc_cancels(&state, true, &esc));
    if voice_esc_cancels(&state, true, &esc)
        && let Some(task) = stt.take()
    {
        task.abort();
    }
    assert!(stt.is_none(), "Esc without a picker cancels pending transcription");
    assert!(!voice_esc_cancels(&State::default(), false, &esc), "idle Esc is unchanged");

    // Normal autosend conditions are preserved.
    let autosend = VoiceConfig { autosend: true, ..Default::default() };
    assert!(voice_completion_autosends(&autosend, false, false, false, false));
    assert!(!voice_completion_autosends(&autosend, false, true, false, false), "busy blocks autosend");
    assert!(!voice_completion_autosends(&autosend, false, false, true, false), "attached peer blocks autosend");
    assert!(voice_completion_autosends(&VoiceConfig::default(), true, false, false, false), "live mode autosends");
    assert!(!voice_completion_autosends(&VoiceConfig::default(), false, false, false, false), "autosend off inserts");
    // A transcript with unrecognized clauses is incomplete: it is inserted
    // for confirmation and never sent on its own, in autosend or live mode.
    assert!(!voice_completion_autosends(&autosend, false, false, false, true), "an incomplete transcript never autosends");
    assert!(!voice_completion_autosends(&VoiceConfig::default(), true, false, false, true), "an incomplete transcript never autosends in live mode either");
    // Nor does it fire a desktop reflex (it is not what was said).
    let reflex = VoiceConfig { reflex_enabled: true, ..Default::default() };
    assert!(voice_reflex_allowed(&reflex, false, false), "a complete transcript may fire a reflex");
    assert!(voice_reflex_allowed(&VoiceConfig::default(), true, false), "live mode may fire a reflex");
    assert!(!voice_reflex_allowed(&reflex, false, true), "an incomplete transcript fires no reflex");
    assert!(!voice_reflex_allowed(&VoiceConfig::default(), true, true), "nor in live mode");
    assert!(!voice_reflex_allowed(&VoiceConfig { reflex_enabled: false, ..Default::default() }, false, false), "reflex off and not live fires nothing");
    drop(gate);
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_picker_selection_preserves_draft_cursor_history_after_completion() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_picker_selection_preserves_draft_cursor_history_after_completion",
        "LYON_TEST_VOICE_SELECT_DONE25",
    )? {
        return Ok(());
    }
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let result = |text: &str| TranscriptionResult {
        text: text.into(),
        raw_text: text.into(),
        detected_language: "en".into(),
        backend_used: "test".into(),
        audio_ms: 100,
        stt_ms: 10,
        polished: false,
        notice: None,
    };

    // Live completion: transcript is already in the draft while the picker is open.
    let mut live = State { live: true, history: vec!["older".into()], ..Default::default() };
    live.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
    apply_live_voice_transcription(&mut live, &result("live transcript"), "✓ badge");
    assert_eq!(live.draft, "live transcript");
    live.cursor = 5;
    let (command, _) = terminal53_dispatch_voice_picker(
        &mut live,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert_eq!(live.draft, "live transcript", "live selection keeps the completed draft");
    assert_eq!(live.cursor, 5, "live selection keeps the draft cursor");
    assert_eq!(
        live.history,
        vec!["older".to_owned(), "/voice setup sensevoice-small".to_owned()],
        "history keeps old entries and records the chosen command"
    );
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));

    // Preview completion: selection takes the same actual key + command path.
    let mut preview = State {
        draft: "preview base".into(),
        cursor: "preview base".len(),
        history: vec!["preview-old".into()],
        ..Default::default()
    };
    preview.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
    apply_preview_voice_transcription(&mut preview, &result("dictation"));
    assert_eq!(preview.draft, "preview base dictation");
    preview.cursor = 4;
    let (command, _) = terminal53_dispatch_voice_picker(
        &mut preview,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert_eq!(preview.draft, "preview base dictation", "preview selection keeps the completed draft");
    assert_eq!(preview.cursor, 4, "preview selection keeps the draft cursor");
    assert_eq!(
        preview.history,
        vec!["preview-old".to_owned(), "/voice setup sensevoice-small".to_owned()],
        "preview history keeps old entries and records the chosen command"
    );
    let saved = VoiceConfig::load();
    assert_eq!(
        (saved.source.as_str(), saved.native_model.as_str(), saved.external_profile.as_str()),
        ("local", "sensevoice-small", "")
    );
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_picker_selection_preserves_draft_cursor_history_after_cancellation() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_picker_selection_preserves_draft_cursor_history_after_cancellation",
        "LYON_TEST_VOICE_SELECT_CANCEL25",
    )? {
        return Ok(());
    }
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let pending = |handle: &tokio::runtime::Handle| {
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let waiting = gate.clone();
        let task: tokio::task::JoinHandle<Result<TranscriptionResult>> = handle.spawn(async move {
            waiting.notified().await;
            Ok(TranscriptionResult {
                text: "late".into(),
                raw_text: "late".into(),
                detected_language: "en".into(),
                backend_used: "test".into(),
                audio_ms: 0,
                stt_ms: 0,
                polished: false,
                notice: None,
            })
        });
        (gate, task)
    };

    // Live cancellation: Esc dismisses the picker first, next Esc cancels the STT job.
    let (gate, task) = pending(&handle);
    let mut stt = Some(task);
    let mut live = State {
        live: true,
        draft: "kept live draft".into(),
        cursor: 4,
        history: vec!["before-cancel".into()],
        ..Default::default()
    };
    live.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
    assert!(!voice_esc_cancels(&live, true, &esc));
    assert!(matches!(live.key(esc), Action::None));
    assert!(live.picker.is_none());
    assert!(stt.is_some() && !stt.as_ref().unwrap().is_finished());
    assert!(voice_esc_cancels(&live, true, &esc));
    if let Some(task) = stt.take() {
        task.abort();
    }
    assert!(stt.is_none());
    let mut out = Screen::new(Vec::new(), true);
    let mut rec = None;
    let mut live_mode = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        &mut live,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live_mode,
        &mut tick,
        &mut install,
        false,
        "config",
        true,
    )?;
    assert!(live.picker.is_some(), "/voice config reopens the picker after cancellation");
    let (command, _) = terminal53_dispatch_voice_picker(
        &mut live,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert_eq!(live.draft, "kept live draft");
    assert_eq!(live.cursor, 4);
    assert_eq!(
        live.history,
        vec!["before-cancel".to_owned(), "/voice setup sensevoice-small".to_owned()]
    );

    // Preview cancellation: Esc cancels pending STT, then the reopened picker selection.
    let (gate2, task2) = pending(&handle);
    let mut stt = Some(task2);
    let mut preview = State {
        draft: "kept preview draft".into(),
        cursor: 5,
        history: vec!["preview-before".into()],
        ..Default::default()
    };
    assert!(voice_esc_cancels(&preview, true, &esc));
    if voice_esc_cancels(&preview, true, &esc)
        && let Some(task) = stt.take()
    {
        task.abort();
    }
    assert!(stt.is_none());
    let mut out = Screen::new(Vec::new(), true);
    let mut rec = None;
    let mut live_mode = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        &mut preview,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live_mode,
        &mut tick,
        &mut install,
        false,
        "config",
        true,
    )?;
    assert!(preview.picker.is_some());
    let (command, _) = terminal53_dispatch_voice_picker(
        &mut preview,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert_eq!(preview.draft, "kept preview draft");
    assert_eq!(preview.cursor, 5);
    assert_eq!(
        preview.history,
        vec!["preview-before".to_owned(), "/voice setup sensevoice-small".to_owned()]
    );
    let saved = VoiceConfig::load();
    assert!(saved.external_profile.is_empty() && saved.native_model == "sensevoice-small", "V3 keeps the built-in model");
    drop(gate);
    drop(gate2);
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn steering_keys_queue_promotion_commands_reply_and_voice_live() {
    // 1. Alt+Enter and Ctrl+Enter map to Action::QueueFollowUp; Shift+Enter inserts newline.
    let mut s = State {
        draft: "next independent task".into(),
        cursor: "next independent task".len(),
        ..Default::default()
    };
    let alt_action = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert!(matches!(alt_action, Action::QueueFollowUp(ref t) if t == "next independent task"));
    assert!(s.draft.is_empty());

    s.draft = "ctrl followup".into();
    s.cursor = s.draft.len();
    let ctrl_action = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(matches!(ctrl_action, Action::QueueFollowUp(ref t) if t == "ctrl followup"));
    assert!(s.draft.is_empty());

    s.draft = "line1".into();
    s.cursor = s.draft.len();
    let shift_action = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    assert!(matches!(shift_action, Action::None));
    assert_eq!(s.draft, "line1\n");

    // 2. Slash command registration & /q menu order preservation.
    assert_eq!(parse("/steer fix lint", COMMANDS), Some((Command::Steer, "fix lint")));
    assert_eq!(parse("/steer mode all", COMMANDS), Some((Command::Steer, "mode all")));
    assert_eq!(parse("/later run bench", COMMANDS), Some((Command::FollowUp, "run bench")));
    assert_eq!(parse("/followup run bench", COMMANDS), Some((Command::FollowUp, "run bench")));
    let mut q_state = State {
        draft: "/q".into(),
        cursor: 2,
        ..Default::default()
    };
    assert_eq!(q_state.entries().iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["/q", "/quit", "/queue"]);

    // 3. /queue steer [n] promotion removes only the promoted item and preserves others.
    let mut queue = std::collections::VecDeque::from([
        Job::Compact { id: "s1".into() },
        Job::Turn { id: "s1".into(), prompt: "second item".into() },
        Job::Plan { id: "s1".into(), prompt: "third plan".into() },
    ]);
    // Compact cannot be promoted and stays in queue.
    assert!(promote_queued_to_steer(&mut queue, 1, |_| Ok(())).is_err());
    assert_eq!(queue.len(), 3);
    // Out of range fails safely.
    assert!(promote_queued_to_steer(&mut queue, 9, |_| Ok(())).is_err());
    // Failed steer callback leaves queue untouched.
    assert!(promote_queued_to_steer(&mut queue, 2, |_| Err("full".into())).is_err());
    assert_eq!(queue.len(), 3);
    // Successful promotion removes item #2 and passes exact prompt.
    let mut delivered = String::new();
    let (idx, promoted) = promote_queued_to_steer(&mut queue, 2, |p| {
        delivered = p;
        Ok(())
    })
    .unwrap();
    assert_eq!(idx, 2);
    assert_eq!(promoted, "second item");
    assert_eq!(delivered, "second item");
    assert_eq!(queue.len(), 2);

    // 4. Reply::update renders Event::Steered cleanly.
    let mut out = Screen::new(Vec::<u8>::new(), false);
    let mut reply = Reply::default();
    let mut status = String::new();
    reply
        .update(
            &mut out,
            Update::Steered {
                turn_id: "sess-ui".into(),
                checkpoint: "cp2_tool_wave_skip".into(),
                delivered: Vec::new(),
                queue_depth_after: 0,
                text: "switch to sqlite".into(),
                mode: "one-at-a-time".into(),
                skipped_tools: 2,
            },
            &mut status,
        )
        .unwrap();
    let rendered = String::from_utf8(out.writer).unwrap();
    assert!(rendered.contains("switch to sqlite"), "rendered: {rendered}");
    assert!(rendered.contains('2'), "should include skipped tool count: {rendered}");

    // 5. Voice Live mid-turn steering + TTS echo guard.
    let now = crate::log::now_ms();
    crate::voice_daemon::set_last_tts_stop_ms_for_test(now);
    assert!(crate::voice_daemon::ms_since_tts_stop().is_some());
    // Ultra-short echo within guard window is filtered.
    assert!(is_voice_echo_artifact("嗯。", Some(120)));
    assert!(!voice_live_should_steer(true, true, false, false, "好的", Some(100)));
    // Substantive command steers immediately when capture did not overlap TTS playback.
    assert!(voice_live_should_steer(true, true, false, false, "先别跑全量测试改跑单元测试", Some(80)));
    // Overlapping reply TTS capture (>=4 chars!) is unconditionally rejected for both reflex and busy steering.
    assert!(!voice_live_should_steer(true, true, false, true, "先别跑全量测试改跑单元测试", Some(2000)));
    assert!(!voice_reflex_allowed_for_capture(&crate::voice::VoiceConfig::default(), true, false, true));
    assert!(voice_reflex_allowed_for_capture(&crate::voice::VoiceConfig::default(), true, false, false));
    // After guard window, even short explicit commands steer.
    assert!(voice_live_should_steer(true, true, false, false, "改用B", Some(600)));
    // Incomplete transcript never auto-steers.
    assert!(!voice_live_should_steer(true, true, true, false, "先别跑全量测试改跑单元测试", None));
    // Idle turn does not use mid-turn steer path.
    assert!(!voice_live_should_steer(true, false, false, false, "开始新任务吧", None));

    // 6. Blocker 4 & 5: Continuous mid-turn voice rearm + idle TTS/echo guard.
    assert!(voice_live_can_rearm(true, false, false, false, false, None));
    assert!(voice_live_can_rearm(true, false, false, false, false, Some(VOICE_ECHO_GUARD_MS)));
    assert!(!voice_live_can_rearm(true, false, false, false, true, None));
    assert!(!voice_live_can_rearm(true, false, false, false, false, Some(VOICE_ECHO_GUARD_MS - 1)));
    assert!(!voice_live_can_rearm(true, true, false, false, false, None));
    assert!(!voice_live_can_rearm(true, false, true, false, false, None));
    assert!(!voice_live_can_rearm(true, false, false, true, false, None));
    assert!(!voice_live_can_rearm(false, false, false, false, false, None));

    // Idle autosend must enforce TTS/echo guard AND overlapping-TTS epoch invalidation.
    let live_cfg = crate::voice::VoiceConfig::default();
    assert!(
        !voice_idle_should_autosend(&live_cfg, true, false, false, false, "这是一个很长的播报回声测试", true, false, Some(0)),
        "active TTS in voice_live must never auto-send idle utterance"
    );
    assert!(
        !voice_idle_should_autosend(&live_cfg, true, false, false, false, "好的", false, false, Some(150)),
        "post-TTS short echo tail must never auto-send idle utterance"
    );
    // Overlapping TTS epoch invalidation: even if STT finishes >450ms after TTS ended, a
    // recording that overlapped reply TTS playback MUST NOT auto-send.
    assert!(voice_capture_overlapped_tts(1, 2));
    assert!(!voice_capture_overlapped_tts(2, 2));
    assert!(
        !voice_idle_should_autosend(&live_cfg, true, false, false, false, "刚才回复里读出来的完整长句子", false, true, Some(2000)),
        "capture overlapping reply TTS must be invalidated even after the 450ms post-TTS window"
    );
    assert!(
        voice_idle_should_autosend(&live_cfg, true, false, false, false, "帮我检查一下今天的提交", false, false, Some(600)),
        "genuine idle speech after echo window auto-sends cleanly"
    );

    // 8. R3 CP3 overflow preservation: previously accepted leftover steers are NEVER dropped
    //    or overwritten even when the outer follow-up queue already holds 8 items.
    let mut full_queue: std::collections::VecDeque<Job> = (1..=8)
        .map(|i| Job::Turn {
            id: "sess-full".into(),
            prompt: format!("followup-{i}"),
        })
        .collect();
    let ch = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
    ch.push_steer("accepted-steer-1", crate::engine::SteeringSource::Terminal).unwrap();
    ch.push_steer("accepted-steer-2", crate::engine::SteeringSource::Broker).unwrap();
    let leftovers = ch.close_and_drain_remaining();
    let preserved = preserve_accepted_steers(&mut full_queue, "sess-full", leftovers);
    assert_eq!(preserved, vec!["accepted-steer-1", "accepted-steer-2"]);
    assert_eq!(full_queue.len(), 10, "all 8 existing follow-ups + 2 accepted steers must be preserved");
    assert_eq!(full_queue[0].steerable_prompt().as_deref(), Some("accepted-steer-1"));
    assert_eq!(full_queue[1].steerable_prompt().as_deref(), Some("accepted-steer-2"));
    assert_eq!(full_queue[2].steerable_prompt().as_deref(), Some("followup-1"));
    assert_eq!(full_queue[9].steerable_prompt().as_deref(), Some("followup-8"));

    // 7. Blocker 3: submit_steer returns SteerOutcome::Closed when turn channel is closed.
    let mut peer = SessionPeer::None;
    let mut closed_state = State::default();
    let mut closed_out = Screen::new(Vec::<u8>::new(), false);
    let outcome = submit_steer(
        &mut closed_out,
        &mut closed_state,
        None,
        &mut peer,
        "fallback prompt".into(),
        crate::engine::SteeringSource::Terminal,
        true,
    )
    .unwrap();
    assert_eq!(outcome, SteerOutcome::Closed);
    assert!(closed_state.draft.is_empty(), "Closed fallback must not emit failure or mutate draft");

    crate::voice_daemon::set_last_tts_stop_ms_for_test(0);
}
