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
            "assistant",
            "upgraded to v2 with extra.rs",
            &snap_v2.snapshot_ref,
            r#"["task_v2"]"#,
        )
        .unwrap();

    let br = dag
        .create_branch("s_legacy", Some(&checkpoint_v1), "what-if")
        .unwrap();
    assert_eq!(br.branch_id, "b_whatif");
    let n_branch = dag
        .append_node(
            "s_legacy",
            "assistant",
            "alternative branch exploration",
            &snap_v1.snapshot_ref,
            r#"[]"#,
        )
        .unwrap();

    let merged = dag
        .merge_branch(
            "s_legacy",
            &MergeBranchRequest {
                source_branch_id: br.branch_id.clone(),
                source_head: n_branch.node_id.clone(),
                target_node: n_v2.node_id.clone(),
                strategy: "union".into(),
                expected_snapshot_ref: Some(snap_v2.snapshot_ref.clone()),
            },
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
    let recalled = mem.recall(None, Some("demo"), None, false, 10).unwrap();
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
    let clean = mem.recall(None, Some("demo"), None, false, 10).unwrap();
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
    pool.spawn_actor("worker_a", "sess_1", base.clone(), |ctx| async move {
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

    pool.steer_actor("worker_a", "switch to fast path", SteeringPriority::UserSteer)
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
    std::fs::write(
        state.join("cas/rewind_journal.json"),
        serde_json::to_vec(&json!({
            "workspace_root": ws.to_string_lossy(),
            "target_snapshot_ref": snap_rb.snapshot_ref,
            "rollback_snapshot_ref": snap_rb.snapshot_ref,
            "created_at_ms": 1
        }))
        .unwrap(),
    )
    .unwrap();

    let recovered = cas.recover_interrupted_rewind(&ws).unwrap();
    assert!(recovered);
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap(), "v1\n");
    assert!(!state.join("cas/rewind_journal.json").exists());

    let _ = std::fs::remove_dir_all(&base);
}
