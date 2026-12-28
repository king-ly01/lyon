use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use lyon_contracts::memory_dag::{
    BranchSpec, CasFile, DagNode, MergeBranchRequest, RewindReceipt, RewindRequest,
};
use lyon_contracts::validate::memory_dag_rules as validate_md;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

use crate::cas::{now_ms, sha256_hex, workspace_id_for_root, CasStore, StoredManifest};

static REWIND_TX_SEQ: AtomicU64 = AtomicU64::new(1);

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
    raw_message_json TEXT,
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
    workspace_id TEXT NOT NULL DEFAULT '',
    active_branch TEXT NOT NULL,
    current_node TEXT NOT NULL,
    active_tasks_json TEXT NOT NULL DEFAULT '[]',
    migrated_from_legacy INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS dag_rewind_commits (
    tx_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    target_node TEXT NOT NULL,
    committed_at_ms INTEGER NOT NULL
);
"#;

/// Local SQLite DAG Session Tree supporting lossless migration of legacy linear sessions,
/// `/tree`, `/branch`, 3-way `/merge-branch`, and two-phase atomic CAS `/rewind`.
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
        ensure_schema_migrations(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Opens an existing `dag.db` in strict SQLite read-only mode (zero writes, fails if missing).
    pub fn open_read_only(db_path: &Path) -> io::Result<Self> {
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql_err)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> io::Result<Self> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        conn.execute_batch(DAG_SCHEMA).map_err(sql_err)?;
        ensure_schema_migrations(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Returns whether a rewind `tx_id` durably committed in SQLite.
    pub fn is_rewind_tx_committed(&self, tx_id: &str) -> io::Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let exists: i64 = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM dag_rewind_commits WHERE tx_id = ?1)",
                [tx_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        Ok(exists != 0)
    }

    /// Initializes a new DAG session bound to `workspace_id`, with canonical `root` node
    /// (`depth=0, parent_id=None`) and `b_main` branch. Fails closed if the session already
    /// exists under a DIFFERENT non-empty `workspace_id`.
    pub fn ensure_session_for_workspace(
        &self,
        session_id: &str,
        workspace_id: &str,
        root_snapshot_ref: &str,
    ) -> io::Result<DagNode> {
        if workspace_id.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace_id must be non-empty",
            ));
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        if let Some(existing) = load_root_node_tx(&tx, session_id)? {
            let bound_ws: String = tx
                .query_row(
                    "SELECT workspace_id FROM dag_session_state WHERE session_id = ?1",
                    [session_id],
                    |r| r.get(0),
                )
                .map_err(sql_err)?;
            if bound_ws.trim().is_empty() || bound_ws != workspace_id {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cross-workspace session access refused: session {session_id} bound to {:?}, requested {:?}",
                        bound_ws, workspace_id
                    ),
                ));
            }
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

        insert_node_tx(&tx, session_id, &root, "[]", None)?;
        tx.execute(
            "INSERT INTO dag_branches (session_id, branch_id, from_node, head_node, name, created_at_ms, active) VALUES (?1, 'b_main', ?2, ?2, 'main', ?3, 1)",
            params![session_id, root_id, ts as i64],
        )
        .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO dag_session_state (session_id, workspace_id, active_branch, current_node, active_tasks_json, migrated_from_legacy) VALUES (?1, ?2, 'b_main', ?3, '[]', 0)",
            params![session_id, workspace_id, root_id],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(root)
    }

    pub fn ensure_session(&self, session_id: &str, root_snapshot_ref: &str) -> io::Result<DagNode> {
        let synthetic_ws = sha256_hex(format!("inmem:{session_id}").as_bytes())[..16].to_owned();
        self.ensure_session_for_workspace(session_id, &synthetic_ws, root_snapshot_ref)
    }

    /// Losslessly migrates a legacy linear `lyon-rust` SQLite session (`sessions` + `messages`)
    /// into the DAG Session Tree without altering or dropping any legacy rows, preserving
    /// 100% of raw message JSON (including `tool_calls`, `tool_call_id`, structured content).
    pub fn migrate_legacy_linear_session(
        &self,
        session_id: &str,
        initial_snapshot_ref: &str,
    ) -> io::Result<usize> {
        self.migrate_legacy_linear_session_for_workspace(session_id, None, initial_snapshot_ref)
    }

    pub fn migrate_legacy_linear_session_for_workspace(
        &self,
        session_id: &str,
        explicit_workspace_id: Option<&str>,
        initial_snapshot_ref: &str,
    ) -> io::Result<usize> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;

        let has_messages: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='messages'",
                [],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let has_sessions: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sessions'",
                [],
                |r| r.get(0),
            )
            .map_err(sql_err)?;

        // Derive & validate expected workspace_id AND check existing session ownership BEFORE ANY early return (even has_messages == 0)!
        let derived_ws: Option<String> = if let Some(w) = explicit_workspace_id {
            if w.trim().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "explicit workspace_id must be non-empty",
                ));
            }
            Some(w.to_owned())
        } else if has_sessions > 0 {
            let cwd_opt: Option<String> = tx
                .query_row(
                    "SELECT cwd FROM sessions WHERE id = ?1",
                    [session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            match cwd_opt {
                Some(cwd_s) if !cwd_s.trim().is_empty() => {
                    Some(workspace_id_for_root(Path::new(&cwd_s))?)
                }
                _ => None,
            }
        } else {
            None
        };

        let existing_state: Option<(String, i64)> = tx
            .query_row(
                "SELECT workspace_id, migrated_from_legacy FROM dag_session_state WHERE session_id = ?1",
                [session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err)?;
        if let Some((bound_ws, already)) = existing_state {
            let expected_ws = derived_ws.as_deref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cannot verify workspace ownership for existing session {session_id}"
                    ),
                )
            })?;
            if bound_ws.trim().is_empty() || bound_ws != expected_ws {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cross-workspace migration refused: session {session_id} bound to {:?}, requested {:?}",
                        bound_ws, expected_ws
                    ),
                ));
            }
            if already == 1 {
                let existing_count: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM dag_nodes WHERE session_id = ?1 AND parent_id IS NOT NULL",
                        [session_id],
                        |r| r.get(0),
                    )
                    .map_err(sql_err)?;
                tx.commit().map_err(sql_err)?;
                return Ok(existing_count as usize);
            }
        }

        if has_messages == 0 {
            tx.commit().map_err(sql_err)?;
            return Ok(0);
        }

        let derived_ws = derived_ws.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot migrate legacy session without verifiable workspace_id or sessions.cwd",
            )
        })?;

        let rows: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare("SELECT seq, data FROM messages WHERE session_id = ?1 ORDER BY seq ASC")
                .map_err(sql_err)?;
            let mapped = stmt
                .query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(sql_err)?;
            let mut out = Vec::new();
            for item in mapped {
                out.push(item.map_err(sql_err)?);
            }
            out
        };

        let root_id = if let Some(r) = load_root_node_tx(&tx, session_id)? {
            // Re-verify existing session state exists and matches `derived_ws`
            let bound_ws: String = tx
                .query_row(
                    "SELECT workspace_id FROM dag_session_state WHERE session_id = ?1",
                    [session_id],
                    |r| r.get(0),
                )
                .map_err(sql_err)?;
            if bound_ws.trim().is_empty() || bound_ws != derived_ws {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cross-workspace root mismatch: session {session_id} bound to {:?}, requested {:?}",
                        bound_ws, derived_ws
                    ),
                ));
            }
            r.node_id
        } else {
            let rid = make_node_id(session_id, "root", 0);
            let ts = now_ms();
            let root = DagNode {
                node_id: rid.clone(),
                parent_id: None,
                branch_id: "b_main".into(),
                snapshot_ref: initial_snapshot_ref.to_owned(),
                role: "root".into(),
                content: "migrated legacy root".into(),
                depth: 0,
                created_at_ms: Some(ts),
                token_count: Some(0),
                children: None,
            };
            validate_md::dag_node(&root)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            insert_node_tx(&tx, session_id, &root, "[]", None)?;
            tx.execute(
                "INSERT INTO dag_branches (session_id, branch_id, from_node, head_node, name, created_at_ms, active) VALUES (?1, 'b_main', ?2, ?2, 'main', ?3, 1)",
                params![session_id, rid, ts as i64],
            )
            .map_err(sql_err)?;
            tx.execute(
                "INSERT INTO dag_session_state (session_id, workspace_id, active_branch, current_node, active_tasks_json, migrated_from_legacy) VALUES (?1, ?2, 'b_main', ?3, '[]', 1)",
                params![session_id, derived_ws, rid],
            )
            .map_err(sql_err)?;
            rid
        };

        let mut parent_id = root_id;
        let mut depth = 0u32;
        let mut migrated = 0usize;
        let mut latest_tasks = "[]".to_owned();

        for (seq, raw_json) in &rows {
            let parsed: Value = serde_json::from_str(raw_json).unwrap_or_else(|_| json!({}));
            let role = normalize_dag_role(parsed.get("role").and_then(|v| v.as_str()).unwrap_or("user"));
            let content = summarize_message_content(&parsed, raw_json);
            if let Some(tasks_val) = extract_tasks_from_message(&parsed) {
                if let Ok(s) = serde_json::to_string(&tasks_val) {
                    latest_tasks = s;
                }
            }
            depth += 1;
            let nid = make_node_id(session_id, &format!("legacy_{seq}"), depth);
            let node = DagNode {
                node_id: nid.clone(),
                parent_id: Some(parent_id.clone()),
                branch_id: "b_main".into(),
                snapshot_ref: initial_snapshot_ref.to_owned(),
                role: role.to_owned(),
                content,
                depth,
                created_at_ms: Some(now_ms()),
                token_count: None,
                children: None,
            };
            validate_md::dag_node(&node)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            insert_node_tx(&tx, session_id, &node, &latest_tasks, Some(raw_json.as_str()))?;
            parent_id = nid;
            migrated += 1;
        }

        tx.execute(
            "UPDATE dag_branches SET head_node = ?2 WHERE session_id = ?1 AND branch_id = 'b_main'",
            params![session_id, parent_id],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE dag_session_state SET current_node = ?2, active_tasks_json = ?3, migrated_from_legacy = 1 WHERE session_id = ?1",
            params![session_id, parent_id, latest_tasks],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(migrated)
    }

    /// Synchronizes an external linear message list (e.g., from `chat.store` `sessions.db`)
    /// into the active DAG branch without losing raw JSON fields (`tool_calls`, etc.) or tasks.
    /// Appends only messages beyond the current lineage count.
    pub fn sync_external_messages(
        &self,
        session_id: &str,
        workspace_id: &str,
        snapshot_ref: &str,
        messages: &[Value],
        tasks_json: Option<&str>,
    ) -> io::Result<usize> {
        let _ = self.ensure_session_for_workspace(session_id, workspace_id, snapshot_ref)?;
        let existing_lineage = self.active_lineage_raw_messages(session_id)?;
        let common_prefix = existing_lineage
            .iter()
            .zip(messages.iter())
            .take_while(|(a, b)| a == b)
            .count();
        if common_prefix == existing_lineage.len() && messages.len() == existing_lineage.len() {
            // Even when messages are identical, keep active_tasks_json synced if provided
            if let Some(tj) = tasks_json {
                let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
                let _ = conn.execute(
                    "UPDATE dag_session_state SET active_tasks_json = ?2 WHERE session_id = ?1",
                    params![session_id, tj],
                );
            }
            return Ok(0);
        }
        if common_prefix < existing_lineage.len() {
            // External linear store diverged from active DAG prefix (e.g. edited or truncated):
            // find the matching ancestor node at `common_prefix` and branch/append cleanly from it!
            let lineage_nodes = self.active_lineage(session_id)?;
            let anchor_node = lineage_nodes
                .get(common_prefix)
                .map(|n| n.node_id.clone());
            if let Some(anchor) = anchor_node {
                // Pure-prefix truncation (messages[common_prefix..] is empty): move active branch head
                // & current_node directly back to `anchor` and sync active_tasks_json atomically!
                if messages.len() == common_prefix {
                    let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(sql_err)?;
                    let active_branch: String = tx
                        .query_row(
                            "SELECT active_branch FROM dag_session_state WHERE session_id = ?1",
                            [session_id],
                            |r| r.get(0),
                        )
                        .map_err(sql_err)?;
                    let anchor_tasks: String = if let Some(tj) = tasks_json {
                        tj.to_owned()
                    } else {
                        tx.query_row(
                            "SELECT tasks_json FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                            params![session_id, &anchor],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(sql_err)?
                        .unwrap_or_else(|| "[]".into())
                    };
                    tx.execute(
                        "UPDATE dag_branches SET head_node = ?3 WHERE session_id = ?1 AND branch_id = ?2",
                        params![session_id, active_branch, &anchor],
                    )
                    .map_err(sql_err)?;
                    tx.execute(
                        "UPDATE dag_session_state SET current_node = ?2, active_tasks_json = ?3 WHERE session_id = ?1",
                        params![session_id, &anchor, anchor_tasks],
                    )
                    .map_err(sql_err)?;
                    tx.commit().map_err(sql_err)?;
                    return Ok(0);
                }
                let mut appended = 0usize;
                let mut parent = Some(anchor);
                let mut running_tasks = tasks_json.map(str::to_owned).unwrap_or_else(|| "[]".into());
                for msg in &messages[common_prefix..] {
                    let raw_str = serde_json::to_string(msg)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    let role = normalize_dag_role(
                        msg.get("role").and_then(|v| v.as_str()).unwrap_or("user"),
                    );
                    let content = summarize_message_content(msg, &raw_str);
                    if let Some(t) = extract_tasks_from_message(msg) {
                        if let Ok(ts) = serde_json::to_string(&t) {
                            running_tasks = ts;
                        }
                    }
                    let node = self.append_node_with_raw(
                        session_id,
                        parent.as_deref(),
                        role,
                        &content,
                        snapshot_ref,
                        None,
                        Some(&running_tasks),
                        Some(&raw_str),
                    )?;
                    parent = Some(node.node_id);
                    appended += 1;
                }
                return Ok(appended);
            }
        }
        let mut appended = 0usize;
        let mut running_tasks = tasks_json
            .map(str::to_owned)
            .unwrap_or_else(|| self.active_tasks_json(session_id).unwrap_or_else(|_| "[]".into()));
        for msg in &messages[common_prefix..] {
            let raw_str = serde_json::to_string(msg)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let role = normalize_dag_role(msg.get("role").and_then(|v| v.as_str()).unwrap_or("user"));
            let content = summarize_message_content(msg, &raw_str);
            if let Some(t) = extract_tasks_from_message(msg) {
                if let Ok(s) = serde_json::to_string(&t) {
                    running_tasks = s;
                }
            }
            let _ = self.append_node_with_raw(
                session_id,
                None,
                role,
                &content,
                snapshot_ref,
                None,
                Some(&running_tasks),
                Some(&raw_str),
            )?;
            appended += 1;
        }
        Ok(appended)
    }

    /// Appends a new turn node under the active branch (or explicit `parent_id`),
    /// returning the contract-validated `DagNode`.
    pub fn append_node(
        &self,
        session_id: &str,
        parent_id: Option<&str>,
        role: &str,
        content: &str,
        snapshot_ref: &str,
        token_count: Option<u32>,
        tasks_json: Option<&str>,
    ) -> io::Result<DagNode> {
        let raw_default = json!({"role": role, "content": content}).to_string();
        self.append_node_with_raw(
            session_id,
            parent_id,
            role,
            content,
            snapshot_ref,
            token_count,
            tasks_json,
            Some(&raw_default),
        )
    }

    pub fn append_node_with_raw(
        &self,
        session_id: &str,
        parent_id: Option<&str>,
        role: &str,
        content: &str,
        snapshot_ref: &str,
        token_count: Option<u32>,
        tasks_json: Option<&str>,
        raw_message_json: Option<&str>,
    ) -> io::Result<DagNode> {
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

        let pid = parent_id.unwrap_or(&current_node).to_owned();
        let parent_depth: u32 = tx
            .query_row(
                "SELECT depth FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![session_id, pid],
                |r| r.get::<_, i64>(0).map(|d| d as u32),
            )
            .map_err(sql_err)?;

        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM dag_nodes WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;

        let depth = parent_depth + 1;
        let nid = make_node_id(session_id, &format!("{active_branch}_{count}"), depth);
        let ts = now_ms();
        let node = DagNode {
            node_id: nid.clone(),
            parent_id: Some(pid),
            branch_id: active_branch.clone(),
            snapshot_ref: snapshot_ref.to_owned(),
            role: role.to_owned(),
            content: content.to_owned(),
            depth,
            created_at_ms: Some(ts),
            token_count,
            children: None,
        };
        validate_md::dag_node(&node)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        let tj = tasks_json.unwrap_or("[]");
        insert_node_tx(&tx, session_id, &node, tj, raw_message_json)?;
        tx.execute(
            "UPDATE dag_branches SET head_node = ?3 WHERE session_id = ?1 AND branch_id = ?2",
            params![session_id, active_branch, nid],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE dag_session_state SET current_node = ?2, active_tasks_json = ?3 WHERE session_id = ?1",
            params![session_id, nid, tj],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(node)
    }

    /// Returns the authoritative `head_node` recorded in `dag_branches` for `(session_id, branch_id)`.
    pub fn branch_head(&self, session_id: &str, branch_id: &str) -> io::Result<String> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT head_node FROM dag_branches WHERE session_id = ?1 AND branch_id = ?2",
            params![session_id, branch_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("branch {branch_id} not found in session {session_id}"),
            )
        })
    }

    /// Returns the active session's current `active_tasks_json`.
    pub fn active_tasks_json(&self, session_id: &str) -> io::Result<String> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT active_tasks_json FROM dag_session_state WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .map_err(sql_err)
    }

    /// Returns all `DagNode`s along the active root..=current_node lineage (oldest first).
    pub fn active_lineage(&self, session_id: &str) -> io::Result<Vec<DagNode>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let current_node: String = conn
            .query_row(
                "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let mut rev = Vec::new();
        let mut cur = Some(current_node);
        while let Some(id) = cur {
            let Some(node) = load_node_conn(&conn, session_id, &id)? else {
                break;
            };
            cur = node.parent_id.clone();
            rev.push(node);
        }
        rev.reverse();
        Ok(rev)
    }

    /// Returns the full raw JSON messages along the root..=current_node lineage (excluding root).
    pub fn active_lineage_raw_messages(&self, session_id: &str) -> io::Result<Vec<Value>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let current_node: String = conn
            .query_row(
                "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        load_lineage_raw_messages_conn(&conn, session_id, &current_node)
    }

    /// Creates a new branch at `from_node` (default: current active node) and switches to it.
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

        let current: String = tx
            .query_row(
                "SELECT current_node FROM dag_session_state WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let anchor = from_node.unwrap_or(&current).to_owned();

        let anchor_tasks: String = tx
            .query_row(
                "SELECT tasks_json FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![session_id, anchor],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("branch anchor node {anchor} not found"),
                )
            })?;

        let slug: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(24)
            .collect::<String>()
            .to_ascii_lowercase();
        let slug = if slug.len() >= 2 { slug } else { format!("br{slug}1") };
        let branch_id = format!("b_{slug}");

        let exists: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM dag_branches WHERE session_id = ?1 AND branch_id = ?2",
                params![session_id, branch_id],
                |r| r.get(0),
            )
            .map_err(sql_err)?;
        let branch_id = if exists > 0 {
            let suffix = (now_ms() % 9000 + 1000).to_string();
            let base = &slug[..slug.len().min(20)];
            format!("b_{base}{suffix}")
        } else {
            branch_id
        };

        let ts = now_ms();
        let spec = BranchSpec {
            branch_id: branch_id.clone(),
            from_node: anchor.clone(),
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
            params![session_id, branch_id, anchor, name, ts as i64],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE dag_session_state SET active_branch = ?2, current_node = ?3, active_tasks_json = ?4 WHERE session_id = ?1",
            params![session_id, branch_id, anchor, anchor_tasks],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(spec)
    }

    /// Switches active branch to `branch_id`, updating `current_node` to that branch's `head_node`.
    pub fn switch_branch(&self, session_id: &str, branch_id: &str) -> io::Result<String> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let head: String = tx
            .query_row(
                "SELECT head_node FROM dag_branches WHERE session_id = ?1 AND branch_id = ?2",
                params![session_id, branch_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("branch {branch_id} not found"),
                )
            })?;
        let tasks: String = tx
            .query_row(
                "SELECT tasks_json FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![session_id, head],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or_else(|| "[]".into());
        tx.execute(
            "UPDATE dag_branches SET active = CASE WHEN branch_id = ?2 THEN 1 ELSE 0 END WHERE session_id = ?1",
            params![session_id, branch_id],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE dag_session_state SET active_branch = ?2, current_node = ?3, active_tasks_json = ?4 WHERE session_id = ?1",
            params![session_id, branch_id, head, tasks],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(head)
    }

    /// Merges `req.source_branch_id` into the active branch with real 3-way file-level CAS merge
    /// for `"union"`/`"replay"` (failing closed on true 3-way file conflicts!), verifying
    /// authoritative `dag_branches.head_node` for BOTH source and target + `expected_snapshot_ref`
    /// in one `IMMEDIATE` transaction under the per-workspace exclusive lock.
    pub fn merge_branch_with_cas(
        &self,
        session_id: &str,
        req: &MergeBranchRequest,
        cas: &CasStore,
        workspace_root: &Path,
    ) -> io::Result<DagNode> {
        let canon_ws = cas.ensure_outside_workspace(workspace_root)?;
        let lock = cas.lock_workspace(&canon_ws)?;
        self.merge_branch_with_cas_locked(&lock, session_id, req, cas, &canon_ws)
    }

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

        if let Some(expected_ref) = req.expected_snapshot_ref.as_deref() {
            if target.snapshot_ref != expected_ref {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "merge CAS snapshot_ref mismatch: expected {expected_ref} != target head {}",
                        target.snapshot_ref
                    ),
                ));
            }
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
        if let Some(expected_ref) = req.expected_snapshot_ref.as_deref() {
            if target.snapshot_ref != expected_ref {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "merge CAS snapshot_ref mismatch: expected {expected_ref} != {}",
                        target.snapshot_ref
                    ),
                ));
            }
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
            if let Some(expected) = req.expected_current_node.as_deref() {
                if cur_id != expected {
                    return validated_failed_rewind(
                        &req.target_node,
                        started,
                        format!(
                            "CAS current_node mismatch: expected {expected} != actual {cur_id}"
                        ),
                    );
                }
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
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "injected SQLite commit failure before tx.commit()",
                ));
            }
            tx.commit().map_err(sql_err)?;
            Ok(())
        })();

        if let Err(db_err) = db_res {
            if let Some(prepared) = prepared_opt {
                if let Err(rb_err) = prepared.abort_and_rollback() {
                    return validated_failed_rewind(
                        &req.target_node,
                        started,
                        format!(
                            "atomic rewind DB commit failed ({db_err}) AND file rollback failed ({rb_err}); journal retained"
                        ),
                    );
                }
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
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileEntryState {
    deleted: bool,
    sha256: String,
    size_bytes: u64,
    mode: u32,
}

fn manifest_state_map(m: &StoredManifest) -> BTreeMap<String, FileEntryState> {
    let mut map = BTreeMap::new();
    for f in &m.snapshot.files {
        let deleted = f.deleted.unwrap_or(false);
        let mode = if deleted {
            0
        } else {
            m.file_modes.get(&f.path).copied().unwrap_or(0o644)
        };
        map.insert(
            f.path.clone(),
            FileEntryState {
                deleted,
                sha256: if deleted { String::new() } else { f.sha256.clone() },
                size_bytes: if deleted { 0 } else { f.size },
                mode,
            },
        );
    }
    map
}

/// Real 3-way file-level merge over `(base, ours, theirs)`.
/// Fails closed with `io::ErrorKind::AlreadyExists` on any true conflict where BOTH branches
/// diverged from `base` differently (content, deletion, or file mode).
fn three_way_merge_manifests(
    base: &StoredManifest,
    ours: &StoredManifest,
    theirs: &StoredManifest,
) -> io::Result<(Vec<CasFile>, BTreeMap<String, u32>)> {
    let base_map = manifest_state_map(base);
    let ours_map = manifest_state_map(ours);
    let theirs_map = manifest_state_map(theirs);

    let mut all_paths: BTreeSet<String> = BTreeSet::new();
    for k in base_map.keys() {
        all_paths.insert(k.clone());
    }
    for k in ours_map.keys() {
        all_paths.insert(k.clone());
    }
    for k in theirs_map.keys() {
        all_paths.insert(k.clone());
    }

    let mut merged_files = Vec::new();
    let mut merged_modes = BTreeMap::new();

    for path in all_paths {
        let b = base_map.get(&path);
        let o = ours_map.get(&path);
        let t = theirs_map.get(&path);

        let chosen = if o == t {
            o
        } else if o == b {
            t
        } else if t == b {
            o
        } else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("3-way merge conflict on file `{path}` (both branches modified it differently)"),
            ));
        };

        if let Some(st) = chosen {
            if !st.deleted {
                merged_modes.insert(path.clone(), st.mode);
                merged_files.push(CasFile {
                    path,
                    sha256: st.sha256.clone(),
                    size: st.size_bytes,
                    deleted: Some(false),
                });
            }
        }
    }

    Ok((merged_files, merged_modes))
}

fn find_lca_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    node_a: &str,
    node_b: &str,
) -> io::Result<String> {
    let mut ancestors_a: HashSet<String> = HashSet::new();
    let mut cur = Some(node_a.to_owned());
    while let Some(id) = cur {
        ancestors_a.insert(id.clone());
        cur = tx
            .query_row(
                "SELECT parent_id FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![session_id, id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(sql_err)?
            .flatten();
    }
    let mut cur = Some(node_b.to_owned());
    while let Some(id) = cur {
        if ancestors_a.contains(&id) {
            return Ok(id);
        }
        cur = tx
            .query_row(
                "SELECT parent_id FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![session_id, id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(sql_err)?
            .flatten();
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no common ancestor between {node_a} and {node_b}"),
    ))
}

fn load_lineage_raw_messages_conn(
    conn: &Connection,
    session_id: &str,
    leaf_node_id: &str,
) -> io::Result<Vec<Value>> {
    let mut rev: Vec<Value> = Vec::new();
    let mut cur = Some(leaf_node_id.to_owned());
    while let Some(id) = cur {
        let row: Option<(Option<String>, String, String, Option<String>)> = conn
            .query_row(
                "SELECT parent_id, role, content, raw_message_json FROM dag_nodes WHERE session_id = ?1 AND node_id = ?2",
                params![session_id, id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(sql_err)?;
        let Some((parent_id, role, content, raw_opt)) = row else {
            break;
        };
        if parent_id.is_some() && role != "root" {
            let val = match raw_opt {
                Some(raw) => serde_json::from_str(&raw)
                    .unwrap_or_else(|_| json!({"role": role, "content": content})),
                None => json!({"role": role, "content": content}),
            };
            rev.push(val);
        }
        cur = parent_id;
    }
    rev.reverse();
    Ok(rev)
}

fn ensure_schema_migrations(conn: &Connection) -> io::Result<()> {
    let _ = conn.execute("ALTER TABLE dag_nodes ADD COLUMN raw_message_json TEXT", []);
    let _ = conn.execute(
        "ALTER TABLE dag_session_state ADD COLUMN workspace_id TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE dag_session_state ADD COLUMN active_tasks_json TEXT NOT NULL DEFAULT '[]'",
        [],
    );
    Ok(())
}

fn normalize_dag_role(role: &str) -> &'static str {
    match role {
        "user" => "user",
        "assistant" => "assistant",
        "tool" => "tool",
        "system" => "system",
        _ => "user",
    }
}

fn summarize_message_content(parsed: &Value, fallback_raw: &str) -> String {
    if let Some(s) = parsed.get("content").and_then(|v| v.as_str()) {
        if !s.is_empty() {
            return s.to_owned();
        }
    }
    if let Some(arr) = parsed.get("content").and_then(|v| v.as_array()) {
        let joined: String = arr
            .iter()
            .filter_map(|v| v.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.is_empty() {
            return joined;
        }
    }
    if let Some(calls) = parsed.get("tool_calls").and_then(|v| v.as_array()) {
        if !calls.is_empty() {
            let names: Vec<&str> = calls
                .iter()
                .filter_map(|c| c.pointer("/function/name").and_then(|v| v.as_str()))
                .collect();
            if !names.is_empty() {
                return format!("[tool_calls: {}]", names.join(", "));
            }
        }
    }
    fallback_raw.to_owned()
}

fn extract_tasks_from_message(parsed: &Value) -> Option<Value> {
    let calls = parsed.get("tool_calls")?.as_array()?;
    for c in calls {
        if c.pointer("/function/name").and_then(|v| v.as_str()) == Some("update_tasks") {
            if let Some(args_s) = c.pointer("/function/arguments").and_then(|v| v.as_str()) {
                if let Ok(args_v) = serde_json::from_str::<Value>(args_s) {
                    if let Some(tasks) = args_v.get("tasks") {
                        return Some(tasks.clone());
                    }
                }
            }
        }
    }
    None
}

fn validated_failed_rewind(
    target_node: &str,
    started: Instant,
    error: String,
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
        error: Some(error),
    };
    validate_md::rewind_receipt(&receipt)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(receipt)
}

fn render_tree_rec(
    node: &DagNode,
    by_id: &BTreeMap<&str, &DagNode>,
    current_node: &str,
    prefix: &str,
    is_last: bool,
    out: &mut String,
) {
    let marker = if node.node_id == current_node { " *" } else { "" };
    let connector = if node.parent_id.is_none() {
        ""
    } else if is_last {
        "└── "
    } else {
        "├── "
    };
    let preview: String = node
        .content
        .chars()
        .take(40)
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    out.push_str(&format!(
        "{prefix}{connector}{} [{}] ({}) {}{}\n",
        node.node_id, node.branch_id, node.role, preview, marker
    ));
    if let Some(children) = &node.children {
        let next_prefix = if node.parent_id.is_none() {
            String::new()
        } else if is_last {
            format!("{prefix}    ")
        } else {
            format!("{prefix}│   ")
        };
        for (idx, cid) in children.iter().enumerate() {
            if let Some(child) = by_id.get(cid.as_str()) {
                render_tree_rec(
                    child,
                    by_id,
                    current_node,
                    &next_prefix,
                    idx + 1 == children.len(),
                    out,
                );
            }
        }
    }
}

fn make_node_id(session_id: &str, salt: &str, depth: u32) -> String {
    let h = sha256_hex(format!("{session_id}:{salt}:{depth}").as_bytes());
    format!("n_{}", &h[..10])
}

fn insert_node_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    node: &DagNode,
    tasks_json: &str,
    raw_message_json: Option<&str>,
) -> io::Result<()> {
    tx.execute(
        "INSERT INTO dag_nodes (session_id, node_id, parent_id, branch_id, snapshot_ref, role, content, depth, created_at_ms, token_count, tasks_json, raw_message_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            session_id,
            node.node_id,
            node.parent_id,
            node.branch_id,
            node.snapshot_ref,
            node.role,
            node.content,
            node.depth as i64,
            node.created_at_ms.unwrap_or_else(now_ms) as i64,
            node.token_count.map(|t| t as i64),
            tasks_json,
            raw_message_json,
        ],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn load_root_node_tx(tx: &rusqlite::Transaction<'_>, session_id: &str) -> io::Result<Option<DagNode>> {
    tx.query_row(
        "SELECT node_id, parent_id, branch_id, snapshot_ref, role, content, depth, created_at_ms, token_count FROM dag_nodes WHERE session_id = ?1 AND parent_id IS NULL LIMIT 1",
        [session_id],
        |r| {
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
        },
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
        |r| {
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
        },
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
        |r| {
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
        },
    )
    .optional()
    .map_err(sql_err)
}

fn sql_err(e: rusqlite::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Other, format!("sqlite error: {e}"))
}
