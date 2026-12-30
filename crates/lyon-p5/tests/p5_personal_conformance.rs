use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use lyon_contracts::desktop::{DuplexChannel, DuplexFrame, Rect};
use lyon_contracts::{validate, validate_envelope, ContractEnvelope};
use lyon_desktop_client::{
    discover_desktopd_binary, DesktopClientConfig, ManagedDesktopClient,
};
use lyon_p5::{
    decode_provider_wire, encode_provider_wire, matches_desktop_event, poll_file_watch_trigger,
    validate_duplex_frame, AdaptiveVisualStream, DuplexProvider, LocalRoutineEngine,
    LocalRoutineStore, PersonalMeetingSession, ReflexAction, RoutineSpec, RoutineTrigger,
    System1ReflexRouter,
};

fn test_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lyon_p5_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn golden_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../apex-shared/lyon-contracts/golden")
}

#[test]
fn p5_duplex_golden_conformance_three_providers_and_system1_reflex_under_15ms() {
    let root = golden_root();
    // 1. Exact desktop_DuplexFrame_* golden fixtures (2 valid + 2 invalid)
    for fname in [
        "desktop_DuplexFrame_barge_in.json",
        "desktop_DuplexFrame_visual_delta.json",
    ] {
        let raw = std::fs::read_to_string(root.join("valid").join(fname)).unwrap();
        let env: ContractEnvelope = serde_json::from_str(&raw).unwrap();
        validate_envelope(&env).unwrap_or_else(|e| panic!("{fname} must be valid: {e}"));
        let payload = env.payload.clone();
        validate("desktop", "DuplexFrame", &payload).unwrap();
        let frame: DuplexFrame = serde_json::from_value(payload).unwrap();
        validate_duplex_frame(&frame).unwrap();

        // Round-trip through ALL 3 hot-swappable providers (GPT-4o Realtime / Gemini Live / Qwen-Omni)
        for prov in [
            DuplexProvider::OpenAiRealtime,
            DuplexProvider::GeminiLive,
            DuplexProvider::QwenOmni,
        ] {
            let wire = encode_provider_wire(prov, &frame).unwrap();
            let decoded = decode_provider_wire(&wire).unwrap();
            assert_eq!(decoded.session_id, frame.session_id);
            assert_eq!(decoded.channel, frame.channel);
            assert_eq!(decoded.seq, frame.seq);
            assert_eq!(decoded.fps_budget, frame.fps_budget);
            assert_eq!(decoded.barge_in_cancel_ms, frame.barge_in_cancel_ms);
        }
    }

    for fname in [
        "desktop_DuplexFrame_barge_over.json",
        "desktop_DuplexFrame_fps_budget_over.json",
    ] {
        let raw = std::fs::read_to_string(root.join("invalid").join(fname)).unwrap();
        let env: ContractEnvelope = serde_json::from_str(&raw).unwrap();
        assert!(
            validate_envelope(&env).is_err(),
            "{fname} MUST fail closed"
        );
    }

    // 2. System-1 Reflex Router <15ms deterministic routing
    let (act1, us1) = System1ReflexRouter::route("停");
    assert!(matches!(act1, ReflexAction::BargeIn { .. }));
    assert!(us1 < 15_000, "System-1 reflex took {us1}us (>= 15ms)");

    let (act2, us2) = System1ReflexRouter::route("scroll down");
    assert_eq!(
        act2,
        ReflexAction::LocalDesktopCommand {
            command: "scroll_down".into()
        }
    );
    assert!(us2 < 15_000);

    let (act3, us3) = System1ReflexRouter::route("Summarize today's architecture roadmap");
    assert_eq!(act3, ReflexAction::ForwardToSystem2);
    assert!(us3 < 15_000);

    // 3. AdaptiveVisualStream 0..=4 FPS cap & zero-frame idle
    assert!(AdaptiveVisualStream::new(5).is_err(), "fps > 4 must fail closed");
    let mut vis = AdaptiveVisualStream::new(4).unwrap();
    // Idle screen -> 0 frames / 0 tokens!
    assert!(vis.try_emit("ses_1", 1, &[], 1000).unwrap().is_none());
    let rect = Rect {
        x: 10.0,
        y: 20.0,
        w: 200.0,
        h: 100.0,
        scale: 1.0,
        logical_x: None,
        logical_y: None,
        logical_w: None,
        logical_h: None,
    };
    let f1 = vis.try_emit("ses_1", 1, std::slice::from_ref(&rect), 1000).unwrap();
    assert!(f1.is_some());
    // Within 250ms interval at 4 FPS -> rate limited & dropped
    assert!(vis.try_emit("ses_1", 2, std::slice::from_ref(&rect), 1100).unwrap().is_none());
    assert_eq!(vis.dropped_frames(), 1);
    // After 250ms -> emitted
    assert!(vis.try_emit("ses_1", 3, &[rect], 1260).unwrap().is_some());
}

#[tokio::test]
async fn p5_personal_meeting_mode_barge_in_under_200ms_and_confined_export() {
    let base = test_dir("meeting");
    let ws = base.join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let meeting =
        PersonalMeetingSession::start("mtg_p5_1", DuplexProvider::OpenAiRealtime, 2).unwrap();
    // Hot-swap provider at runtime (zero restart, zero M1-M5 edits!)
    meeting.swap_provider(DuplexProvider::GeminiLive).unwrap();
    meeting.swap_provider(DuplexProvider::QwenOmni).unwrap();

    // Ingest normal discussion + action item
    let (a1, f1, w1) = meeting
        .ingest_utterance("Alice", "TODO: finalize P5 benchmark report by Friday")
        .unwrap();
    assert_eq!(a1, ReflexAction::ForwardToSystem2);
    assert_eq!(f1.channel, DuplexChannel::Audio);
    assert_eq!(w1["provider"], "qwen_omni");

    // Ingest voice barge-in utterance -> trips brake synchronously in <200ms!
    let t0 = Instant::now();
    let (a2, f2, _) = meeting.ingest_utterance("User", "停").unwrap();
    let barge_ms = t0.elapsed().as_millis();
    assert!(matches!(a2, ReflexAction::BargeIn { .. }));
    assert_eq!(f2.channel, DuplexChannel::BargeIn);
    assert!(meeting.brake().is_tripped());
    assert!(barge_ms < 200, "barge-in took {barge_ms}ms");

    // Also test live `lyon-desktopd` M6 UDS duplex barge-in when a portable discovery
    // (LYON_DESKTOPD_BIN, sibling, PATH, well-known install paths) finds the daemon!
    if let Some(desktopd_bin) = discover_desktopd_binary() {
        let sock_dir = base.join("sock");
        std::fs::create_dir_all(&sock_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let ipc_path = sock_dir.join("p5_m6.sock");
        let cfg = DesktopClientConfig {
            binary_path: Some(desktopd_bin),
            socket_path: ipc_path,
            simulated: true,
            ..DesktopClientConfig::default()
        };
        let client = ManagedDesktopClient::new(cfg);
        let (bframe, elapsed_us, remote) = meeting
            .trigger_barge_in("user_voice_stop", Some(&client))
            .await
            .unwrap();
        assert_eq!(bframe.channel, DuplexChannel::BargeIn);
        assert!(elapsed_us < 200_000, "live M6 UDS barge-in took {elapsed_us}us");
        let resp = remote.expect("live desktopd response");
        assert_eq!(resp["barge_in"], true);
        assert_eq!(resp["cancel_active"], true);
        let _ = client.shutdown().await;
    }

    // Export Markdown summary strictly confined inside workspace
    let written = meeting.export_markdown(&ws, "notes/meeting.md").unwrap();
    assert!(written > 40);
    let md = std::fs::read_to_string(ws.join("notes/meeting.md")).unwrap();
    assert!(md.contains("finalize P5 benchmark report"));
    assert!(md.contains("qwen_omni"));

    // Escape paths & `.git` MUST fail closed!
    assert!(meeting.export_markdown(&ws, "../escape.md").is_err());
    assert!(meeting.export_markdown(&ws, ".git/evil.md").is_err());
    assert!(meeting.export_markdown(&ws, "/tmp/abs.md").is_err());

    // Stop rejects further ingest/export mutations
    meeting.stop();
    assert!(!meeting.status().active);
    assert!(meeting.ingest_utterance("User", "after stop").is_err());

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn p5_local_routines_zero_idle_overhead_file_watch_policy_and_shutdown_barrier() {
    let base = test_dir("routines");
    let ws = base.join("ws");
    let state = base.join("state");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("watched.txt"), "v1\n").unwrap();

    // 1. Pre-create workspace boundary check rejects store inside workspace WITHOUT creating dirs!
    assert!(LocalRoutineStore::open_for_workspace(ws.join("bad_routines"), &ws).is_err());
    assert!(!ws.join("bad_routines").exists());

    // 2. Pure read-only list creates ZERO dirs on disk
    let empty_ro = LocalRoutineStore::list_read_only(&state.join("routines"), &ws).unwrap();
    assert!(empty_ro.is_empty());
    assert!(!state.join("routines").exists());

    let store = LocalRoutineStore::open_for_workspace(state.join("routines"), &ws).unwrap();
    let rt_spec = RoutineSpec {
        id: "rt_watch_doc".into(),
        name: "Watch Docs".into(),
        trigger: RoutineTrigger::FileWatch {
            rel_paths: vec!["watched.txt".into()],
        },
        prompt: "Summarize changes in watched.txt".into(),
        enabled: true,
        requires_write: true,
        timeout_ms: 500,
        created_at_ms: 1,
        last_run_ms: None,
        run_count: 0,
    };
    store.upsert(rt_spec.clone()).unwrap();
    assert_eq!(store.list().unwrap().len(), 1);

    // 3. FileWatch trigger: baseline -> no fire; file edit -> fires; traversal/symlink -> fail closed!
    let mut hashes = BTreeMap::new();
    assert!(poll_file_watch_trigger(&ws, &["watched.txt".into()], &mut hashes).unwrap().is_empty());
    std::fs::write(ws.join("watched.txt"), "v2\n").unwrap();
    let changed = poll_file_watch_trigger(&ws, &["watched.txt".into()], &mut hashes).unwrap();
    assert_eq!(changed, vec!["watched.txt"]);
    assert!(poll_file_watch_trigger(&ws, &["../secret.txt".into()], &mut hashes).is_err());

    // 4. DesktopEvent trigger matching
    let de_trig = RoutineTrigger::DesktopEvent {
        surface: "WeCom".into(),
        contains_text: "URGENT".into(),
    };
    assert!(matches_desktop_event(&de_trig, "wecom", "URGENT: build failed"));
    assert!(!matches_desktop_event(&de_trig, "Terminal", "URGENT: build failed"));

    // 5. Engine starts with ZERO background tasks (0 idle CPU/RAM)
    let engine = Arc::new(LocalRoutineEngine::new(ws.clone(), 2, true));
    assert_eq!(engine.active_task_count().await, 0);

    // Read-only call MUST refuse write-requiring routine fail-closed!
    assert!(engine
        .run_once(&rt_spec, &ws, false, |_| async { Ok("nope".into()) })
        .await
        .is_err());

    // Writable run succeeds and respects timeout!
    let ok_r = engine
        .run_once(&rt_spec, &ws, true, |s| async move { Ok(format!("ran:{}", s.name)) })
        .await
        .unwrap();
    assert!(ok_r.ok);
    assert_eq!(ok_r.output, "ran:Watch Docs");

    let mut short_spec = rt_spec.clone();
    short_spec.timeout_ms = 20;
    let to_r = engine
        .run_once(&short_spec, &ws, true, |_| async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok("late".into())
        })
        .await
        .unwrap();
    assert!(!to_r.ok);
    assert!(to_r.error.unwrap().contains("timed out"));

    // 6. Concurrent shutdown barrier waits for live background routine task to fully drop!
    let exited = Arc::new(AtomicBool::new(false));
    let exited_c = Arc::clone(&exited);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    // #12: Read-only engine MUST refuse write-requiring background routine!
    let ro_engine = Arc::new(LocalRoutineEngine::new(ws.clone(), 2, false));
    assert!(
        ro_engine
            .spawn_background(rt_spec.clone(), |_| async { Ok("no".into()) })
            .await
            .is_err(),
        "read-only engine must refuse write-requiring spawn_background"
    );

    // #11: DesktopEvent live trigger fires via guarded run_once and cancels cleanly back to 0!
    let fired = Arc::new(AtomicBool::new(false));
    let fired_c = Arc::clone(&fired);
    let de_spec = RoutineSpec {
        id: "rt_desktop_ev".into(),
        name: "Desktop Alert".into(),
        trigger: RoutineTrigger::DesktopEvent {
            surface: "WeCom".into(),
            contains_text: "BUILD_OK".into(),
        },
        prompt: "notify".into(),
        enabled: true,
        requires_write: false,
        timeout_ms: 500,
        created_at_ms: 2,
        last_run_ms: None,
        run_count: 0,
    };
    engine
        .schedule_routine(
            de_spec,
            Arc::new(move |_| {
                let fc = Arc::clone(&fired_c);
                Box::pin(async move {
                    fc.store(true, Ordering::SeqCst);
                    Ok("fired".into())
                })
            }),
        )
        .await
        .unwrap();
    assert_eq!(engine.active_task_count().await, 1);
    let _ = engine.dispatch_desktop_event("WeCom", "CI BUILD_OK");
    for _ in 0..40 {
        if fired.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(fired.load(Ordering::SeqCst), "DesktopEvent routine trigger must fire");
    assert!(engine.cancel_routine("rt_desktop_ev").await);
    assert_eq!(engine.active_task_count().await, 0);

    let mut long_spec = rt_spec.clone();
    long_spec.timeout_ms = 30_000;
    engine
        .spawn_background(long_spec, move |_s| async move {
            let _flag = DropFlag(exited_c);
            let _ = started_tx.send(());
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok("done".into())
        })
        .await
        .unwrap();
    started_rx.await.unwrap();
    assert_eq!(engine.active_task_count().await, 1);

    let e1 = Arc::clone(&engine);
    let e2 = Arc::clone(&engine);
    let ex2 = Arc::clone(&exited);
    let ((), ()) = tokio::join!(
        async move { e1.shutdown().await; },
        async move {
            e2.shutdown().await;
            assert!(
                ex2.load(Ordering::SeqCst),
                "concurrent routine shutdown must wait until live routine fully exits"
            );
        }
    );
    assert_eq!(engine.active_task_count().await, 0);

    let _ = std::fs::remove_dir_all(&base);
}


#[tokio::test]
async fn p5_r2_cancellation_safe_routine_shutdown_never_wedges_waiters() {
    let base = test_dir("r2_cancel_shut");
    let ws = base.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let engine = Arc::new(LocalRoutineEngine::new(ws, 2, true));

    let spec = RoutineSpec {
        id: "rt_cancel_safe".into(),
        name: "cancel_safe".into(),
        trigger: RoutineTrigger::Interval { interval_secs: 60 },
        prompt: "noop".into(),
        enabled: true,
        requires_write: false,
        timeout_ms: 5000,
        created_at_ms: 1,
        last_run_ms: None,
        run_count: 0,
    };
    engine
        .spawn_background(spec, |_| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok("done".into())
        })
        .await
        .unwrap();

    // Even if first shutdown call is immediately timed out / cancelled, a follow-up shutdown()
    // MUST complete cleanly without ever hanging!
    let _ = tokio::time::timeout(Duration::from_nanos(1), engine.shutdown()).await;
    tokio::time::timeout(Duration::from_secs(2), engine.shutdown())
        .await
        .expect("follow-up shutdown() after cancelled first shutdown must never wedge");
    assert_eq!(engine.active_task_count().await, 0);

    let _ = std::fs::remove_dir_all(&base);
}
