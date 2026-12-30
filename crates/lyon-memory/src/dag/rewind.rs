// Part rewind of `dag.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

impl DagSessionStore {
pub fn merge_branch_with_cas_locked(
    &self,
    lock: &crate::cas::WorkspaceLock,
    session_id: &str,
    req: &MergeBranchRequest,
    cas: &CasStore,
    workspace_root: &Path,
) -> io::Result<DagNode> {
    validate_md::merge(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let canon_ws = cas.ensure_outside_workspace(workspace_root)?;
    let ws_id = workspace_id_for_root(&canon_ws)?;
    if lock.workspace_id() != ws_id {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "WorkspaceLock does not match merge workspace",
        ));
    }

    let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_err)?;

    let (bound_ws, active_branch, current_node): (String, String, String) = tx
        .query_row(
            "SELECT workspace_id, active_branch, current_node FROM dag_session_state WHERE session_id = ?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(sql_err)?;
    if bound_ws.trim().is_empty() || bound_ws != ws_id {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("cross-workspace merge refused: session belongs to {bound_ws}, not {ws_id}"),
        ));
    }

    let source_actual_head: String = tx
        .query_row(
            "SELECT head_node FROM dag_branches WHERE session_id = ?1 AND branch_id = ?2",
            params![session_id, &req.source_branch_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("source branch {} not found", req.source_branch_id),
            )
        })?;
    if source_actual_head != req.source_head {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "stale source_head: requested {} != branch {} head {}",
                req.source_head, req.source_branch_id, source_actual_head
            ),
        ));
    }

    let target_branch = active_branch.clone();
    let target_actual_head: String = tx
        .query_row(
            "SELECT head_node FROM dag_branches WHERE session_id = ?1 AND branch_id = ?2",
            params![session_id, &target_branch],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    if req.target_node != current_node || req.target_node != target_actual_head {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "stale target_node: requested {} != active branch {} head {} (current={})",
                req.target_node, target_branch, target_actual_head, current_node
            ),
        ));
    }
    let source = load_node_tx(&tx, session_id, &req.source_head)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "source_head node not found")
    })?;
    let target = load_node_tx(&tx, session_id, &req.target_node)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "target_node not found")
    })?;
    if target.branch_id != target_branch {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "target_node {} belongs to branch {}, not active branch {}",
                target.node_id, target.branch_id, target_branch
            ),
        ));
    }
    if source.branch_id != req.source_branch_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "source_head {} belongs to branch {}, not {}",
                source.node_id, source.branch_id, req.source_branch_id
            ),
        ));
    }

    if let Some(expected_ref) = req.expected_snapshot_ref.as_deref()
        && target.snapshot_ref != expected_ref {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "merge CAS snapshot_ref mismatch: expected {expected_ref} != target head {}",
                    target.snapshot_ref
                ),
            ));
        }

    let lca_id = find_lca_tx(&tx, session_id, &target.node_id, &source.node_id)?;
    let lca = load_node_tx(&tx, session_id, &lca_id)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "LCA node not found")
    })?;

    let ours_m = cas.load_verified_manifest(&target.snapshot_ref, &canon_ws)?;
    let theirs_m = cas.load_verified_manifest(&source.snapshot_ref, &canon_ws)?;
    let base_m = cas.load_verified_manifest(&lca.snapshot_ref, &canon_ws)?;

    let merged_snap = match req.strategy.as_str() {
        "ours" => target.snapshot_ref.clone(),
        "theirs" => source.snapshot_ref.clone(),
        "union" | "replay" => {
            let (merged_files, merged_modes) =
                three_way_merge_manifests(&base_m, &ours_m, &theirs_m)?;
            let snap =
                cas.store_constructed_snapshot(&canon_ws, merged_files, merged_modes)?;
            snap.snapshot_ref
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported merge strategy: {other}"),
            ));
        }
    };

    let target_tasks: String = tx
        .query_row(
            "SELECT tasks_json FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
            params![session_id, &target.node_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?
        .unwrap_or_else(|| "[]".into());

    let count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM dag_nodes WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    let depth = target.depth.max(source.depth) + 1;
    let nid = make_node_id(session_id, &format!("merge_{count}"), depth);
    let content = format!(
        "merged branch {} ({}) into {} via {} (lca={})",
        req.source_branch_id, req.source_head, target_branch, req.strategy, lca_id
    );
    let raw_json = json!({"role": "system", "content": content}).to_string();
    let merged = DagNode {
        node_id: nid.clone(),
        parent_id: Some(req.target_node.clone()),
        branch_id: target_branch.clone(),
        snapshot_ref: merged_snap,
        role: "system".into(),
        content,
        depth,
        created_at_ms: Some(now_ms()),
        token_count: Some(0),
        children: None,
    };
    validate_md::dag_node(&merged)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

    insert_node_tx(&tx, session_id, &merged, &target_tasks, Some(&raw_json))?;
    tx.execute(
        "UPDATE dag_branches SET active = CASE WHEN branch_id = ?2 THEN 1 ELSE 0 END, head_node = CASE WHEN branch_id = ?2 THEN ?3 ELSE head_node END WHERE session_id = ?1",
        params![session_id, target_branch, nid],
    )
    .map_err(sql_err)?;
    tx.execute(
        "UPDATE dag_session_state SET active_branch = ?2, current_node = ?3, active_tasks_json = ?4 WHERE session_id = ?1",
        params![session_id, target_branch, nid, target_tasks],
    )
    .map_err(sql_err)?;
    tx.commit().map_err(sql_err)?;
    Ok(merged)
}

/// Metadata-only branch merge when snapshots are identical or strategy is `ours`/`theirs`.
/// Fails closed if `union`/`replay` encounters divergent snapshots (requires `merge_branch_with_cas`).
pub fn merge_branch(&self, session_id: &str, req: &MergeBranchRequest) -> io::Result<DagNode> {
    validate_md::merge(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_err)?;

    let (active_branch, current_node): (String, String) = tx
        .query_row(
            "SELECT active_branch, current_node FROM dag_session_state WHERE session_id = ?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sql_err)?;

    let source_actual_head: String = tx
        .query_row(
            "SELECT head_node FROM dag_branches WHERE session_id = ?1 AND branch_id = ?2",
            params![session_id, &req.source_branch_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("source branch {} not found", req.source_branch_id),
            )
        })?;
    if source_actual_head != req.source_head {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "stale source_head: {} != {}",
                req.source_head, source_actual_head
            ),
        ));
    }

    let target_actual_head: String = tx
        .query_row(
            "SELECT head_node FROM dag_branches WHERE session_id = ?1 AND branch_id = ?2",
            params![session_id, &active_branch],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    if req.target_node != current_node || req.target_node != target_actual_head {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "stale target_node: {} != active head {}",
                req.target_node, target_actual_head
            ),
        ));
    }

    let source = load_node_tx(&tx, session_id, &req.source_head)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "source_head node not found")
    })?;
    let target = load_node_tx(&tx, session_id, &req.target_node)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "target_node not found")
    })?;
    if let Some(expected_ref) = req.expected_snapshot_ref.as_deref()
        && target.snapshot_ref != expected_ref {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "merge CAS snapshot_ref mismatch: expected {expected_ref} != {}",
                    target.snapshot_ref
                ),
            ));
        }

    let merged_snap = match req.strategy.as_str() {
        "ours" => target.snapshot_ref.clone(),
        "theirs" => source.snapshot_ref.clone(),
        "union" | "replay" => {
            if source.snapshot_ref == target.snapshot_ref {
                target.snapshot_ref.clone()
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "divergent snapshots require merge_branch_with_cas for 3-way file merge",
                ));
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported merge strategy: {other}"),
            ));
        }
    };

    let count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM dag_nodes WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    let depth = target.depth.max(source.depth) + 1;
    let nid = make_node_id(session_id, &format!("merge_{count}"), depth);
    let content = format!(
        "merged branch {} ({}) into {} via {}",
        req.source_branch_id, req.source_head, active_branch, req.strategy
    );
    let raw_json = json!({"role": "system", "content": content}).to_string();
    let merged = DagNode {
        node_id: nid.clone(),
        parent_id: Some(req.target_node.clone()),
        branch_id: active_branch.clone(),
        snapshot_ref: merged_snap,
        role: "system".into(),
        content,
        depth,
        created_at_ms: Some(now_ms()),
        token_count: Some(0),
        children: None,
    };
    validate_md::dag_node(&merged)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

    insert_node_tx(&tx, session_id, &merged, "[]", Some(&raw_json))?;
    tx.execute(
        "UPDATE dag_branches SET head_node = ?3 WHERE session_id = ?1 AND branch_id = ?2",
        params![session_id, active_branch, nid],
    )
    .map_err(sql_err)?;
    tx.execute(
        "UPDATE dag_session_state SET current_node = ?2 WHERE session_id = ?1",
        params![session_id, nid],
    )
    .map_err(sql_err)?;
    tx.commit().map_err(sql_err)?;
    Ok(merged)
}

/// Returns all nodes, branches, active node, and a human-readable ASCII tree for `/tree`.
pub fn tree(&self, session_id: &str) -> io::Result<(Vec<DagNode>, Vec<BranchSpec>, String, String)> {
    let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
    let current_node: String = conn
        .query_row(
            "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .map_err(sql_err)?;

    let mut nodes = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT node_id, parent_id, branch_id, snapshot_ref, role, content, depth, created_at_ms, token_count FROM dag_nodes WHERE session_id = ?1 ORDER BY depth ASC, created_at_ms ASC")
            .map_err(sql_err)?;
        let mapped = stmt
            .query_map([session_id], |r| {
                Ok(DagNode {
                    node_id: r.get(0)?,
                    parent_id: r.get(1)?,
                    branch_id: r.get(2)?,
                    snapshot_ref: r.get(3)?,
                    role: r.get(4)?,
                    content: r.get(5)?,
                    depth: r.get::<_, i64>(6)? as u32,
                    created_at_ms: r.get::<_, Option<i64>>(7)?.map(|v| v as u64),
                    token_count: r.get::<_, Option<i64>>(8)?.map(|v| v as u32),
                    children: None,
                })
            })
            .map_err(sql_err)?;
        for item in mapped {
            nodes.push(item.map_err(sql_err)?);
        }
    }

    let mut children_map: HashMap<String, Vec<String>> = HashMap::new();
    for n in &nodes {
        if let Some(p) = &n.parent_id {
            children_map.entry(p.clone()).or_default().push(n.node_id.clone());
        }
    }
    for n in &mut nodes {
        if let Some(ch) = children_map.get(&n.node_id) {
            n.children = Some(ch.clone());
        }
    }

    let mut branches = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT branch_id, from_node, name, created_at_ms, active FROM dag_branches WHERE session_id = ?1 ORDER BY created_at_ms ASC")
            .map_err(sql_err)?;
        let mapped = stmt
            .query_map([session_id], |r| {
                Ok(BranchSpec {
                    branch_id: r.get(0)?,
                    from_node: r.get(1)?,
                    name: r.get(2)?,
                    created_at_ms: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                    active: Some(r.get::<_, i64>(4)? != 0),
                })
            })
            .map_err(sql_err)?;
        for item in mapped {
            branches.push(item.map_err(sql_err)?);
        }
    }

    let mut by_id: BTreeMap<&str, &DagNode> = BTreeMap::new();
    for n in &nodes {
        by_id.insert(n.node_id.as_str(), n);
    }
    let mut rendered = String::new();
    if let Some(root) = nodes.iter().find(|n| n.parent_id.is_none()) {
        render_tree_rec(root, &by_id, &current_node, "", true, &mut rendered);
    }

    Ok((nodes, branches, current_node, rendered))
}

/// Executes an atomic `/rewind` across hidden CAS workspace files + SQLite DAG state +
/// co-located legacy `messages` + active tasks using the unified two-phase commit protocol.
pub fn atomic_rewind(
    &self,
    req: &RewindRequest,
    cas: &CasStore,
    workspace_root: &Path,
) -> io::Result<RewindReceipt> {
    let canon_ws = cas.ensure_outside_workspace(workspace_root)?;
    let lock = cas.lock_workspace(&canon_ws)?;
    self.atomic_rewind_with_lock(lock, req, cas, &canon_ws, None, false)
}

/// Same as `atomic_rewind`, allowing deterministic file-restore fault injection for tests.
pub fn atomic_rewind_with_fault(
    &self,
    req: &RewindRequest,
    cas: &CasStore,
    workspace_root: &Path,
    inject_file_fault_after: Option<usize>,
) -> io::Result<RewindReceipt> {
    let canon_ws = cas.ensure_outside_workspace(workspace_root)?;
    let lock = cas.lock_workspace(&canon_ws)?;
    self.atomic_rewind_with_lock(lock, req, cas, &canon_ws, inject_file_fault_after, false)
}

/// Full two-phase atomic rewind taking ownership of an ALREADY-HELD `WorkspaceLock`
/// (zero unlocked gap across recovery -> snapshot -> file apply -> single-DB SQLite WAL commit -> rollback).
/// Commits `dag_branches`, `dag_session_state` (`active_tasks_json`), `dag_rewind_commits(tx_id)`,
/// AND co-located `messages` + `sessions.updated` (checking `tool_wal`) in ONE SINGLE-DB
/// crash-atomic SQLite WAL transaction (zero `ATTACH` cross-DB tear!).
pub fn atomic_rewind_with_lock(
    &self,
    lock: crate::cas::WorkspaceLock,
    req: &RewindRequest,
    cas: &CasStore,
    workspace_root: &Path,
    inject_file_fault_after: Option<usize>,
    inject_db_fault: bool,
) -> io::Result<RewindReceipt> {
    let started = Instant::now();
    validate_md::rewind_request(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    let canon_ws = cas.ensure_outside_workspace(workspace_root)?;
    let ws_id = workspace_id_for_root(&canon_ws)?;
    if lock.workspace_id() != ws_id {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "WorkspaceLock does not match rewind workspace",
        ));
    }
    let tx_id = format!(
        "rw_{}_{}",
        now_ms(),
        REWIND_TX_SEQ.fetch_add(1, Ordering::Relaxed)
    );

    // Phase 0: Pre-read & validate session ownership (NEVER allow empty workspace_id bypass!),
    // target node, and expected_current_node CAS guard under the held WorkspaceLock.
    let (current_node, target_node_obj, messages_to_rewind, tasks_to_rewind, target_tasks, target_lineage) = {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let (bound_ws, cur_id): (String, String) = conn
            .query_row(
                "SELECT workspace_id, current_node FROM dag_session_state WHERE session_id = ?1",
                [&req.session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("DAG session {} not found", req.session_id),
                )
            })?;

        if bound_ws.trim().is_empty() || bound_ws != ws_id {
            return validated_failed_rewind(
                &req.target_node,
                started,
                format!(
                    "cross-workspace rewind refused: session bound to {:?}, requested {:?}",
                    bound_ws, ws_id
                ),
            );
        }

        let Some(target_obj) = load_node_conn(&conn, &req.session_id, &req.target_node)? else {
            return validated_failed_rewind(
                &req.target_node,
                started,
                format!("target node {} not found", req.target_node),
            );
        };
        if let Some(expected) = req.expected_current_node.as_deref()
            && cur_id != expected {
                return validated_failed_rewind(
                    &req.target_node,
                    started,
                    format!(
                        "CAS current_node mismatch: expected {expected} != actual {cur_id}"
                    ),
                );
            }
        let cur_depth: u32 = conn
            .query_row(
                "SELECT depth FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![&req.session_id, &cur_id],
                |r| r.get::<_, i64>(0).map(|d| d as u32),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or(0);
        let msgs_rewound = if req.restore_messages != Some(false) {
            cur_depth.saturating_sub(target_obj.depth)
        } else {
            0
        };
        let cur_tasks: String = conn
            .query_row(
                "SELECT active_tasks_json FROM dag_session_state WHERE session_id = ?1",
                [&req.session_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or_else(|| "[]".into());
        let tgt_tasks: String = conn
            .query_row(
                "SELECT tasks_json FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![&req.session_id, &req.target_node],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or_else(|| "[]".into());
        let tasks_rewound = if req.restore_tasks != Some(false) && cur_tasks != tgt_tasks {
            let c_arr: Vec<Value> = serde_json::from_str(&cur_tasks).unwrap_or_default();
            let t_arr: Vec<Value> = serde_json::from_str(&tgt_tasks).unwrap_or_default();
            c_arr.len().abs_diff(t_arr.len()).max(1) as u32
        } else {
            0
        };
        let lineage = load_lineage_raw_messages_conn(&conn, &req.session_id, &req.target_node)?;
        (cur_id, target_obj, msgs_rewound, tasks_rewound, tgt_tasks, lineage)
    };

    // Phase 1: Apply files under the SAME continuous WorkspaceLock while keeping journal intact!
    let mut prepared_opt = None;
    let mut metadata_only_lock = None;
    let files_restored = if req.restore_files {
        match cas.begin_rewind_tx_with_lock(
            lock,
            &canon_ws,
            &target_node_obj.snapshot_ref,
            &tx_id,
            inject_file_fault_after,
        ) {
            Ok(prepared) => {
                let cnt = prepared.files_restored();
                prepared_opt = Some(prepared);
                cnt
            }
            Err(e) => {
                return validated_failed_rewind(
                    &req.target_node,
                    started,
                    format!("atomic CAS file rewind failed: {e}"),
                );
            }
        }
    } else {
        metadata_only_lock = Some(lock);
        0
    };

    // Phase 2: Commit DAG + active_tasks_json + co-located `messages` + `sessions.updated` +
    // `dag_rewind_commits(tx_id)` in ONE SINGLE-DB crash-atomic SQLite IMMEDIATE WAL tx!
    let db_res = (|| -> io::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let actual_cur: String = tx
            .query_row(
                "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
                [&req.session_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        if actual_cur != current_node {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "concurrent session mutation detected during atomic rewind",
            ));
        }
        if req.restore_messages != Some(false) {
            // Fail closed if co-located `tool_wal` has pending tool writes for this session.
            let has_wal: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tool_wal'",
                    [],
                    |r| r.get(0),
                )
                .map_err(sql_err)?;
            if has_wal > 0 {
                let pending_wal: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM tool_wal WHERE session_id = ?1",
                        [&req.session_id],
                        |r| r.get(0),
                    )
                    .map_err(sql_err)?;
                if pending_wal > 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "session has pending tool_wal writes; refusing rewind",
                    ));
                }
            }

            tx.execute(
                "UPDATE dag_branches SET active = CASE WHEN branch_id = ?2 THEN 1 ELSE 0 END, head_node = CASE WHEN branch_id = ?2 THEN ?3 ELSE head_node END WHERE session_id = ?1",
                params![&req.session_id, &target_node_obj.branch_id, &req.target_node],
            )
            .map_err(sql_err)?;
            tx.execute(
                "UPDATE dag_session_state SET active_branch = ?2, current_node = ?3 WHERE session_id = ?1",
                params![&req.session_id, &target_node_obj.branch_id, &req.target_node],
            )
            .map_err(sql_err)?;

            // Sync single-DB `messages` table (and `sessions.updated`) in the EXACT SAME WAL tx!
            let has_messages: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='messages'",
                    [],
                    |r| r.get(0),
                )
                .map_err(sql_err)?;
            if has_messages > 0 {
                tx.execute(
                    "DELETE FROM messages WHERE session_id = ?1",
                    [&req.session_id],
                )
                .map_err(sql_err)?;
                for (seq, val) in target_lineage.iter().enumerate() {
                    let raw = serde_json::to_string(val)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    tx.execute(
                        "INSERT INTO messages (session_id, seq, data) VALUES (?1, ?2, ?3)",
                        params![&req.session_id, seq as i64, raw],
                    )
                    .map_err(sql_err)?;
                }
            }
            let has_sessions: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sessions'",
                    [],
                    |r| r.get(0),
                )
                .map_err(sql_err)?;
            if has_sessions > 0 {
                let updated_secs = (now_ms() / 1000) as i64;
                tx.execute(
                    "UPDATE sessions SET updated = ?2 WHERE id = ?1",
                    params![&req.session_id, updated_secs],
                )
                .map_err(sql_err)?;
            }
        }
        if req.restore_tasks != Some(false) {
            tx.execute(
                "UPDATE dag_session_state SET active_tasks_json = ?2 WHERE session_id = ?1",
                params![&req.session_id, &target_tasks],
            )
            .map_err(sql_err)?;
        }
        tx.execute(
            "INSERT INTO dag_rewind_commits (tx_id, session_id, target_node, committed_at_ms) VALUES (?1, ?2, ?3, ?4)",
            params![&tx_id, &req.session_id, &req.target_node, now_ms() as i64],
        )
        .map_err(sql_err)?;
        if inject_db_fault {
            return Err(io::Error::other(
                "injected SQLite commit failure before tx.commit()",
            ));
        }
        tx.commit().map_err(sql_err)?;
        Ok(())
    })();

    if let Err(db_err) = db_res {
        if let Some(prepared) = prepared_opt
            && let Err(rb_err) = prepared.abort_and_rollback() {
                return validated_failed_rewind(
                    &req.target_node,
                    started,
                    format!(
                        "atomic rewind DB commit failed ({db_err}) AND file rollback failed ({rb_err}); journal retained"
                    ),
                );
            }
        drop(metadata_only_lock);
        return validated_failed_rewind(
            &req.target_node,
            started,
            format!("atomic rewind DB commit failed (files + DB cleanly rolled back): {db_err}"),
        );
    }

    // Phase 3: Delete durable journal ONLY AFTER SQLite commit succeeded!
    if let Some(prepared) = prepared_opt {
        prepared.commit()?;
    }
    drop(metadata_only_lock);

    let receipt = RewindReceipt {
        ok: true,
        target_node: req.target_node.clone(),
        files_restored,
        messages_rewound: messages_to_rewind,
        tasks_rewound: tasks_to_rewind,
        snapshot_ref: Some(target_node_obj.snapshot_ref),
        atomic: Some(true),
        elapsed_ms: Some(started.elapsed().as_millis() as u32),
        error: None,
    };
    validate_md::rewind_receipt(&receipt)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(receipt)
}
}
