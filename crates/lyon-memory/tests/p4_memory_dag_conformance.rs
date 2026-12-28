use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use lyon_ai::KvCachePrefixGuard;
use lyon_contracts::memory_dag::{
    BranchSpec, CasFile, CasSnapshot, DagNode, MemoryEntry, MemoryTier, MergeBranchRequest,
    RewindReceipt, RewindRequest,
};
use lyon_contracts::msghub_reme::InterruptRequest;
use lyon_contracts::steering::SteeringPriority;
use lyon_contracts::validate::memory_dag_rules as validate_md;
use lyon_memory::{
    inject_memory_tail_preserving_prefix, CasStore, DagSessionStore, LocalActorPool,
    LocalMemoryStore,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("apex-shared/lyon-contracts/golden")
}

fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "/home/linyang/lyon-local/run/.test_xdg_apex_rs/p4_mem_{}_{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn validate_memory_dag_payload(ty: &str, payload: Value) -> Result<(), String> {
    match ty {
        "DagNode" => {
            let v: DagNode = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_md::dag_node(&v).map_err(|e| e.code.to_string())
        }
        "BranchSpec" => {
            let v: BranchSpec = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_md::branch(&v).map_err(|e| e.code.to_string())
        }
        "MergeBranchRequest" => {
            let v: MergeBranchRequest =
                serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_md::merge(&v).map_err(|e| e.code.to_string())
        }
        "CasSnapshot" => {
            let v: CasSnapshot = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_md::cas(&v).map_err(|e| e.code.to_string())
        }
        "CasFile" => {
            let v: CasFile = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_md::cas_file(&v).map_err(|e| e.code.to_string())
        }
        "RewindRequest" => {
            let v: RewindRequest = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_md::rewind_request(&v).map_err(|e| e.code.to_string())
        }
        "RewindReceipt" => {
            let v: RewindReceipt = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_md::rewind_receipt(&v).map_err(|e| e.code.to_string())
        }
        "MemoryEntry" => {
            let v: MemoryEntry = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_md::memory_entry(&v).map_err(|e| e.code.to_string())
        }
        other => Err(format!("unexpected memory_dag type: {other}")),
    }
}

#[test]
fn p4_memory_dag_exact_18_fixture_golden_manifest() {
    let gdir = golden_dir();
    let expected_valid: BTreeSet<&str> = [
        "memory_dag_BranchSpec_what_if.json",
        "memory_dag_CasSnapshot_one_file.json",
        "memory_dag_DagNode_root.json",
        "memory_dag_DagNode_tool_call.json",
        "memory_dag_MemoryEntry_project_tier.json",
        "memory_dag_MergeBranchRequest_union.json",
        "memory_dag_RewindReceipt_atomic_ok.json",
        "memory_dag_RewindRequest_atomic.json",
    ]
    .into_iter()
    .collect();

    let expected_invalid: BTreeSet<&str> = [
        "memory_dag_BranchSpec_bad_branch_id.json",
        "memory_dag_CasSnapshot_bad_sha.json",
        "memory_dag_CasSnapshot_relative_root_uri.json",
        "memory_dag_DagNode_bad_node_id.json",
        "memory_dag_DagNode_depth_zero_child.json",
        "memory_dag_DagNode_root_with_parent.json",
        "memory_dag_MergeBranchRequest_same_head.json",
        "memory_dag_RewindReceipt_failed_with_counts.json",
        "memory_dag_RewindReceipt_failed_without_error.json",
        "memory_dag_RewindReceipt_not_atomic.json",
    ]
    .into_iter()
    .collect();

    let mut actual_valid = BTreeSet::new();
    for entry in std::fs::read_dir(gdir.join("valid")).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("memory_dag_") {
            continue;
        }
        actual_valid.insert(name.clone());
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let res = validate_memory_dag_payload(doc["type"].as_str().unwrap(), doc["payload"].clone());
        assert!(res.is_ok(), "valid fixture {name} failed: {res:?}");
    }
    assert_eq!(
        actual_valid.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        expected_valid
    );

    let mut actual_invalid = BTreeSet::new();
    for entry in std::fs::read_dir(gdir.join("invalid")).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("memory_dag_") {
            continue;
        }
        actual_invalid.insert(name.clone());
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let exp = doc["expected_error"].as_str().unwrap();
        let err = validate_memory_dag_payload(doc["type"].as_str().unwrap(), doc["payload"].clone())
            .expect_err(&format!("invalid fixture {name} unexpectedly passed"));
        assert_eq!(err, exp, "invalid fixture {name} wrong error code");
    }
    assert_eq!(
        actual_invalid.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        expected_invalid
    );
}

#[test]
fn p4_lossless_legacy_sqlite_migration_branch_merge_and_atomic_zero_tear_rewind() {
    let base = test_dir("dag_rewind");
    let ws = base.join("ws");
    let state = base.join("state");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/app.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    std::fs::write(ws.join("README.md"), "v1\n").unwrap();

    // 1. Create a legacy v1 SQLite database matching src/store.rs schema (`sessions` + `messages`)
    let db_path = state.join("sessions.db");
    std::fs::create_dir_all(&state).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, title TEXT NOT NULL, updated INTEGER NOT NULL);
             CREATE TABLE messages (session_id TEXT NOT NULL REFERENCES sessions(id), seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(session_id, seq));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES ('s_legacy', ?1, 'legacy chat', 1000)",
            [ws.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages VALUES ('s_legacy', 0, ?1)",
            [json!({"role": "user", "content": "init project"}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages VALUES ('s_legacy', 1, ?1)",
            [json!({"role": "assistant", "content": "initialized v1"}).to_string()],
        )
        .unwrap();
    }

    // 2. Hidden CAS store lives OUTSIDE workspace -> zero git status pollution!
    let cas = CasStore::open(state.join("cas")).unwrap();
    let snap_v1 = cas.capture_snapshot(&ws, None).unwrap();
    assert!(!ws.join(".lyon-cas").exists(), "CAS must never pollute workspace");

    let dag = DagSessionStore::open(&db_path).unwrap();
    let migrated = dag
        .migrate_legacy_linear_session("s_legacy", &snap_v1.snapshot_ref)
        .unwrap();
    assert_eq!(migrated, 2);
    // Idempotent second call
    assert_eq!(
        dag.migrate_legacy_linear_session("s_legacy", &snap_v1.snapshot_ref)
            .unwrap(),
        2
    );
    let lineage = dag.active_lineage("s_legacy").unwrap();
    assert_eq!(lineage.len(), 3); // root + 2 legacy messages
    assert_eq!(lineage[0].role, "root");
    assert_eq!(lineage[1].content, "init project");
    assert_eq!(lineage[2].content, "initialized v1");
    let checkpoint_v1 = lineage[2].node_id.clone();

    // 3. Edit files + advance DAG on main, then create `/branch` what-if and `/merge-branch`
    std::fs::write(ws.join("src/app.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    std::fs::write(ws.join("src/extra.rs"), "pub fn extra() {}\n").unwrap();
    let snap_v2 = cas.capture_snapshot(&ws, None).unwrap();
    let n_v2 = dag
        .append_node(
            "s_legacy",
            None,
            "assistant",
            "upgraded to v2 with extra.rs",
            &snap_v2.snapshot_ref,
            None,
            Some(r#"["task_v2"]"#),
        )
        .unwrap();

    let br = dag
        .create_branch("s_legacy", Some(&checkpoint_v1), "what-if")
        .unwrap();
    assert_eq!(br.branch_id, "b_whatif");
    let n_branch = dag
        .append_node(
            "s_legacy",
            None,
            "assistant",
            "alternative branch exploration",
            &snap_v1.snapshot_ref,
            None,
            Some(r#"[]"#),
        )
        .unwrap();

    let _ = dag.switch_branch("s_legacy", "b_main").unwrap();
    let merged = dag
        .merge_branch_with_cas(
            "s_legacy",
            &MergeBranchRequest {
                source_branch_id: br.branch_id.clone(),
                source_head: n_branch.node_id.clone(),
                target_node: n_v2.node_id.clone(),
                strategy: "union".into(),
                expected_snapshot_ref: Some(snap_v2.snapshot_ref.clone()),
            },
            &cas,
            &ws,
        )
        .unwrap();
    let (nodes, branches, current_id, rendered) = dag.tree("s_legacy").unwrap();
    assert_eq!(current_id, merged.node_id);
    assert!(branches.len() == 2);
    assert!(nodes.len() >= 5);
    assert!(rendered.contains(&merged.node_id));

    // 4. Rewind CAS stale guard rejects mismatched `expected_current_node` with zero counts!
    let stale_receipt = dag
        .atomic_rewind(
            &RewindRequest {
                session_id: "s_legacy".into(),
                target_node: checkpoint_v1.clone(),
                restore_files: true,
                restore_messages: Some(true),
                restore_tasks: Some(true),
                expected_current_node: Some(n_v2.node_id.clone()),
            },
            &cas,
            &ws,
        )
        .unwrap();
    assert!(!stale_receipt.ok);
    assert_eq!(stale_receipt.files_restored, 0);
    assert_eq!(stale_receipt.messages_rewound, 0);
    assert_eq!(stale_receipt.tasks_rewound, 0);

    // 5. Fault injection mid-rewind: MUST auto-rollback workspace & leave ZERO torn state!
    let fault_receipt = dag
        .atomic_rewind_with_fault(
            &RewindRequest {
                session_id: "s_legacy".into(),
                target_node: checkpoint_v1.clone(),
                restore_files: true,
                restore_messages: Some(true),
                restore_tasks: Some(true),
                expected_current_node: Some(merged.node_id.clone()),
            },
            &cas,
            &ws,
            Some(1),
        )
        .unwrap();
    assert!(!fault_receipt.ok);
    assert_eq!(fault_receipt.files_restored, 0);
    assert_eq!(fault_receipt.messages_rewound, 0);
    assert_eq!(
        std::fs::read_to_string(ws.join("src/app.rs")).unwrap(),
        "pub fn v() -> i32 { 2 }\n",
        "failed rewind must roll back files cleanly (0 torn state)"
    );
    assert!(ws.join("src/extra.rs").exists());

    // 6. Real atomic `/rewind` to `checkpoint_v1`: restores v1 files, removes extra.rs, rewinds DB head!
    let ok_receipt = dag
        .atomic_rewind(
            &RewindRequest {
                session_id: "s_legacy".into(),
                target_node: checkpoint_v1.clone(),
                restore_files: true,
                restore_messages: Some(true),
                restore_tasks: Some(true),
                expected_current_node: Some(merged.node_id.clone()),
            },
            &cas,
            &ws,
        )
        .unwrap();
    assert!(ok_receipt.ok);
    assert_eq!(ok_receipt.atomic, Some(true));
    assert!(ok_receipt.files_restored >= 2);
    assert_eq!(
        std::fs::read_to_string(ws.join("src/app.rs")).unwrap(),
        "pub fn v() -> i32 { 1 }\n"
    );
    assert!(!ws.join("src/extra.rs").exists(), "post-checkpoint file must be removed on rewind");
    assert_eq!(dag.active_lineage("s_legacy").unwrap().last().unwrap().node_id, checkpoint_v1);

    // Verify legacy `messages` rows are 100% preserved untouched!
    let conn = Connection::open(&db_path).unwrap();
    let legacy_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages WHERE session_id='s_legacy'", params![], |r| r.get(0))
        .unwrap();
    assert_eq!(legacy_count, 2);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn p4_local_l0_l3_memory_staleness_invalidation_and_kv_cache_prefix_invariance() {
    let base = test_dir("l0_l3_mem");
    let ws = base.join("proj");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

    let mem = LocalMemoryStore::open(&base.join("mem.db")).unwrap();
    let e_l2 = MemoryEntry {
        entry_id: "mem_proj_1".into(),
        tier: MemoryTier::L2Project,
        key: "build_cmd".into(),
        content: "Use cargo test --offline for demo crate".into(),
        node_id: None,
        project_id: Some("demo".into()),
        updated_at_ms: None,
        embedding: None,
    };
    let e_l3 = MemoryEntry {
        entry_id: "mem_user_1".into(),
        tier: MemoryTier::L3User,
        key: "style".into(),
        content: "Prefer concise Chinese explanations".into(),
        node_id: None,
        project_id: None,
        updated_at_ms: None,
        embedding: None,
    };
    mem.put(&e_l2, Some(&ws), &["Cargo.toml".into()]).unwrap();
    mem.put(&e_l3, None, &[]).unwrap();

    // Recall active entries & verify personal RemeRecord export
    let ws_id_mem = lyon_memory::workspace_id_for_root(&ws).unwrap();
    let mem_scope = lyon_memory::MemoryScope { session_id: None, workspace_id: Some(ws_id_mem), project_id: Some("demo".into()) };
    let recalled = mem.recall_scoped(None, &mem_scope, None, false, 10).unwrap();
    assert_eq!(recalled.len(), 2);
    let reme = mem.to_personal_reme_record("mem_proj_1").unwrap().unwrap();
    assert!(!reme.dirty);

    // KV-Cache prefix invariance across 10 turns with tail-injected memory!
    let mut guard = KvCachePrefixGuard::freeze(
        "You are Lyon Personal.",
        vec![("read_file".into(), json!({"type": "function"}))],
        "glm-5.4",
    );
    let initial_hash = guard.prefix_hash().to_owned();
    let entries: Vec<MemoryEntry> = recalled.into_iter().map(|(e, _)| e).collect();
    for turn in 0..10 {
        let (_, hash_after) = inject_memory_tail_preserving_prefix(
            &mut guard,
            json!({"role": "user", "content": format!("turn {turn}")}),
            &entries,
        )
        .unwrap();
        assert_eq!(hash_after, initial_hash);
    }
    assert!(guard.reuse_rate() >= 0.85);

    // Mutate Cargo.toml -> L2 entry MUST auto-invalidate (`dirty = true`) while L3 stays valid!
    std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo-v2\"\n").unwrap();
    let stale_ids = mem.invalidate_stale_for_workspace(&ws).unwrap();
    assert_eq!(stale_ids, vec!["mem_proj_1".to_owned()]);
    let clean = mem.recall_scoped(None, &mem_scope, None, false, 10).unwrap();
    assert_eq!(clean.len(), 1);
    assert_eq!(clean[0].0.entry_id, "mem_user_1");
    let dirty_reme = mem.to_personal_reme_record("mem_proj_1").unwrap().unwrap();
    assert!(dirty_reme.dirty);

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn p4_local_actor_swarm_live_steering_and_wal_crash_resume() {
    let base = test_dir("actor_wal");
    let pool = LocalActorPool::open(&base.join("actor_wal.db"), 2).unwrap();

    // 1. Spawn local actor and deliver live SteeringChannel directive (`steer_agent`)
    pool.spawn_actor("worker_a", base.clone(), |ctx| async move {
        for _ in 0..40 {
            let drained = ctx.steering.drain_all();
            if let Some(first) = drained.first() {
                return Ok(format!("steered:{}", first.text));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok("no-steer".into())
    })
    .await
    .unwrap();

    pool.steer_actor(
        "worker_a",
        lyon_contracts::steering::SteeringItem {
            id: 1,
            text: "switch to fast path".into(),
            priority: SteeringPriority::UserSteer,
            source: lyon_contracts::steering::SteeringSource::Subagent,
            created_at_ms: Some(1),
            seq: Some(0),
            checkpoint: None,
        },
    )
    .await
    .unwrap();
    let out = pool.join_actor("worker_a").await.unwrap();
    assert_eq!(out, "steered:switch to fast path");

    // 2. Durable WAL suspend & crash resume (`InterruptRequest` -> `InterruptResume`)
    let snap_hex = "a".repeat(64);
    let ireq = InterruptRequest {
        interrupt_id: "int_001".into(),
        session_id: "sess_1".into(),
        turn_id: "turn_3".into(),
        checkpoint: "cp2_tool_wave_skip".into(),
        reason: "user pause for review".into(),
        requested_by: "local_user".into(),
        durable: true,
        deadline_ms: Some(60_000),
        snapshot_ref: Some(snap_hex.clone()),
    };
    let ckpt = pool
        .suspend_to_wal("worker_b", &base, r#"{"step":3,"done":["a","b"]}"#, &ireq)
        .unwrap();
    assert_eq!(ckpt.status, "suspended");

    // Simulate process restart by reopening a brand new `LocalActorPool` on the same WAL DB!
    pool.shutdown().await;
    let pool_restarted = LocalActorPool::open(&base.join("actor_wal.db"), 2).unwrap();
    let (resumed_ckpt, resume_ev) = pool_restarted
        .resume_from_wal(
            "worker_b",
            "int_001",
            "local_user",
            Some("proceed with step 4".into()),
        )
        .unwrap();
    assert_eq!(resumed_ckpt.status, "resumed");
    assert_eq!(resumed_ckpt.state_json, r#"{"step":3,"done":["a","b"]}"#);
    assert!(resume_ev.state_persisted);
    assert_eq!(resume_ev.snapshot_ref.as_deref(), Some(snap_hex.as_str()));

    pool_restarted.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}


#[test]
fn p4_cas_rejects_traversal_symlink_and_recovers_interrupted_journal() {
    let base = test_dir("cas_sec_journal");
    let ws = base.join("ws");
    let state = base.join("state");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.rs"), "v1\n").unwrap();
    let cas = CasStore::open(state.join("cas")).unwrap();

    // 1. Reject traversal & `.git` paths in CAS capture
    assert!(cas.capture_snapshot(&ws, Some(&["../escape.rs".into()])).is_err());
    assert!(cas.capture_snapshot(&ws, Some(&[".git/HEAD".into()])).is_err());
    assert!(cas.capture_snapshot(&ws, Some(&["/etc/passwd".into()])).is_err());

    // 2. Reject escaping symlink inside workspace on explicit capture
    #[cfg(unix)]
    {
        let secret = base.join("outside_secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        std::os::unix::fs::symlink(&secret, ws.join("leak.rs")).unwrap();
        assert!(
            cas.capture_snapshot(&ws, Some(&["leak.rs".into()])).is_err(),
            "CAS capture must refuse symlink files"
        );
        let _ = std::fs::remove_file(ws.join("leak.rs"));
    }

    // 3. Simulate a hard crash mid-rewind leaving `rewind_journal.json` + torn workspace file
    let snap_rb = cas.capture_snapshot(&ws, None).unwrap();
    std::fs::write(ws.join("a.rs"), "TORN_HALF_WRITTEN_STATE\n").unwrap();
    let jpath = cas.journal_path_for_workspace(&ws).unwrap();
    let ws_id = lyon_memory::workspace_id_for_root(&ws).unwrap();
    std::fs::write(
        &jpath,
        serde_json::to_vec(&json!({
            "tx_id": "rw_crash_test_1",
            "workspace_id": ws_id,
            "workspace_root": std::fs::canonicalize(&ws).unwrap().to_string_lossy(),
            "target_snapshot_ref": snap_rb.snapshot_ref,
            "rollback_snapshot_ref": snap_rb.snapshot_ref,
            "phase": "files_applied",
            "created_at_ms": 1
        }))
        .unwrap(),
    )
    .unwrap();

    let recovered = cas.recover_interrupted_rewind(&ws, |_| Ok(false)).unwrap();
    assert!(recovered);
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap(), "v1\n");
    assert!(!jpath.exists());

    let _ = std::fs::remove_dir_all(&base);
}


#[test]
fn p4_r2_cas_cross_workspace_tamper_inside_ws_and_mode_preservation() {
    let base = test_dir("r2_cas_sec");
    let ws_a = base.join("ws_a");
    let ws_b = base.join("ws_b");
    let state = base.join("state");
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();
    std::fs::write(ws_a.join("run.sh"), "#!/bin/sh\necho v1\n").unwrap();
    std::fs::write(ws_b.join("other.txt"), "keep_b\n").unwrap();

    // P1 #8: Set executable 0o755 on Unix and verify preservation across rewind & rollback
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(ws_a.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }

    // P1 #6: Refuse CAS store located inside workspace
    let bad_cas = CasStore::open(ws_a.join(".lyon-state/cas")).unwrap();
    assert!(
        bad_cas.capture_snapshot(&ws_a, None).is_err(),
        "CAS inside workspace must fail closed"
    );

    let cas = CasStore::open(state.join("cas")).unwrap();
    let snap_a1 = cas.capture_snapshot(&ws_a, None).unwrap();

    // Mutate file & mode to 0o600
    std::fs::write(ws_a.join("run.sh"), "#!/bin/sh\necho v2\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(ws_a.join("run.sh"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    let _ = cas.restore_snapshot_atomic(&ws_a, &snap_a1.snapshot_ref, None).unwrap();
    assert_eq!(std::fs::read_to_string(ws_a.join("run.sh")).unwrap(), "#!/bin/sh\necho v1\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(ws_a.join("run.sh")).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o755, "original 0o755 mode must be preserved on rewind");
    }

    // P0 #1: Cross-workspace snapshot replay into ws_b MUST fail closed without touching ws_b
    let err = cas.restore_snapshot_atomic(&ws_b, &snap_a1.snapshot_ref, None).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read_to_string(ws_b.join("other.txt")).unwrap(), "keep_b\n");
    assert!(!ws_b.join("run.sh").exists());

    // P0 #1: Cross-workspace journal mismatch MUST fail closed
    let jpath_b = cas.journal_path_for_workspace(&ws_b).unwrap();
    std::fs::write(
        &jpath_b,
        serde_json::to_vec(&json!({
            "tx_id": "rw_wrong_ws",
            "workspace_id": lyon_memory::workspace_id_for_root(&ws_a).unwrap(),
            "workspace_root": std::fs::canonicalize(&ws_a).unwrap().to_string_lossy(),
            "target_snapshot_ref": snap_a1.snapshot_ref,
            "rollback_snapshot_ref": snap_a1.snapshot_ref,
            "phase": "files_applied",
            "created_at_ms": 1
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(cas.recover_interrupted_rewind(&ws_b, |_| Ok(false)).is_err());
    let _ = std::fs::remove_file(&jpath_b);

    // P0 #5: Tampering with manifest JSON MUST fail canonical digest check on load!
    let mpath = state
        .join("cas/manifests")
        .join(format!("{}.json", snap_a1.snapshot_ref));
    let mut mjson: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&mpath).unwrap()).unwrap();
    mjson["file_modes"]["run.sh"] = json!(0o600);
    std::fs::write(&mpath, serde_json::to_vec_pretty(&mjson).unwrap()).unwrap();
    let tamper_err = cas
        .load_verified_manifest(&snap_a1.snapshot_ref, &ws_a)
        .unwrap_err();
    assert_eq!(tamper_err.kind(), std::io::ErrorKind::InvalidData);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn p4_r2_unified_two_phase_db_fault_rollback_crash_recovery_and_3way_merge() {
    let base = test_dir("r2_dag_2pc_3way");
    let ws = base.join("ws");
    let state = base.join("state");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.txt"), "base_a\n").unwrap();
    std::fs::write(ws.join("b.txt"), "base_b\n").unwrap();

    let cas = CasStore::open(state.join("cas")).unwrap();
    let ws_id = lyon_memory::workspace_id_for_root(&ws).unwrap();
    let db_path = state.join("dag.db");

    // Seed co-located legacy `messages` with rich tool_calls JSON (P1 #9)
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, title TEXT NOT NULL, updated INTEGER NOT NULL);
             CREATE TABLE messages (session_id TEXT NOT NULL, seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(session_id, seq));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES ('s_r2', ?1, 'r2', 1)",
            [ws.to_string_lossy().as_ref()],
        )
        .unwrap();
        let rich_msg = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "update_tasks", "arguments": "{\"tasks\":[{\"id\":\"t1\",\"status\":\"in_progress\"}]}"}
            }]
        });
        conn.execute(
            "INSERT INTO messages VALUES ('s_r2', 0, ?1)",
            [rich_msg.to_string()],
        )
        .unwrap();
    }

    let snap_base = cas.capture_snapshot(&ws, None).unwrap();
    let dag = DagSessionStore::open(&db_path).unwrap();
    assert_eq!(dag.migrate_legacy_linear_session("s_r2", &snap_base.snapshot_ref).unwrap(), 1);
    let _ = dag.ensure_session_for_workspace("s_r2", &ws_id, &snap_base.snapshot_ref).unwrap();

    // Verify lossless raw JSON preservation (tool_calls intact!)
    let raw_msgs = dag.active_lineage_raw_messages("s_r2").unwrap();
    assert_eq!(raw_msgs.len(), 1);
    assert_eq!(raw_msgs[0]["tool_calls"][0]["id"], "call_1");
    let base_node = dag.branch_head("s_r2", "b_main").unwrap();

    // Branch main modifies a.txt; branch feature modifies b.txt (clean 3-way merge!)
    std::fs::write(ws.join("a.txt"), "main_a\n").unwrap();
    let snap_main = cas.capture_snapshot(&ws, None).unwrap();
    let n_main = dag
        .append_node("s_r2", None, "assistant", "edit a", &snap_main.snapshot_ref, None, Some(r#"["t_main"]"#))
        .unwrap();

    let br_clean = dag.create_branch("s_r2", Some(&base_node), "clean").unwrap();
    std::fs::write(ws.join("a.txt"), "base_a\n").unwrap();
    std::fs::write(ws.join("b.txt"), "feat_b\n").unwrap();
    let snap_feat = cas.capture_snapshot(&ws, None).unwrap();
    let n_feat = dag
        .append_node("s_r2", None, "assistant", "edit b", &snap_feat.snapshot_ref, None, Some(r#"["t_feat"]"#))
        .unwrap();

    // Switch to target branch `b_main` before merging `br_clean` into `b_main` (#10)
    let _ = dag.switch_branch("s_r2", "b_main").unwrap();
    // P1 #10: Stale source_head MUST fail closed
    assert!(dag
        .merge_branch_with_cas(
            "s_r2",
            &MergeBranchRequest {
                source_branch_id: br_clean.branch_id.clone(),
                source_head: base_node.clone(), // stale!
                target_node: n_main.node_id.clone(),
                strategy: "union".into(),
                expected_snapshot_ref: Some(snap_main.snapshot_ref.clone()),
            },
            &cas,
            &ws,
        )
        .is_err());

    // P1 #10: Real 3-way clean merge produces snapshot containing BOTH main_a AND feat_b!
    let merged = dag
        .merge_branch_with_cas(
            "s_r2",
            &MergeBranchRequest {
                source_branch_id: br_clean.branch_id.clone(),
                source_head: n_feat.node_id.clone(),
                target_node: n_main.node_id.clone(),
                strategy: "union".into(),
                expected_snapshot_ref: Some(snap_main.snapshot_ref.clone()),
            },
            &cas,
            &ws,
        )
        .unwrap();
    let _ = cas.restore_snapshot_atomic(&ws, &merged.snapshot_ref, None).unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "main_a\n");
    assert_eq!(std::fs::read_to_string(ws.join("b.txt")).unwrap(), "feat_b\n");

    // P1 #10: True 3-way conflict (both branches modify a.txt differently) MUST fail closed!
    let br_conflict = dag.create_branch("s_r2", Some(&base_node), "conflict").unwrap();
    std::fs::write(ws.join("a.txt"), "conflict_a\n").unwrap();
    let snap_conflict = cas.capture_snapshot(&ws, None).unwrap();
    let n_conflict = dag
        .append_node("s_r2", None, "assistant", "conflict a", &snap_conflict.snapshot_ref, None, None)
        .unwrap();
    let _ = dag.switch_branch("s_r2", "b_main").unwrap();
    let conflict_err = dag
        .merge_branch_with_cas(
            "s_r2",
            &MergeBranchRequest {
                source_branch_id: br_conflict.branch_id.clone(),
                source_head: n_conflict.node_id.clone(),
                target_node: merged.node_id.clone(),
                strategy: "union".into(),
                expected_snapshot_ref: Some(merged.snapshot_ref.clone()),
            },
            &cas,
            &ws,
        )
        .unwrap_err();
    assert_eq!(conflict_err.kind(), std::io::ErrorKind::AlreadyExists);

    // Switch back to merged node and restore merged files
    let _ = dag.switch_branch("s_r2", "b_main").unwrap();
    let _ = cas.restore_snapshot_atomic(&ws, &merged.snapshot_ref, None).unwrap();

    // P0 #2: Inject SQLite commit failure -> workspace files MUST roll back cleanly to merged state!
    let lock_fault = cas.lock_workspace(&ws).unwrap();
    let fault_receipt = dag
        .atomic_rewind_with_lock(
            lock_fault,
            &RewindRequest {
                session_id: "s_r2".into(),
                target_node: base_node.clone(),
                restore_files: true,
                restore_messages: Some(true),
                restore_tasks: Some(true),
                expected_current_node: Some(merged.node_id.clone()),
            },
            &cas,
            &ws,
            None,
            true, // inject DB failure!
        )
        .unwrap();
    assert!(!fault_receipt.ok);
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "main_a\n");
    assert_eq!(std::fs::read_to_string(ws.join("b.txt")).unwrap(), "feat_b\n");
    assert!(!cas.journal_path_for_workspace(&ws).unwrap().exists());

    // Now real rewind succeeds AND restores legacy `messages` + `active_tasks_json` (P1 #9)!
    let ok_receipt = dag
        .atomic_rewind(
            &RewindRequest {
                session_id: "s_r2".into(),
                target_node: base_node.clone(),
                restore_files: true,
                restore_messages: Some(true),
                restore_tasks: Some(true),
                expected_current_node: Some(merged.node_id.clone()),
            },
            &cas,
            &ws,
        )
        .unwrap();
    assert!(ok_receipt.ok);
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "base_a\n");
    assert_eq!(std::fs::read_to_string(ws.join("b.txt")).unwrap(), "base_b\n");
    assert!(dag.active_tasks_json("s_r2").unwrap().contains("in_progress"));

    // Verify co-located legacy `messages` table was atomically rewound to 1 row with tool_calls intact
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages WHERE session_id='s_r2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1);
    }

    // P0 #2: Simulate crash AFTER SQLite committed `tx_id` (journal still present) -> recovery rolls FORWARD!
    let jpath = cas.journal_path_for_workspace(&ws).unwrap();
    // Simulate a committed tx_id in dag_rewind_commits
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO dag_rewind_commits VALUES ('rw_committed_crash', 's_r2', ?1, 1)",
            [&merged.node_id],
        )
        .unwrap();
    }
    std::fs::write(
        &jpath,
        serde_json::to_vec(&json!({
            "tx_id": "rw_committed_crash",
            "workspace_id": ws_id,
            "workspace_root": std::fs::canonicalize(&ws).unwrap().to_string_lossy(),
            "target_snapshot_ref": merged.snapshot_ref,
            "rollback_snapshot_ref": snap_base.snapshot_ref,
            "phase": "files_applied",
            "created_at_ms": 1
        }))
        .unwrap(),
    )
    .unwrap();
    let recovered_fwd = cas
        .recover_interrupted_rewind(&ws, |tx| dag.is_rewind_tx_committed(tx))
        .unwrap();
    assert!(recovered_fwd);
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "main_a\n");
    assert_eq!(std::fs::read_to_string(ws.join("b.txt")).unwrap(), "feat_b\n");

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn p4_r2_actor_wal_replay_and_shutdown_lifecycle_plus_memory_scoping() {
    let base = test_dir("r2_actor_mem");
    let ws1 = base.join("ws1");
    let ws2 = base.join("ws2");
    std::fs::create_dir_all(&ws1).unwrap();
    std::fs::create_dir_all(&ws2).unwrap();
    std::fs::write(ws1.join("dep.rs"), "pub const X: i32 = 1;").unwrap();

    // P1 #11: WAL interrupt_id binding + double-resume replay prevention
    let pool = LocalActorPool::open(&base.join("wal.db"), 2).unwrap();
    let snap_hex = "b".repeat(64);
    let ireq = InterruptRequest {
        interrupt_id: "int_exact_1".into(),
        session_id: "s1".into(),
        turn_id: "t1".into(),
        checkpoint: "cp2_tool_wave_skip".into(),
        reason: "pause".into(),
        requested_by: "user".into(),
        durable: true,
        deadline_ms: Some(30_000),
        snapshot_ref: Some(snap_hex),
    };
    pool.suspend_to_wal("act_1", &ws1, r#"{"k":1}"#, &ireq).unwrap();

    // Wrong interrupt_id MUST fail closed
    assert_eq!(
        pool.resume_from_wal("act_1", "int_wrong", "user", None)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    // Exact interrupt_id succeeds ONCE
    let _ = pool.resume_from_wal("act_1", "int_exact_1", "user", None).unwrap();
    // Second resume (replay) MUST fail closed
    assert_eq!(
        pool.resume_from_wal("act_1", "int_exact_1", "user", None)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );

    // P1 #12: Duplicate actor_id rejected; post-shutdown spawns rejected!
    pool.spawn_actor("dup_a", ws1.clone(), |_| async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok("done".into())
    })
    .await
    .unwrap();
    assert_eq!(
        pool.spawn_actor("dup_a", ws1.clone(), |_| async move { Ok("dup".into()) })
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    pool.shutdown().await;
    assert_eq!(
        pool.spawn_actor("after_shut", ws1.clone(), |_| async move { Ok("no".into()) })
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );

    // P1 #13: Memory tier session/workspace scoping + unreadable source_files fail-closed
    let mem = LocalMemoryStore::open(&base.join("mem.db")).unwrap();
    let ws1_id = lyon_memory::workspace_id_for_root(&ws1).unwrap();
    let ws2_id = lyon_memory::workspace_id_for_root(&ws2).unwrap();

    // Unreadable dependency MUST fail closed (never silently store empty hashes!)
    let bad_entry = MemoryEntry {
        entry_id: "mem_missing_dep".into(),
        tier: MemoryTier::L2Project,
        key: "dep".into(),
        content: "depends on missing".into(),
        node_id: None,
        project_id: Some("p1".into()),
        embedding: None,
        updated_at_ms: Some(1),
    };
    assert!(mem
        .put_scoped(
            &bad_entry,
            &lyon_memory::MemoryScope {
                session_id: None,
                workspace_id: Some(ws1_id.clone()),
                project_id: Some("p1".into()),
            },
            Some(&ws1),
            &["does_not_exist.rs".into()],
        )
        .is_err());

    // Scoped L1 entry in session s1 MUST NOT leak into session s2
    let l1_entry = MemoryEntry {
        entry_id: "mem_s1_only".into(),
        tier: MemoryTier::L1Session,
        key: "secret".into(),
        content: "session 1 secret".into(),
        node_id: None,
        project_id: None,
        embedding: None,
        updated_at_ms: Some(2),
    };
    mem.put_scoped(
        &l1_entry,
        &lyon_memory::MemoryScope {
            session_id: Some("s1".into()),
            workspace_id: Some(ws1_id.clone()),
            project_id: None,
        },
        Some(&ws1),
        &["dep.rs".into()],
    )
    .unwrap();
    assert_eq!(
        mem.recall_scoped(
            Some(MemoryTier::L1Session),
            &lyon_memory::MemoryScope {
                session_id: Some("s2".into()),
                workspace_id: Some(ws1_id.clone()),
                project_id: None,
            },
            None,
            false,
            10,
        )
        .unwrap()
        .len(),
        0
    );
    assert_eq!(
        mem.recall_scoped(
            Some(MemoryTier::L1Session),
            &lyon_memory::MemoryScope {
                session_id: Some("s1".into()),
                workspace_id: Some(ws1_id.clone()),
                project_id: None,
            },
            None,
            false,
            10,
        )
        .unwrap()
        .len(),
        1
    );

    // L2 entry in ws1 MUST NOT leak into ws2
    let l2_entry = MemoryEntry {
        entry_id: "mem_ws1_only".into(),
        tier: MemoryTier::L2Project,
        key: "arch".into(),
        content: "ws1 only".into(),
        node_id: None,
        project_id: Some("p1".into()),
        embedding: None,
        updated_at_ms: Some(3),
    };
    mem.put_scoped(
        &l2_entry,
        &lyon_memory::MemoryScope {
            session_id: None,
            workspace_id: Some(ws1_id.clone()),
            project_id: Some("p1".into()),
        },
        Some(&ws1),
        &["dep.rs".into()],
    )
    .unwrap();
    assert_eq!(
        mem.recall_scoped(
            Some(MemoryTier::L2Project),
            &lyon_memory::MemoryScope {
                session_id: None,
                workspace_id: Some(ws2_id),
                project_id: Some("p1".into()),
            },
            None,
            false,
            10,
        )
        .unwrap()
        .len(),
        0
    );

    let _ = std::fs::remove_dir_all(&base);
}


#[test]
fn p4_r3_empty_ws_rejection_precreate_boundary_mode_0000_attach_2pc_and_non_wildcard_tiers() {
    let base = test_dir("r3_hardening");
    let ws = base.join("ws");
    let state = base.join("state");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("f.txt"), "v1\n").unwrap();

    // 1. #6: CasStore::open_for_workspace MUST validate BEFORE creating any dirs inside workspace!
    let inside_cas = ws.join("never_create_me/cas");
    assert!(CasStore::open_for_workspace(&inside_cas, &ws).is_err());
    assert!(
        !ws.join("never_create_me").exists(),
        "rejected CAS path inside workspace must NEVER create any directories"
    );

    let cas = CasStore::open_for_workspace(state.join("cas"), &ws).unwrap();
    let ws_id = lyon_memory::workspace_id_for_root(&ws).unwrap();

    // 2. #8: Preserve legal Unix mode 0o000 (not coerced to 0o644 or rejected!)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Create readable file, capture 0o755, then construct verified manifest with legal 0o000 mode
        // and verify compute_canonical_snapshot_ref + load_verified_manifest + restore_snapshot_atomic
        // preserve exact 0o000 permissions!
        let zero_sha = cas.put_blob(b"locked\n").unwrap();
        let mut modes = std::collections::BTreeMap::new();
        modes.insert("locked.txt".into(), 0o000u32);
        let snap_zero = cas
            .store_constructed_snapshot(
                &ws,
                vec![lyon_contracts::memory_dag::CasFile {
                    path: "locked.txt".into(),
                    sha256: zero_sha,
                    size: 7,
                    deleted: Some(false),
                }],
                modes,
            )
            .unwrap();
        let loaded = cas.load_verified_manifest(&snap_zero.snapshot_ref, &ws).unwrap();
        assert_eq!(loaded.file_modes.get("locked.txt").copied(), Some(0o000));
        let _ = cas.restore_snapshot_atomic(&ws, &snap_zero.snapshot_ref, None).unwrap();
        let actual_mode = std::fs::metadata(ws.join("locked.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(actual_mode, 0o000, "exact legal Unix mode 0o000 must be restored");
        // Restore permissions so cleanup succeeds cleanly
        std::fs::set_permissions(ws.join("locked.txt"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let _ = std::fs::remove_file(ws.join("locked.txt"));
        std::fs::write(ws.join("f.txt"), "v1\n").unwrap();
    }

    // 3. #1: Empty workspace_id MUST be rejected in ensure_session_for_workspace AND never bypass rewind ownership!
    let dag = DagSessionStore::open(&state.join("dag.db")).unwrap();
    let snap1 = cas.capture_snapshot(&ws, None).unwrap();
    assert!(dag.ensure_session_for_workspace("s_empty", "", &snap1.snapshot_ref).is_err());

    // 4. #2 + #9: True SINGLE-DB crash-atomic WAL tx (co-located `dag_*` + `messages` + `sessions` + `tool_wal`)!
    let single_db_path = state.join("single_sessions.db");
    {
        let conn = rusqlite::Connection::open(&single_db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, title TEXT NOT NULL, updated INTEGER NOT NULL);
             CREATE TABLE messages (session_id TEXT NOT NULL, seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(session_id, seq));
             CREATE TABLE tool_wal (session_id TEXT NOT NULL, call_id TEXT NOT NULL, tool_name TEXT NOT NULL, args_summary TEXT NOT NULL, status TEXT NOT NULL, result_summary TEXT NOT NULL, PRIMARY KEY(session_id, call_id));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES ('s_single', ?1, 'single', 1)",
            [ws.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages VALUES ('s_single', 0, ?1)",
            [json!({"role":"user","content":"turn1"}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages VALUES ('s_single', 1, ?1)",
            [json!({"role":"assistant","content":"turn2"}).to_string()],
        )
        .unwrap();
    }

    let single_dag = DagSessionStore::open(&single_db_path).unwrap();
    assert_eq!(
        single_dag
            .migrate_legacy_linear_session_for_workspace("s_single", Some(&ws_id), &snap1.snapshot_ref)
            .unwrap(),
        2
    );
    // #1: Re-migrating an already-migrated session under a DIFFERENT workspace_id MUST fail closed BEFORE early return!
    assert_eq!(
        single_dag
            .migrate_legacy_linear_session_for_workspace(
                "s_single",
                Some("deadbeefdeadbeef"),
                &snap1.snapshot_ref,
            )
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );

    let lineage = single_dag.active_lineage("s_single").unwrap();
    let n1 = lineage[1].clone();
    std::fs::write(ws.join("f.txt"), "v2\n").unwrap();
    let snap2 = cas.capture_snapshot(&ws, None).unwrap();
    let n2 = single_dag
        .append_node_with_raw(
            "s_single",
            None,
            "assistant",
            "turn3",
            &snap2.snapshot_ref,
            None,
            Some(r#"[{"id":"t1","status":"completed"}]"#),
            Some(&json!({"role":"assistant","content":"turn3"}).to_string()),
        )
        .unwrap();

    // Inject DB commit fault: BOTH `messages` (still 2 rows!) AND `f.txt` (still v2!) MUST stay untouched!
    let lock1 = cas.lock_workspace(&ws).unwrap();
    let fault_res = single_dag
        .atomic_rewind_with_lock(
            lock1,
            &RewindRequest {
                session_id: "s_single".into(),
                target_node: n1.node_id.clone(),
                restore_files: true,
                restore_messages: Some(true),
                restore_tasks: Some(true),
                expected_current_node: Some(n2.node_id.clone()),
            },
            &cas,
            &ws,
            None,
            true,
        )
        .unwrap();
    assert!(!fault_res.ok);
    assert_eq!(std::fs::read_to_string(ws.join("f.txt")).unwrap(), "v2\n");
    {
        let conn = rusqlite::Connection::open(&single_db_path).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages WHERE session_id='s_single'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 2, "single-DB tx rollback must keep messages untouched");
    }

    // Real unified single-DB rewind commits files + dag_* + messages + active_tasks_json atomically!
    let lock2 = cas.lock_workspace(&ws).unwrap();
    let ok_res = single_dag
        .atomic_rewind_with_lock(
            lock2,
            &RewindRequest {
                session_id: "s_single".into(),
                target_node: n1.node_id.clone(),
                restore_files: true,
                restore_messages: Some(true),
                restore_tasks: Some(true),
                expected_current_node: Some(n2.node_id.clone()),
            },
            &cas,
            &ws,
            None,
            false,
        )
        .unwrap();
    assert!(ok_res.ok);
    assert_eq!(std::fs::read_to_string(ws.join("f.txt")).unwrap(), "v1\n");
    {
        let conn = rusqlite::Connection::open(&single_db_path).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages WHERE session_id='s_single'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1, "single-DB WAL tx commit must rewind messages to 1 row");
    }

    // 5. #13: Non-wildcard L2 scope MUST reject recall without workspace_id (no project-only bypass!)
    let mem = LocalMemoryStore::open(&state.join("mem_r3.db")).unwrap();
    let l2 = MemoryEntry {
        entry_id: "mem_r3_l2".into(),
        tier: MemoryTier::L2Project,
        key: "k".into(),
        content: "v".into(),
        node_id: None,
        project_id: Some("proj_x".into()),
        embedding: None,
        updated_at_ms: Some(1),
    };
    mem.put_scoped(
        &l2,
        &lyon_memory::MemoryScope {
            session_id: None,
            workspace_id: Some(ws_id.clone()),
            project_id: Some("proj_x".into()),
        },
        Some(&ws),
        &[],
    )
    .unwrap();
    // Recall with project_id ONLY (workspace_id = None) MUST return 0!
    assert_eq!(
        mem.recall(Some(MemoryTier::L2Project), Some("proj_x"), None, false, 10)
            .unwrap()
            .len(),
        0,
        "L2 recall without workspace_id must never bypass workspace isolation"
    );
    // Recall with matching workspace_id returns 1!
    assert_eq!(
        mem.recall_scoped(
            Some(MemoryTier::L2Project),
            &lyon_memory::MemoryScope {
                session_id: None,
                workspace_id: Some(ws_id),
                project_id: Some("proj_x".into()),
            },
            None,
            false,
            10,
        )
        .unwrap()
        .len(),
        1
    );

    let _ = std::fs::remove_dir_all(&base);
}


#[tokio::test]
async fn p4_r4_actor_pool_concurrent_shutdown_barrier_waits_for_full_drain() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let pool = Arc::new(LocalActorPool::open_in_memory(2).unwrap());
    let exited = Arc::new(AtomicBool::new(false));
    let exited_c = Arc::clone(&exited);

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    pool.spawn_actor("slow_drain", std::env::temp_dir(), move |_ctx| async move {
        let _flag = DropFlag(exited_c);
        let _ = started_tx.send(());
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok("done".into())
    })
    .await
    .unwrap();
    started_rx.await.unwrap();

    let p1 = Arc::clone(&pool);
    let p2 = Arc::clone(&pool);
    let e2 = Arc::clone(&exited);
    let ((), ()) = tokio::join!(
        async move { p1.shutdown().await; },
        async move {
            p2.shutdown().await;
            assert!(
                e2.load(Ordering::SeqCst),
                "concurrent shutdown() caller must NOT return before actor has fully exited"
            );
        }
    );
}


#[test]
fn p4_r5_cross_ws_check_before_empty_messages_and_pure_prefix_truncation_sync() {
    let base = test_dir("r5_tiny_fixes");
    let ws = base.join("ws");
    let state = base.join("state");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("x.txt"), "hello\n").unwrap();

    let cas = CasStore::open_for_workspace(state.join("cas"), &ws).unwrap();
    let ws_id = lyon_memory::workspace_id_for_root(&ws).unwrap();
    let snap = cas.capture_snapshot(&ws, None).unwrap();

    // Standalone DAG DB with NO legacy `messages` table (`has_messages == 0`)
    let dag = DagSessionStore::open(&state.join("no_legacy_msgs.db")).unwrap();
    let _ = dag.ensure_session_for_workspace("s_r5", &ws_id, &snap.snapshot_ref).unwrap();

    // #1: Calling migrate with wrong workspace_id MUST fail closed BEFORE `has_messages == 0` early return!
    assert_eq!(
        dag.migrate_legacy_linear_session_for_workspace(
            "s_r5",
            Some("0000111122223333"),
            &snap.snapshot_ref,
        )
        .unwrap_err()
        .kind(),
        std::io::ErrorKind::PermissionDenied
    );

    // #2+#9: Pure-prefix truncation in `sync_external_messages` updates head_node & current_node!
    let m1 = json!({"role": "user", "content": "msg1"});
    let m2 = json!({"role": "assistant", "content": "msg2"});
    let m3 = json!({"role": "user", "content": "msg3"});
    assert_eq!(
        dag.sync_external_messages("s_r5", &ws_id, &snap.snapshot_ref, &[m1.clone(), m2.clone(), m3], None)
            .unwrap(),
        3
    );
    assert_eq!(dag.active_lineage_raw_messages("s_r5").unwrap().len(), 3);
    let node_at_2 = dag.active_lineage("s_r5").unwrap()[2].node_id.clone();

    // Truncate external linear store to pure prefix [m1, m2]
    assert_eq!(
        dag.sync_external_messages("s_r5", &ws_id, &snap.snapshot_ref, &[m1, m2], None)
            .unwrap(),
        0
    );
    assert_eq!(dag.branch_head("s_r5", "b_main").unwrap(), node_at_2);
    assert_eq!(dag.active_lineage_raw_messages("s_r5").unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&base);
}
