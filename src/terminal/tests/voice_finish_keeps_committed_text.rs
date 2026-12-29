use super::{PendingVoiceTick, voice_stream_finish};
use crate::voice::{SAMPLE_RATE, StreamSession, VoiceConfig};

/// A fallback clause whose own task outran its budget is left running. When
/// the caller's full-engine retry for the same audio then fails (here: no
/// engine installed), the task is harvested instead of the clause being
/// reported as unrecognized: speech the task produced in the meantime is
/// kept, in its place, and no notice claims it is missing.
#[tokio::test]
async fn a_fallback_task_that_lands_after_its_budget_is_harvested_when_the_retry_fails() {
    let mut session = StreamSession::default();
    session.committed = vec![String::new()];
    session.polish = vec![None];
    // The task lands 50 ms in: past a zero polish budget, well inside the retry budget.
    let task = tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        Some("迟到识别出的一句话".to_owned())
    });
    session.attach_fallback_with_audio(0, Some(task), vec![1, 2, 3, 4]);
    // No trailing audio after the cursor; clause 0's retry fails on its 4-sample
    // slice, so the late fallback task is harvested and nothing is missing.
    let cfg = VoiceConfig { polish: false, ..Default::default() };
    let res = voice_stream_finish(session, None, Vec::new(), cfg, None, None).await;
    let res = res.expect("the late fallback text keeps the finish successful");
    assert_eq!(res.text, "迟到识别出的一句话", "the harvested text lands in its clause");
    assert!(res.notice.is_none(), "nothing is reported missing: {:?}.", res.notice);
}

/// A fallback task still running when its retry fails too, with no retry
/// budget left, is parked back on its clause rather than dropped.
#[tokio::test]
async fn a_fallback_task_outliving_the_retry_is_parked_not_dropped() {
    let mut session = StreamSession::default();
    session.committed = vec![String::new()];
    session.polish = vec![None];
    let task = tokio::spawn(std::future::pending::<Option<String>>());
    session.attach_fallback_with_audio(0, Some(task), vec![1, 2, 3, 4]);
    let taken = session.take_fallback_task(0).expect("the task is parked on the clause");
    assert!(!taken.is_finished(), "it is still running");
    session.park_fallback_task(0, Some(taken));
    assert!(session.take_fallback_task(0).is_some(), "parking puts it back for a later harvest");
    assert_eq!(session.fallback_audio(0), Some(&[1, 2, 3, 4][..]), "and the audio is still there for a retry");
    if let Some(t) = session.take_fallback_task(0) { t.abort() }
}

/// A voiced tail shorter than 250 ms fails conditioning in the full-engine
/// fallback (`voice::condition_audio` rejects it before any decode). The
/// clauses already committed by the streaming session are the transcription;
/// the missing tail is reported as a `notice` apart from the text (never
/// dropped silently, never submitted as speech) and the raw text keeps only
/// what was actually recognized. A capture where *nothing* was recognized is
/// an error, not a diagnostic-only transcript that live mode would submit.
#[tokio::test]
async fn short_voiced_tail_failure_keeps_committed_clauses() {
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
    let mut session = StreamSession::default();
    let pcm = [tone(60), vec![0i16; pause * frame]].concat();
    session.tick(&pcm, |_| async { Some("已提交的第一句".to_owned()) }).await.expect("a clause commits");
    let cursor = session.cursor();
    // 100 ms of voiced audio after the cursor: below the 250 ms conditioning floor.
    let samples = [pcm, tone(5)].concat();
    assert_eq!(session.cursor(), cursor);
    let cfg = VoiceConfig { polish: false, ..Default::default() };
    let pending: Option<PendingVoiceTick> = None;

    let res = voice_stream_finish(session, pending, samples.clone(), cfg.clone(), None, None).await;
    let res = res.expect("the committed clause survives a failing tail fallback");
    assert_eq!(res.text, "已提交的第一句");
    assert_eq!(res.notice.as_deref(), Some("〔有 1 句未能识别〕"), "the diagnostic rides along, outside the text");
    assert_eq!(res.raw_text, "已提交的第一句");
    assert!(!res.polished);

    // Nothing committed at all: the conditioning error is reported, not swallowed.
    let res = voice_stream_finish(StreamSession::default(), None, tone(5), cfg, None, None).await;
    let err = res.expect_err("a capture with no committed clause reports the failure");
    assert!(err.to_string().contains("录音过短"), "{err}");
}

/// Every clause of the capture failed to decode and nothing was committed:
/// the finish is an error, never a successful result whose only content is
/// the diagnostic — live mode auto-submits `Ok` results as speech.
#[tokio::test]
async fn capture_with_only_failed_clauses_is_an_error_not_a_transcript() {
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
    let pcm = [tone(6), vec![0i16; pause * frame], tone(6)].concat();
    // The warm path refuses every clause: after the bounded retries the first
    // one is frozen as an empty placeholder handed to the fallback.
    let mut session = StreamSession::default();
    let mut step = None;
    for _ in 0..=usize::from(crate::voice::MAX_COMMIT_RETRIES) {
        step = session.tick(&pcm, |_| async { None }).await;
    }
    let step = step.expect("the exhausted clause is decided");
    assert!(step.fallback.is_some(), "the placeholder is handed to the fallback: {step:?}");
    assert_eq!(session.committed_text(), "");
    let cfg = VoiceConfig { polish: false, ..Default::default() };
    // No engine: the fallback retry of the undecoded clause fails too.
    let res = voice_stream_finish(session, None, pcm, cfg, None, None).await;
    let err = res.expect_err("nothing recognized is an error, not a diagnostic-only transcript");
    assert!(err.to_string().contains("未能识别"), "{err}");
}

/// F1: the synchronous terminal loop harvests a finished preview tick with no
/// runtime entered. `tokio::spawn` panics there ("there is no reactor running");
/// the fallback task must go through the runtime handle the loop owns.
#[test]
fn clause_fallback_spawns_from_a_thread_without_an_entered_runtime() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let handle = rt.handle().clone();
    let cfg = VoiceConfig::default();
    let model = crate::model::Model::new("http://127.0.0.1:1/v1", None, "fixture").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err(), "the terminal loop runs with no runtime entered");
        let spawned = super::spawn_clause_fallback(handle, vec![0i16; 160], &cfg, Some(&model), None);
        tx.send(spawned.is_some()).unwrap();
        // A direct `tokio::spawn` is what used to happen here: it must still panic.
        let direct = std::panic::catch_unwind(|| {
            tokio::spawn(async {});
        });
        direct.is_err()
    });
    let spawned = rx.recv().unwrap();
    assert!(spawned, "a model is configured: the fallback task is spawned");
    assert!(worker.join().unwrap(), "tokio::spawn without an entered runtime still panics (the premise of the fix)");
    rt.shutdown_background();
}

/// F1/F4: the fallback spawned from the synchronous loop is attached with its
/// audio, so a placeholder it never fills is reported for a retry instead of
/// being silently dropped.
#[tokio::test]
async fn sync_loop_fallback_keeps_its_audio_for_the_final_retry() {
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
    // The warm path refuses a short first clause until its retries are spent:
    // the real freeze path leaves a placeholder with its audio.
    let mut session = StreamSession::default();
    let pcm = [tone(6), vec![0i16; pause * frame], tone(30), vec![0i16; pause * frame]].concat();
    let mut placeholder = None;
    for _ in 0..=usize::from(crate::voice::MAX_COMMIT_RETRIES) {
        let step = session.tick(&pcm, |_| async { None }).await.expect("a commit is proposed");
        if let Some(failed) = step.fallback {
            placeholder = Some(failed);
            break;
        }
    }
    let failed = placeholder.expect("the retries are spent and the clause is frozen");
    let cfg = VoiceConfig::default();
    let model = crate::model::Model::new("http://127.0.0.1:1/v1", None, "fixture").unwrap();
    // No native assets: the full-engine decode fails, the placeholder stays empty.
    let handle = super::spawn_clause_fallback(tokio::runtime::Handle::current(), failed.pcm.clone(), &cfg, Some(&model), None);
    session.attach_fallback_with_audio(failed.index, handle, failed.pcm.clone());
    let (_, undecoded) = session.resolve_with(std::time::Duration::from_secs(1), std::time::Duration::from_secs(2)).await;
    assert_eq!(undecoded, vec![(failed.index, failed.pcm)], "the undecoded clause's audio and index are handed back for a retry");
}

/// The live preview subtitle joins the committed text and the uncommitted
/// partial like two clauses: an English partial never glues onto an English
/// committed clause (`maximum` + `value` is not `maximumvalue`), while CJK
/// still touches.
#[test]
fn live_preview_joins_committed_and_partial_without_merging_words() {
    let join = |committed: &str, partial: &str| crate::voice::join_clauses(&[committed.to_owned(), partial.to_owned()]);
    assert_eq!(join("maximum", "value is ten"), "maximum value is ten", "English clauses get one space");
    assert_eq!(join("第一句", "尾巴"), "第一句尾巴", "CJK clauses touch");
    assert_eq!(join("", "tail"), "tail", "nothing committed: no leading separator");
}

/// A capture whose every clause polishes away (filler only) leaves an empty
/// final text, so the finish falls back to the whole-buffer decode: that
/// fallback must fail instead of returning an empty transcript.
#[tokio::test]
async fn whole_buffer_fallback_of_filler_only_text_is_an_error() {
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
    let mut session = StreamSession::default();
    let pcm = [tone(30), vec![0i16; pause * frame]].concat();
    session.tick(&pcm, |_| async { Some("um um".to_owned()) }).await.expect("the clause commits");
    assert_eq!(session.committed_text(), "", "the filler-only clause polishes away");
    let cfg = VoiceConfig { polish: false, ..Default::default() };
    // The final text is empty, so the finish must go through the whole-buffer
    // decode; a sub-250 ms buffer makes that decode fail deterministically at
    // conditioning (no engine involved), and that failure is what the caller
    // must see — never an `Ok` whose text is empty.
    let res = voice_stream_finish(session, None, tone(5), cfg, None, None).await;
    let err = res.expect_err("a filler-only capture is an error, not an empty transcript");
    assert!(err.to_string().contains("录音过短"), "the whole-buffer decode ran and failed: {err}");
}

/// F1: finalization used to rebuild the transcript from the unchanged
/// committed clauses, discarding the async fallback decode and the polish
/// that had just resolved. Both settled results must survive in the final
/// text, in the place they were spoken, whether they land through the
/// first resolve or through a retry.
#[tokio::test]
async fn final_transcript_keeps_resolved_fallback_decodes_and_polish() {
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
    let cfg = VoiceConfig { polish: true, ..Default::default() };
    let mut session = StreamSession::default();
    let pcm = [tone(30), vec![0i16; pause * frame]].concat();
    session.tick(&pcm, |_| async { Some("第一句".to_owned()) }).await.expect("the first clause commits");
    session.attach_polish(Some(tokio::spawn(async { Some("第一句（润色）".to_owned()) })));
    // The second clause's warm decode never lands: after its retries it is
    // frozen as an empty placeholder reported for the full-engine fallback.
    let pcm2 = [pcm, tone(6), vec![0i16; pause * frame]].concat();
    let mut placeholder = None;
    for _ in 0..=usize::from(crate::voice::MAX_COMMIT_RETRIES) {
        let step = session.tick(&pcm2, |_| async { None }).await.expect("a commit is proposed");
        if let Some(failed) = step.fallback {
            placeholder = Some(failed);
            break;
        }
    }
    let failed = placeholder.expect("the retries are spent and the clause is frozen");
    assert_eq!(failed.index, 1, "the placeholder is the second clause");
    // The async fallback decode of that clause resolves (here: immediately).
    session.attach_fallback_with_audio(failed.index, Some(tokio::spawn(async { Some("第二句（回退）".to_owned()) })), failed.pcm.clone());
    assert_eq!(session.committed_text(), "第一句", "the placeholder is still empty before the resolve");

    let res = voice_stream_finish(session, None, vec![], cfg, None, None).await.expect("finalization succeeds");
    assert_eq!(res.text, "第一句（润色）第二句（回退）");
    assert_eq!(res.raw_text, "第一句（润色）第二句（回退）", "raw_text is the final transcript before the hallucination filter");
    assert!(res.polished, "the polish replaced a clause: {res:?}");
}

/// F1 (retry path): a fallback task that never lands within the resolve
/// budget is retried by the caller's final full-engine decode; the retry's
/// text must land in the final transcript, and a *second* resolve (a late
/// task landing after the first gave up) must not clobber it.
#[tokio::test]
async fn final_transcript_keeps_the_retry_of_an_unresolved_fallback() {
    let frame = SAMPLE_RATE as usize / 50;
    let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
    let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
    let mut session = StreamSession::default();
    let pcm = [tone(30), vec![0i16; pause * frame], tone(6), vec![0i16; pause * frame]].concat();
    let mut placeholder = None;
    for _ in 0..=usize::from(crate::voice::MAX_COMMIT_RETRIES) {
        let step = session.tick(&pcm, |_| async { None }).await.expect("a commit is proposed");
        if let Some(failed) = step.fallback {
            placeholder = Some(failed);
            break;
        }
    }
    let failed = placeholder.expect("the retries are spent and the clause is frozen");
    // The task outlives the resolve budget; its text lands only afterwards.
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let late = tokio::spawn(async move {
        let _ = rx.await;
        Some("迟到但有效".to_owned())
    });
    session.attach_fallback_with_audio(failed.index, Some(late), failed.pcm.clone());
    let (text, undecoded) = session.resolve_with(std::time::Duration::from_millis(20), std::time::Duration::from_millis(50)).await;
    assert_eq!(undecoded, vec![(failed.index, failed.pcm.clone())], "the clause is handed back for a retry");
    assert!(text.is_empty(), "nothing decoded yet");
    // The caller's final full-engine retry fills the clause; the superseded
    // task is dropped once the runtime reaps the abort, so its late result
    // can never clobber the retry.
    assert!(session.restore_clause(failed.index, "重试结果"));
    assert_eq!(session.committed_text(), "重试结果");
    tokio::task::yield_now().await;
    let (text, undecoded) = session.resolve_with(std::time::Duration::from_secs(1), std::time::Duration::from_secs(1)).await;
    assert!(undecoded.is_empty(), "nothing is pending any more");
    assert_eq!(text, "重试结果");
    assert_eq!(session.committed_text(), "重试结果");
    assert!(tx.send(()).is_err(), "the superseded task was dropped with its receiver");
}
