use super::{PendingVoiceTick, cancel_voice_streaming, spawn_voice_preview};
use crate::voice::{SAMPLE_RATE, StreamSession};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

fn tone(frames: usize) -> Vec<i16> {
    let frame = SAMPLE_RATE as usize / 50;
    (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect()
}

/// Ctrl+C, Esc, barge-in and leaving `/voice live` all leave no committed
/// clause, cursor, VAD state, partial subtitle or in-flight preview task from
/// the cancelled capture behind, and the on-flag is cleared so the next
/// recording opens a fresh session.
#[tokio::test]
async fn cancel_resets_stream_session_partial_and_preview_for_the_next_recording() {
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let mut on = false;
    assert!(!on, "idle before the first recording");
    on = true;
    let mut session = StreamSession::default();
    let mut preview: Option<PendingVoiceTick> = None;
    let pcm = [tone(60), vec![0i16; pause * frame]].concat();
    session.tick(&pcm, |_| async { Some("旧录音".to_owned()) }).await.expect("a clause commits");
    assert!(preview.is_none(), "no preview in flight before the first tick");
    assert_eq!(session.committed_count(), 1);
    assert!(session.cursor() > 0);
    let mut partial = format!("{}尾巴", session.committed_text());
    // An in-flight preview tick owns the session (and its committed clause)
    // while it decodes; the guard proves the abort actually dropped it.
    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let mut in_flight = std::mem::take(&mut session);
    assert_eq!(in_flight.committed_count(), 1);
    let polish_guard = Arc::new(AtomicBool::new(false));
    let polish_flag = polish_guard.clone();
    let polish_started = Arc::new(AtomicBool::new(false));
    let polish_started_flag = polish_started.clone();
    let polish = tokio::spawn(async move {
        let _guard = Dropped(polish_flag);
        polish_started_flag.store(true, Ordering::SeqCst);
        std::future::pending::<()>().await;
        None
    });
    in_flight.attach_polish(Some(polish));
    let guard = Arc::new(AtomicBool::new(false));
    let task_guard = guard.clone();
    let preview_started = Arc::new(AtomicBool::new(false));
    let preview_started_flag = preview_started.clone();
    preview = Some(spawn_voice_preview(&tokio::runtime::Handle::current(), async move {
        let _guard = Dropped(task_guard);
        preview_started_flag.store(true, Ordering::SeqCst);
        let _session = in_flight;
        std::future::pending::<()>().await;
        (StreamSession::default(), None)
    }));
    while !polish_started.load(Ordering::SeqCst) || !preview_started.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }

    cancel_voice_streaming(&mut on, &mut session, &mut partial, &mut preview);
    assert!(!on, "voice_stream_on is cleared");
    assert!(preview.is_none(), "the pending preview task is aborted, not left to be harvested into the next recording");
    assert!(partial.is_empty(), "the partial subtitle of the cancelled capture is dropped");
    assert_eq!(session.committed_count(), 0, "no clause from the cancelled recording survives");
    assert_eq!(session.cursor(), 0);
    // The aborted task runs its drop path on the runtime before it is reaped.
    for flag in [&guard, &polish_guard] {
        let mut waited = 0;
        while !flag.load(Ordering::SeqCst) && waited < 50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            waited += 1;
        }
        assert!(flag.load(Ordering::SeqCst), "the aborted preview task released its session-owned polish task");
    }
    let step = session.tick(&pcm, |_| async { Some("新录音".to_owned()) }).await;
    assert_eq!(step.unwrap().committed_now.as_deref(), Some("新录音"), "the next recording starts from scratch");
}

/// Enter while streaming must finalize the stream (frozen clauses plus the
/// in-flight preview), not cancel it; only Esc abandons. The decision must be
/// made on the session as it is when the key arrives, i.e. before any cancel.
#[tokio::test]
async fn enter_finalizes_the_stream_instead_of_cancelling_it() {
    use super::{VoiceStopAction, voice_stop_action};
    assert_eq!(voice_stop_action(1, false), VoiceStopAction::FinalizeStream, "a frozen clause is finalized");
    assert_eq!(voice_stop_action(0, true), VoiceStopAction::FinalizeStream, "an in-flight preview is finalized");
    assert_eq!(voice_stop_action(2, true), VoiceStopAction::FinalizeStream);
    assert_eq!(voice_stop_action(0, false), VoiceStopAction::FinalizePlain, "nothing to keep: one plain decode");
    // Cancelling first would make the finalize branch unreachable: the
    // decision must run while the session is intact, so after a cancel the
    // only outcome is the plain decode.
    let mut on = true;
    let mut session = StreamSession::default();
    let mut partial = String::new();
    let mut preview: Option<PendingVoiceTick> = None;
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let pcm = [tone(60), vec![0i16; pause * frame]].concat();
    session.tick(&pcm, |_| async { Some("旧录音".to_owned()) }).await.expect("a clause commits");
    assert_eq!(voice_stop_action(session.committed_count(), preview.is_some()), VoiceStopAction::FinalizeStream);
    cancel_voice_streaming(&mut on, &mut session, &mut partial, &mut preview);
    assert_eq!(voice_stop_action(session.committed_count(), preview.is_some()), VoiceStopAction::FinalizePlain, "a cancel before the decision loses the stream");
}

/// Disabling live mode drops the recorder outside the capture loop; the loop
/// must then treat the streaming state as orphaned and reset it, so the next
/// recording never inherits the previous clauses, cursor or partial subtitle.
#[tokio::test]
async fn a_stream_without_recorder_is_reset_before_the_next_recording() {
    use super::voice_stream_orphaned;
    assert!(!voice_stream_orphaned(true, false), "idle: nothing to reset");
    assert!(!voice_stream_orphaned(true, true), "a recording in progress keeps its stream");
    assert!(!voice_stream_orphaned(false, false), "no recorder and no stream");
    assert!(voice_stream_orphaned(false, true), "live mode switched off: the stream is orphaned");
    // The reset is the same one the Esc path uses; after it a new recording
    // starts from a clean session and the stale preview task is gone.
    let mut on = true;
    let mut session = StreamSession::default();
    let mut partial = String::new();
    let mut preview: Option<PendingVoiceTick>;
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let pcm = [tone(60), vec![0i16; pause * frame]].concat();
    session.tick(&pcm, |_| async { Some("旧录音".to_owned()) }).await.expect("a clause commits");
    let in_flight = std::mem::take(&mut session);
    preview = Some(spawn_voice_preview(&tokio::runtime::Handle::current(), async move {
        let _session = in_flight;
        std::future::pending::<()>().await;
        (StreamSession::default(), None)
    }));
    tokio::task::yield_now().await;
    partial.push_str("旧录音");
    if voice_stream_orphaned(false, on) {
        cancel_voice_streaming(&mut on, &mut session, &mut partial, &mut preview);
    }
    assert!(!on && preview.is_none() && partial.is_empty(), "the orphaned stream is fully reset");
    assert_eq!(session.committed_count(), 0);
    assert_eq!(session.cursor(), 0);
    let step = session.tick(&pcm, |_| async { Some("新录音".to_owned()) }).await;
    assert_eq!(step.unwrap().committed_now.as_deref(), Some("新录音"), "the next recording starts from scratch");
}

#[tokio::test]
async fn cancelled_finalization_before_first_poll_aborts_captured_preview() {
    use super::spawn_voice_preview;
    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    let task_dropped = dropped.clone();
    let started = Arc::new(AtomicBool::new(false));
    let task_started = started.clone();
    let (task, guard) = spawn_voice_preview(&tokio::runtime::Handle::current(), async move {
        let _guard = Dropped(task_dropped);
        task_started.store(true, Ordering::SeqCst);
        std::future::pending::<()>().await;
        (StreamSession::default(), None)
    });
    while !started.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    let pending: Option<PendingVoiceTick> = Some((task, guard));
    let finalization = async move {
        let _captured = pending;
        std::future::pending::<()>().await;
    };
    drop(finalization);
    let mut waited = 0;
    while !dropped.load(Ordering::SeqCst) && waited < 50 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 1;
    }
    assert!(dropped.load(Ordering::SeqCst), "captured preview detached before finalization poll");
}

#[test]
fn voice_key_path_activates_stops_and_cancels_capture() {
    use super::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Picker, State, VoiceKeyRoute,
        voice_key_route,
    };
    let alt_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
    let f8 = KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE);
    let plain_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let mut release_enter = enter;
    release_enter.kind = KeyEventKind::Release;
    let idle = State::default();
    assert_eq!(voice_key_route(false, false, &idle, &alt_v), Some(VoiceKeyRoute::StartRecording));
    assert_eq!(voice_key_route(false, false, &idle, &f8), Some(VoiceKeyRoute::StartRecording));
    assert_eq!(voice_key_route(false, false, &idle, &plain_v), None);
    let modal = State {
        picker: Some(Picker::sessions(vec![], None, &Default::default())),
        ..State::default()
    };
    assert_eq!(voice_key_route(false, false, &modal, &alt_v), None);
    // While capturing, shortcut repeats never restart or stop the active capture.
    assert_eq!(voice_key_route(true, false, &idle, &alt_v), Some(VoiceKeyRoute::IgnoreShortcut));
    assert_eq!(voice_key_route(true, false, &idle, &f8), Some(VoiceKeyRoute::IgnoreShortcut));
    assert_eq!(voice_key_route(true, false, &idle, &enter), Some(VoiceKeyRoute::FinishRecording));
    assert_eq!(voice_key_route(true, false, &idle, &esc), Some(VoiceKeyRoute::CancelRecording));
    assert_eq!(voice_key_route(true, false, &idle, &release_enter), None);
    // Finalization keeps frozen clauses / an in-flight preview; Esc never stops via this path.
    assert_eq!(voice_key_route(false, true, &idle, &esc), Some(VoiceKeyRoute::CancelTranscription));
    assert_eq!(voice_key_route(false, true, &idle, &enter), None);
    assert_eq!(voice_key_route(false, true, &modal, &esc), None);
}

#[test]
fn voice_cancellation_and_delivery_guards_never_submit_unintended_prompt() {
    use super::{
        State, VoiceStopAction, apply_voice_live_draft, restore_voice_draft_base,
        voice_idle_should_autosend, voice_stop_action,
    };
    let mut state = State::default();
    state.fill_draft("已有草稿".into());
    let mut base = Some(state.draft.clone());
    apply_voice_live_draft(&mut state, base.as_deref(), "临时识别");
    assert_eq!(state.draft, "已有草稿 临时识别");
    restore_voice_draft_base(&mut state, &mut base);
    assert_eq!(state.draft, "已有草稿");
    assert_eq!(state.cursor, state.draft.len());
    assert!(base.is_none());
    assert_eq!(voice_stop_action(0, false), VoiceStopAction::FinalizePlain);
    assert_eq!(voice_stop_action(1, false), VoiceStopAction::FinalizeStream);
    assert_eq!(voice_stop_action(0, true), VoiceStopAction::FinalizeStream);
    let mut cfg = crate::voice::VoiceConfig { autosend: true, ..Default::default() };
    assert!(voice_idle_should_autosend(&cfg, false, false, false, false, "识别完成", false, false, None));
    assert!(!voice_idle_should_autosend(&cfg, false, false, false, false, "", false, false, None));
    assert!(!voice_idle_should_autosend(&cfg, false, false, false, true, "识别完成", false, false, None));
    assert!(!voice_idle_should_autosend(&cfg, false, true, false, false, "识别完成", false, false, None));
    assert!(!voice_idle_should_autosend(&cfg, false, false, true, false, "识别完成", false, false, None));
    assert!(!voice_idle_should_autosend(&cfg, true, false, false, false, "识别完成", true, false, None));
    assert!(!voice_idle_should_autosend(&cfg, false, false, false, false, "好", false, false, Some(100)));
    cfg.autosend = false;
    assert!(!voice_idle_should_autosend(&cfg, false, false, false, false, "识别完成", false, false, None));
}

#[tokio::test]
async fn pause_boundary_commits_at_threshold_and_cancel_discards_the_clause() {
    let frame = SAMPLE_RATE as usize / 50;
    let pause_frames = crate::voice::PAUSE_COMMIT_MS as usize / 20;
    let speech = tone(60);
    let mut session = StreamSession::default();
    let below = [speech.clone(), vec![0i16; (pause_frames - 1) * frame]].concat();
    let step = session
        .tick(&below, |_| async { Some("不该提前提交".to_owned()) })
        .await
        .unwrap();
    assert!(step.committed_now.is_none(), "just below the pause boundary must stay a preview: {step:?}");
    assert_eq!(session.committed_count(), 0);
    let at = [speech, vec![0i16; pause_frames * frame]].concat();
    let step = session
        .tick(&at, |_| async { Some("边界提交".to_owned()) })
        .await
        .unwrap();
    assert_eq!(step.committed_now.as_deref(), Some("边界提交"));
    assert_eq!(session.committed_count(), 1);
    let mut on = true;
    let mut partial = session.committed_text();
    let mut preview = None;
    cancel_voice_streaming(&mut on, &mut session, &mut partial, &mut preview);
    assert!(!on && partial.is_empty());
    assert_eq!(session.committed_count(), 0);
    assert_eq!(session.cursor(), 0);
}

#[tokio::test]
async fn stalled_model_installation_is_aborted_by_cancel_and_drop() {
    use super::VoiceInstall;
    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    for drop_path in [false, true] {
        let flag = Arc::new(AtomicBool::new(false));
        let task_flag = flag.clone();
        let started = Arc::new(AtomicBool::new(false));
        let started_flag = started.clone();
        let task = tokio::spawn(async move {
            let _guard = Dropped(task_flag);
            started_flag.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
            unreachable!()
        });
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        let mut install = VoiceInstall {
            generation: 0,
            target: Some("sensevoice-small".into()),
            task: Some(task),
        };
        if drop_path {
            drop(install);
        } else {
            install.cancel();
        }
        let mut waited = 0;
        while !flag.load(Ordering::SeqCst) && waited < 50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            waited += 1;
        }
        assert!(flag.load(Ordering::SeqCst), "stalled download task survived drop_path={drop_path}");
    }
}

#[test]
fn voice_live_draft_streams_rolls_back_and_never_duplicates() {
    use super::{State, apply_live_voice_transcription, apply_voice_live_draft, restore_voice_draft_base};
    // 1. Streaming into an empty input box moves cursor to end.
    let mut state = State::default();
    let mut base = Some(state.draft.clone());
    apply_voice_live_draft(&mut state, base.as_deref(), "你好");
    assert_eq!(state.draft, "你好");
    assert_eq!(state.cursor, "你好".len());
    apply_voice_live_draft(&mut state, base.as_deref(), "你好 世界");
    assert_eq!(state.draft, "你好 世界");
    assert_eq!(state.cursor, "你好 世界".len());

    // 2. Finalization restores base before inserting final text: ZERO duplicate text.
    restore_voice_draft_base(&mut state, &mut base);
    assert!(base.is_none());
    assert_eq!(state.draft, "");
    let res = crate::voice::TranscriptionResult {
        text: "你好，世界。".into(),
        raw_text: "你好 世界".into(),
        detected_language: "zh".into(),
        backend_used: "daemon:sensevoice-small".into(),
        audio_ms: 1200,
        stt_ms: 140,
        polished: true,
        notice: None,
    };
    apply_live_voice_transcription(&mut state, &res, "✓");
    assert_eq!(state.draft, "你好，世界。");

    // 3. Existing draft prefix is preserved with clean spacing and restored on cancel.
    state.fill_draft("请帮我检查".into());
    let mut base = Some(state.draft.clone());
    apply_voice_live_draft(&mut state, base.as_deref(), "Cargo.toml 依赖");
    assert_eq!(state.draft, "请帮我检查 Cargo.toml 依赖");
    assert_eq!(state.cursor, state.draft.len());
    // Cancel rolls back cleanly without polluting the prompt.
    restore_voice_draft_base(&mut state, &mut base);
    assert!(base.is_none());
    assert_eq!(state.draft, "请帮我检查");
    assert_eq!(state.cursor, "请帮我检查".len());

    // 4. Existing draft ending with newline or space does not add a double space.
    state.fill_draft("第一行\n".into());
    let mut base = Some(state.draft.clone());
    apply_voice_live_draft(&mut state, base.as_deref(), "第二行");
    assert_eq!(state.draft, "第一行\n第二行");
    restore_voice_draft_base(&mut state, &mut base);
    apply_live_voice_transcription(&mut state, &res, "✓");
    assert_eq!(state.draft, "第一行\n你好，世界。");
}
