use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use lyon_contracts::memory_dag::{
    BranchSpec, DagNode, MergeBranchRequest, RewindReceipt, RewindRequest,
};
use lyon_contracts::validate::memory_dag_rules as validate_md;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;

use crate::cas::{now_ms, sha256_hex, CasStore};

const DAG_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS dag_nodes (
    session_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    parent_id TEXT,
    branch_id TEXT NOT NULL,
    snapshot_ref TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    depth INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    token_count INTEGER,
    tasks_json TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (session_id, node_id)
);
CREATE TABLE IF NOT EXISTS dag_branches (
    session_id TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    from_node TEXT NOT NULL,
    head_node TEXT NOT NULL,
    name TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    active INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (session_id, branch_id)
);
CREATE TABLE IF NOT EXISTS dag_session_state (
    session_id TEXT PRIMARY KEY,
    active_branch TEXT NOT NULL,
    current_node TEXT NOT NULL,
    migrated_from_legacy INTEGER NOT NULL DEFAULT 0
);
"#;

/// Local SQLite DAG Session Tree supporting lossless migration of legacy linear sessions,
/// `/tree`, `/branch`, `/merge-branch`, and atomic CAS `/rewind`.
pub struct DagSessionStore {
    conn: Mutex<Connection>,
}

impl DagSessionStore {
    pub fn open(db_path: &Path) -> io::Result<Self> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(db_path).map_err(sql_err)?;
        conn.pragma_update(None, "journal_mode", "WAL").map_err(sql_err)?;
        conn.pragma_update(None, "synchronous", "FULL").map_err(sql_err)?;
        conn.execute_batch(DAG_SCHEMA).map_err(sql_err)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> io::Result<Self> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        conn.execute_batch(DAG_SCHEMA).map_err(sql_err)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Initializes a new DAG session with a canonical `root` node (`depth=0, parent_id=None`)
    /// and `b_main` branch. Idempotent if the session already exists.
    pub fn ensure_session(&self, session_id: &str, root_snapshot_ref: &str) -> io::Result<DagNode> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        if let Some(existing) = load_root_node_tx(&tx, session_id)? {
            tx.commit().map_err(sql_err)?;
            return Ok(existing);
        }
        let root_id = make_node_id(session_id, "root", 0);
        let ts = now_ms();
        let root = DagNode {
            node_id: root_id.clone(),
            parent_id: None,
            branch_id: "b_main".into(),
            snapshot_ref: root_snapshot_ref.to_owned(),
            role: "root".into(),
            content: "session root".into(),
            depth: 0,
            created_at_ms: Some(ts),
            token_count: Some(0),
            children: None,
        };
        validate_md::dag_node(&root)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        insert_node_tx(&tx, session_id, &root, "[]")?;
        tx.execute(
            "INSERT INTO dag_branches (session_id, branch_id, from_node, head_node, name, created_at_ms, active) VALUES (?1, 'b_main', ?2, ?2, 'main', ?3, 1)",
            params![session_id, root_id, ts as i64],
        )
        .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO dag_session_state (session_id, active_branch, current_node, migrated_from_legacy) VALUES (?1, 'b_main', ?2, 0)",
            params![session_id, root_id],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(root)
    }

    /// Losslessly migrates a legacy linear `lyon-rust` SQLite session (`sessions` + `messages`)
    /// into the DAG Session Tree without altering or dropping any legacy rows.
    /// Returns the number of legacy messages migrated.
    pub fn migrate_legacy_linear_session(
        &self,
        session_id: &str,
        initial_snapshot_ref: &str,
    ) -> io::Result<usize> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;

        // If already migrated, return existing non-root node count (idempotent!).
        let already: Option<i64> = tx
            .query_row(
                "SELECT migrated_from_legacy FROM dag_session_state WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if already == Some(1) {
            let cnt: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM dag_nodes WHERE session_id = ?1 AND depth > 0",
                    [session_id],
                    |r| r.get(0),
                )
                .map_err(sql_err)?;
            tx.commit().map_err(sql_err)?;
            return Ok(cnt as usize);
        }

        // Check if legacy `messages` table exists in this SQLite DB.
        let has_legacy: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='messages'",
                [],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let mut legacy_rows: Vec<(i64, String)> = Vec::new();
        if has_legacy > 0 {
            let mut stmt = tx
                .prepare("SELECT seq, data FROM messages WHERE session_id = ?1 ORDER BY seq ASC")
                .map_err(sql_err)?;
            let mapped = stmt
                .query_map([session_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .map_err(sql_err)?;
            for row in mapped {
                legacy_rows.push(row.map_err(sql_err)?);
            }
        }

        let ts = now_ms();
        let root_id = make_node_id(session_id, "root", 0);
        let root = DagNode {
            node_id: root_id.clone(),
            parent_id: None,
            branch_id: "b_main".into(),
            snapshot_ref: initial_snapshot_ref.to_owned(),
            role: "root".into(),
            content: "migrated legacy session root".into(),
            depth: 0,
            created_at_ms: Some(ts),
            token_count: Some(0),
            children: None,
        };
        validate_md::dag_node(&root)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        insert_node_tx(&tx, session_id, &root, "[]")?;

        let mut parent = root_id.clone();
        let mut depth: u32 = 0;
        for (seq, raw_json) in &legacy_rows {
            depth += 1;
            let parsed: Value = serde_json::from_str(raw_json).unwrap_or(Value::Null);
            let role = parsed
                .get("role")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty() && *r != "root")
                .unwrap_or("assistant")
                .to_owned();
            let content = parsed
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| raw_json.clone());
            let node_id = make_node_id(session_id, &format!("legacy_{seq}"), depth);
            let node = DagNode {
                node_id: node_id.clone(),
                parent_id: Some(parent.clone()),
                branch_id: "b_main".into(),
                snapshot_ref: initial_snapshot_ref.to_owned(),
                role,
                content,
                depth,
                created_at_ms: Some(ts + u64::from(depth)),
                token_count: None,
                children: None,
            };
            validate_md::dag_node(&node)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            insert_node_tx(&tx, session_id, &node, "[]")?;
            parent = node_id;
        }

        tx.execute(
            "INSERT OR REPLACE INTO dag_branches (session_id, branch_id, from_node, head_node, name, created_at_ms, active) VALUES (?1, 'b_main', ?2, ?3, 'main', ?4, 1)",
            params![session_id, root_id, parent, ts as i64],
        )
        .map_err(sql_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO dag_session_state (session_id, active_branch, current_node, migrated_from_legacy) VALUES (?1, 'b_main', ?2, 1)",
            params![session_id, parent],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(legacy_rows.len())
    }

    /// Appends a new validated `DagNode` to the session's active branch head.
    pub fn append_node(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        snapshot_ref: &str,
        tasks_json: &str,
    ) -> io::Result<DagNode> {
        if role == "root" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot append a non-root node with role=root",
            ));
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let (branch_id, current_node): (String, String) = tx
            .query_row(
                "SELECT active_branch, current_node FROM dag_session_state WHERE session_id = ?1",
                [session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(sql_err)?;
        let parent_depth: u32 = tx
            .query_row(
                "SELECT depth FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![session_id, current_node],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let total: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM dag_nodes WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;

        let depth = parent_depth + 1;
        let ts = now_ms();
        let node_id = make_node_id(session_id, &format!("{branch_id}_{total}_{ts}"), depth);
        let node = DagNode {
            node_id: node_id.clone(),
            parent_id: Some(current_node),
            branch_id: branch_id.clone(),
            snapshot_ref: snapshot_ref.to_owned(),
            role: role.to_owned(),
            content: content.to_owned(),
            depth,
            created_at_ms: Some(ts),
            token_count: Some((content.len().div_ceil(4)) as u32),
            children: None,
        };
        validate_md::dag_node(&node)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        insert_node_tx(&tx, session_id, &node, tasks_json)?;
        tx.execute(
            "UPDATE dag_branches SET head_node = ?3 WHERE session_id = ?1 AND branch_id = ?2",
            params![session_id, branch_id, node_id],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE dag_session_state SET current_node = ?2 WHERE session_id = ?1",
            params![session_id, node_id],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(node)
    }

    /// Creates and activates a new branch (`/branch`) rooted at `from_node` (or current head).
    pub fn create_branch(
        &self,
        session_id: &str,
        from_node: Option<&str>,
        name: &str,
    ) -> io::Result<BranchSpec> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let base_node = match from_node {
            Some(n) => {
                let exists: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                        params![session_id, n],
                        |r| r.get(0),
                    )
                    .map_err(sql_err)?;
                if exists == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("branch base node not found: {n}"),
                    ));
                }
                n.to_owned()
            }
            None => tx
                .query_row(
                    "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
                    [session_id],
                    |r| r.get::<_, String>(0),
                )
                .map_err(sql_err)?,
        };

        let slug: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .take(24)
            .collect();
        let branch_id = if slug.len() >= 2 {
            format!("b_{slug}")
        } else {
            format!("b_{}", &sha256_hex(name.as_bytes())[..8])
        };
        let ts = now_ms();
        let spec = BranchSpec {
            branch_id: branch_id.clone(),
            from_node: base_node.clone(),
            name: name.to_owned(),
            created_at_ms: Some(ts),
            active: Some(true),
        };
        validate_md::branch(&spec)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        tx.execute(
            "UPDATE dag_branches SET active = 0 WHERE session_id = ?1",
            [session_id],
        )
        .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO dag_branches (session_id, branch_id, from_node, head_node, name, created_at_ms, active) VALUES (?1, ?2, ?3, ?3, ?4, ?5, 1)",
            params![session_id, branch_id, base_node, name, ts as i64],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE dag_session_state SET active_branch = ?2, current_node = ?3 WHERE session_id = ?1",
            params![session_id, branch_id, base_node],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(spec)
    }

    /// Merges a source branch into `target_node` (`/merge-branch`) using strategy
    /// `ours | theirs | union | replay`, respecting optional `expected_snapshot_ref` CAS guard.
    pub fn merge_branch(
        &self,
        session_id: &str,
        req: &MergeBranchRequest,
    ) -> io::Result<DagNode> {
        validate_md::merge(req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;

        let src = load_node_tx(&tx, session_id, &req.source_head)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("source_head not found: {}", req.source_head))
        })?;
        let dst = load_node_tx(&tx, session_id, &req.target_node)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("target_node not found: {}", req.target_node))
        })?;

        if let Some(exp) = &req.expected_snapshot_ref {
            if &dst.snapshot_ref != exp {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "merge CAS snapshot mismatch: expected {exp}, target has {}",
                        dst.snapshot_ref
                    ),
                ));
            }
        }

        let (merged_snapshot, merged_content) = match req.strategy.as_str() {
            "ours" => (dst.snapshot_ref.clone(), format!("[merge:ours {} -> {}] {}", req.source_branch_id, dst.branch_id, dst.content)),
            "theirs" => (src.snapshot_ref.clone(), format!("[merge:theirs {} -> {}] {}", req.source_branch_id, dst.branch_id, src.content)),
            "union" => (
                src.snapshot_ref.clone(),
                format!(
                    "[merge:union {} -> {}]\n--- target ---\n{}\n--- source ---\n{}",
                    req.source_branch_id, dst.branch_id, dst.content, src.content
                ),
            ),
            "replay" => (
                src.snapshot_ref.clone(),
                format!("[merge:replay {} on {}] {}", req.source_branch_id, dst.node_id, src.content),
            ),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsupported merge strategy: {other}"),
                ));
            }
        };

        let ts = now_ms();
        let depth = dst.depth + 1;
        let merge_id = make_node_id(session_id, &format!("merge_{}_{}_{ts}", req.source_head, req.target_node), depth);
        let merged = DagNode {
            node_id: merge_id.clone(),
            parent_id: Some(dst.node_id.clone()),
            branch_id: dst.branch_id.clone(),
            snapshot_ref: merged_snapshot,
            role: "assistant".into(),
            content: merged_content,
            depth,
            created_at_ms: Some(ts),
            token_count: None,
            children: None,
        };
        validate_md::dag_node(&merged)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        insert_node_tx(&tx, session_id, &merged, "[]")?;
        tx.execute(
            "UPDATE dag_branches SET active = CASE WHEN branch_id = ?2 THEN 1 ELSE 0 END, head_node = CASE WHEN branch_id = ?2 THEN ?3 ELSE head_node END WHERE session_id = ?1",
            params![session_id, dst.branch_id, merge_id],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE dag_session_state SET active_branch = ?2, current_node = ?3 WHERE session_id = ?1",
            params![session_id, dst.branch_id, merge_id],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(merged)
    }

    /// Returns all nodes (with populated `children`), branches, active node, and formatted ASCII tree (`/tree`).
    pub fn tree(&self, session_id: &str) -> io::Result<(Vec<DagNode>, Vec<BranchSpec>, String, String)> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut nodes = load_all_nodes(&conn, session_id)?;
        let mut child_map: HashMap<String, Vec<String>> = HashMap::new();
        for n in &nodes {
            if let Some(p) = &n.parent_id {
                child_map.entry(p.clone()).or_default().push(n.node_id.clone());
            }
        }
        for n in &mut nodes {
            if let Some(ch) = child_map.get(&n.node_id) {
                n.children = Some(ch.clone());
            }
        }
        let branches = load_all_branches(&conn, session_id)?;
        let current_node: String = conn
            .query_row(
                "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or_default();

        let rendered = render_tree(&nodes, &current_node);
        Ok((nodes, branches, current_node, rendered))
    }

    /// Returns the linear path of nodes from `root` to `current_node` (active branch lineage).
    pub fn active_lineage(&self, session_id: &str) -> io::Result<Vec<DagNode>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let current: String = conn
            .query_row(
                "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let nodes = load_all_nodes(&conn, session_id)?;
        let by_id: HashMap<&str, &DagNode> = nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
        let mut chain = Vec::new();
        let mut cur = Some(current.as_str());
        let mut guard = 0usize;
        while let Some(id) = cur {
            guard += 1;
            if guard > nodes.len() + 1 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "cycle detected in DAG"));
            }
            if let Some(n) = by_id.get(id) {
                chain.push((*n).clone());
                cur = n.parent_id.as_deref();
            } else {
                break;
            }
        }
        chain.reverse();
        Ok(chain)
    }

    /// Atomically rewinds files (via CAS), conversation lineage, and tasks checklist to `req.target_node`.
    /// On ANY failure (CAS mismatch, missing blob, injected I/O failure), rolls back completely
    /// and returns a validated `RewindReceipt { ok: false, files_restored: 0, messages_rewound: 0, tasks_rewound: 0, error: Some(...) }`.
    pub fn atomic_rewind(
        &self,
        req: &RewindRequest,
        cas: &CasStore,
        workspace_root: &Path,
    ) -> io::Result<RewindReceipt> {
        self.atomic_rewind_with_fault(req, cas, workspace_root, None)
    }

    pub fn atomic_rewind_with_fault(
        &self,
        req: &RewindRequest,
        cas: &CasStore,
        workspace_root: &Path,
        inject_file_fault_after: Option<usize>,
    ) -> io::Result<RewindReceipt> {
        validate_md::rewind_request(req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let started = Instant::now();

        let (current_node, target_node_obj, messages_to_rewind, tasks_to_rewind) = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let cur: Option<String> = conn
                .query_row(
                    "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
                    [&req.session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            let Some(cur_id) = cur else {
                return validated_failed_rewind(
                    &req.target_node,
                    started,
                    format!("session not found: {}", req.session_id),
                );
            };
            if let Some(exp) = &req.expected_current_node {
                if &cur_id != exp {
                    return validated_failed_rewind(
                        &req.target_node,
                        started,
                        format!("rewind CAS mismatch: expected current_node={exp}, actual={cur_id}"),
                    );
                }
            }
            let Some(target_obj) = load_node_conn(&conn, &req.session_id, &req.target_node)? else {
                return validated_failed_rewind(
                    &req.target_node,
                    started,
                    format!("target_node not found: {}", req.target_node),
                );
            };
            let cur_obj = load_node_conn(&conn, &req.session_id, &cur_id)?;
            let cur_depth = cur_obj.as_ref().map(|n| n.depth).unwrap_or(0);
            let msgs_rewound = if req.restore_messages != Some(false) {
                cur_depth.saturating_sub(target_obj.depth)
            } else {
                0
            };
            let cur_tasks: String = conn
                .query_row(
                    "SELECT tasks_json FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                    params![&req.session_id, &cur_id],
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
            (cur_id, target_obj, msgs_rewound, tasks_rewound)
        };

        // Phase 1: If restoring files, execute journaled atomic CAS restore (auto-rolls back on error).
        let (files_restored, rollback_ref) = if req.restore_files {
            match cas.restore_snapshot_atomic(
                workspace_root,
                &target_node_obj.snapshot_ref,
                inject_file_fault_after,
            ) {
                Ok((cnt, rb)) => (cnt, Some(rb)),
                Err(e) => {
                    return validated_failed_rewind(
                        &req.target_node,
                        started,
                        format!("atomic CAS file rewind failed (rolled back): {e}"),
                    );
                }
            }
        } else {
            (0, None)
        };

        // Phase 2: Commit SQLite active branch/head/current_node atomically with CAS check!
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
            }
            tx.commit().map_err(sql_err)?;
            Ok(())
        })();

        if let Err(db_err) = db_res {
            // Roll back files if SQLite commit failed so disk + DB stay 100% consistent!
            if let Some(rb) = rollback_ref {
                let _ = cas.restore_snapshot_atomic(workspace_root, &rb, None);
            }
            return validated_failed_rewind(
                &req.target_node,
                started,
                format!("atomic rewind DB commit failed (files rolled back): {db_err}"),
            );
        }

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

fn validated_failed_rewind(
    target_node: &str,
    started: Instant,
    msg: String,
) -> io::Result<RewindReceipt> {
    let receipt = RewindReceipt {
        ok: false,
        target_node: target_node.to_owned(),
        files_restored: 0,
        messages_rewound: 0,
        tasks_rewound: 0,
        snapshot_ref: None,
        atomic: Some(true),
        elapsed_ms: Some(started.elapsed().as_millis() as u32),
        error: Some(if msg.trim().is_empty() {
            "rewind failed".into()
        } else {
            msg
        }),
    };
    validate_md::rewind_receipt(&receipt)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(receipt)
}

fn make_node_id(session_id: &str, tag: &str, depth: u32) -> String {
    let h = sha256_hex(format!("{session_id}:{tag}:{depth}").as_bytes());
    format!("n_{}", &h[..12])
}

fn insert_node_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    n: &DagNode,
    tasks_json: &str,
) -> io::Result<()> {
    tx.execute(
        "INSERT INTO dag_nodes (session_id, node_id, parent_id, branch_id, snapshot_ref, role, content, depth, created_at_ms, token_count, tasks_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            session_id,
            n.node_id,
            n.parent_id,
            n.branch_id,
            n.snapshot_ref,
            n.role,
            n.content,
            n.depth as i64,
            n.created_at_ms.unwrap_or_else(now_ms) as i64,
            n.token_count.map(|v| v as i64),
            tasks_json,
        ],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn row_to_node(r: &rusqlite::Row<'_>) -> rusqlite::Result<DagNode> {
    Ok(DagNode {
        node_id: r.get(0)?,
        parent_id: r.get(1)?,
        branch_id: r.get(2)?,
        snapshot_ref: r.get(3)?,
        role: r.get(4)?,
        content: r.get(5)?,
        depth: r.get::<_, i64>(6)? as u32,
        created_at_ms: Some(r.get::<_, i64>(7)? as u64),
        token_count: r.get::<_, Option<i64>>(8)?.map(|v| v as u32),
        children: None,
    })
}

fn load_root_node_tx(tx: &rusqlite::Transaction<'_>, session_id: &str) -> io::Result<Option<DagNode>> {
    tx.query_row(
        "SELECT node_id, parent_id, branch_id, snapshot_ref, role, content, depth, created_at_ms, token_count FROM dag_nodes WHERE session_id = ?1 AND depth = 0 LIMIT 1",
        [session_id],
        row_to_node,
    )
    .optional()
    .map_err(sql_err)
}

fn load_node_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    node_id: &str,
) -> io::Result<Option<DagNode>> {
    tx.query_row(
        "SELECT node_id, parent_id, branch_id, snapshot_ref, role, content, depth, created_at_ms, token_count FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
        params![session_id, node_id],
        row_to_node,
    )
    .optional()
    .map_err(sql_err)
}

fn load_node_conn(
    conn: &Connection,
    session_id: &str,
    node_id: &str,
) -> io::Result<Option<DagNode>> {
    conn.query_row(
        "SELECT node_id, parent_id, branch_id, snapshot_ref, role, content, depth, created_at_ms, token_count FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
        params![session_id, node_id],
        row_to_node,
    )
    .optional()
    .map_err(sql_err)
}

fn load_all_nodes(conn: &Connection, session_id: &str) -> io::Result<Vec<DagNode>> {
    let mut stmt = conn
        .prepare("SELECT node_id, parent_id, branch_id, snapshot_ref, role, content, depth, created_at_ms, token_count FROM dag_nodes WHERE session_id = ?1 ORDER BY depth ASC, created_at_ms ASC, node_id ASC")
        .map_err(sql_err)?;
    let rows = stmt.query_map([session_id], row_to_node).map_err(sql_err)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(sql_err)?);
    }
    Ok(out)
}

fn load_all_branches(conn: &Connection, session_id: &str) -> io::Result<Vec<BranchSpec>> {
    let mut stmt = conn
        .prepare("SELECT branch_id, from_node, name, created_at_ms, active FROM dag_branches WHERE session_id = ?1 ORDER BY created_at_ms ASC, branch_id ASC")
        .map_err(sql_err)?;
    let rows = stmt
        .query_map([session_id], |r| {
            Ok(BranchSpec {
                branch_id: r.get(0)?,
                from_node: r.get(1)?,
                name: r.get(2)?,
                created_at_ms: Some(r.get::<_, i64>(3)? as u64),
                active: Some(r.get::<_, i64>(4)? != 0),
            })
        })
        .map_err(sql_err)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(sql_err)?);
    }
    Ok(out)
}

fn render_tree(nodes: &[DagNode], current_node: &str) -> String {
    let mut children: BTreeMap<&str, Vec<&DagNode>> = BTreeMap::new();
    let mut roots = Vec::new();
    for n in nodes {
        if let Some(p) = n.parent_id.as_deref() {
            children.entry(p).or_default().push(n);
        } else {
            roots.push(n);
        }
    }
    let mut out = String::new();
    fn visit(
        n: &DagNode,
        prefix: &str,
        is_last: bool,
        current: &str,
        children: &BTreeMap<&str, Vec<&DagNode>>,
        out: &mut String,
    ) {
        let marker = if n.node_id == current { " *" } else { "" };
        let connector = if n.depth == 0 {
            ""
        } else if is_last {
            "└─ "
        } else {
            "├─ "
        };
        let snippet: String = n.content.chars().take(40).collect();
        out.push_str(&format!(
            "{prefix}{connector}{} [{}] ({}) {}{}\n",
            n.node_id, n.branch_id, n.role, snippet, marker
        ));
        if let Some(ch) = children.get(n.node_id.as_str()) {
            let next_prefix = if n.depth == 0 {
                prefix.to_owned()
            } else if is_last {
                format!("{prefix}   ")
            } else {
                format!("{prefix}│  ")
            };
            for (i, c) in ch.iter().enumerate() {
                visit(c, &next_prefix, i + 1 == ch.len(), current, children, out);
            }
        }
    }
    for (i, r) in roots.iter().enumerate() {
        visit(r, "", i + 1 == roots.len(), current_node, &children, &mut out);
    }
    out
}

fn sql_err(e: rusqlite::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Other, format!("sqlite error: {e}"))
}
