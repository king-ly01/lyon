use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use lyon_ai::KvCachePrefixGuard;
use lyon_codeintel::read_confined_file_bytes;
use lyon_contracts::memory_dag::{MemoryEntry, MemoryTier};
use lyon_contracts::msghub_reme::{RemeRecord, RemeScope};
use lyon_contracts::validate::{memory_dag_rules as validate_md, msghub_rules as validate_mh};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::cas::{now_ms, sha256_hex, workspace_id_for_root};

const MEMORY_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS memory_entries (
    entry_id TEXT PRIMARY KEY,
    tier TEXT NOT NULL,
    mem_key TEXT NOT NULL,
    content TEXT NOT NULL,
    node_id TEXT,
    project_id TEXT,
    session_id TEXT NOT NULL DEFAULT '',
    workspace_id TEXT NOT NULL DEFAULT '',
    updated_at_ms INTEGER NOT NULL,
    source_files_json TEXT NOT NULL DEFAULT '[]',
    source_hashes_json TEXT NOT NULL DEFAULT '{}',
    dirty INTEGER NOT NULL DEFAULT 0
);
"#;

/// Isolation scope for L0–L3 personal memory reads and writes.
#[derive(Debug, Clone, Default)]
pub struct MemoryScope {
    pub session_id: Option<String>,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
}

/// Local L0–L3 personal memory store (100% local SQLite, zero enterprise multi-tenant bloat).
/// Enforces session/workspace/project scoping, fail-closed dependency fingerprinting,
/// file-change staleness invalidation, and KV-Cache-preserving tail injection.
pub struct LocalMemoryStore {
    conn: Mutex<Connection>,
}

impl LocalMemoryStore {
    pub fn open(db_path: &Path) -> io::Result<Self> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(db_path).map_err(sql_err)?;
        conn.pragma_update(None, "journal_mode", "WAL").map_err(sql_err)?;
        conn.execute_batch(MEMORY_SCHEMA).map_err(sql_err)?;
        ensure_tiers_migrations(&conn);
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> io::Result<Self> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        conn.execute_batch(MEMORY_SCHEMA).map_err(sql_err)?;
        ensure_tiers_migrations(&conn);
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Upserts a contract-validated `MemoryEntry` with explicit session/workspace/project scoping.
    /// Fails closed if `source_files` is non-empty and `workspace_root` is missing or ANY
    /// referenced file cannot be read/fingerprinted.
    pub fn put_scoped(
        &self,
        entry: &MemoryEntry,
        scope: &MemoryScope,
        workspace_root: Option<&Path>,
        source_files: &[String],
    ) -> io::Result<()> {
        validate_md::memory_entry(entry)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        let mut hashes: BTreeMap<String, String> = BTreeMap::new();
        let mut derived_ws_id = scope.workspace_id.clone().unwrap_or_default();
        if let Some(ws) = workspace_root {
            if derived_ws_id.is_empty() {
                derived_ws_id = workspace_id_for_root(ws)?;
            }
        }

        if !source_files.is_empty() {
            let ws = workspace_root.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "source_files provided without workspace_root; refusing unverified memory entry",
                )
            })?;
            for rel in source_files {
                let (bytes, _) = read_confined_file_bytes(ws, rel, 2 * 1024 * 1024).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("cannot fingerprint memory dependency `{rel}`: {e}"),
                    )
                })?;
                hashes.insert(rel.clone(), sha256_hex(&bytes));
            }
        }

        let session_id = scope.session_id.as_deref().unwrap_or("");
        let project_id = entry
            .project_id
            .as_deref()
            .or(scope.project_id.as_deref());

        let files_json = serde_json::to_string(source_files)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let hashes_json = serde_json::to_string(&hashes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO memory_entries (entry_id, tier, mem_key, content, node_id, project_id, session_id, workspace_id, updated_at_ms, source_files_json, source_hashes_json, dirty) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0)",
            params![
                entry.entry_id,
                entry.tier.as_str(),
                entry.key,
                entry.content,
                entry.node_id,
                project_id,
                session_id,
                derived_ws_id,
                entry.updated_at_ms.unwrap_or_else(now_ms) as i64,
                files_json,
                hashes_json,
            ],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    pub fn put(
        &self,
        entry: &MemoryEntry,
        workspace_root: Option<&Path>,
        source_files: &[String],
    ) -> io::Result<()> {
        self.put_scoped(entry, &MemoryScope::default(), workspace_root, source_files)
    }

    /// Scans stored entries for `workspace_root` (matching `workspace_id` or unscoped) with
    /// `source_files` and marks any entry whose referenced file changed or disappeared as `dirty = 1`.
    pub fn invalidate_stale_for_workspace(&self, workspace_root: &Path) -> io::Result<Vec<String>> {
        let ws_id = workspace_id_for_root(workspace_root)?;
        let rows: Vec<(String, String, String)> = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let mut stmt = conn
                .prepare("SELECT entry_id, source_files_json, source_hashes_json FROM memory_entries WHERE dirty = 0 AND (workspace_id = ?1 OR workspace_id = '') AND (source_files_json != '[]' OR source_hashes_json != '{}')")
                .map_err(sql_err)?;
            let mapped = stmt
                .query_map([ws_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(sql_err)?;
            let mut out = Vec::new();
            for r in mapped {
                out.push(r.map_err(sql_err)?);
            }
            out
        };

        let mut invalidated = Vec::new();
        for (entry_id, files_json, hashes_json) in rows {
            let expected_files: Vec<String> =
                serde_json::from_str(&files_json).unwrap_or_default();
            let stored: BTreeMap<String, String> =
                serde_json::from_str(&hashes_json).unwrap_or_default();
            let mut stale = false;
            if !expected_files.is_empty() && stored.len() < expected_files.len() {
                stale = true;
            }
            if !stale {
                for (rel, old_sha) in &stored {
                    match read_confined_file_bytes(workspace_root, rel, 2 * 1024 * 1024) {
                        Ok((bytes, _)) => {
                            if sha256_hex(&bytes) != *old_sha {
                                stale = true;
                                break;
                            }
                        }
                        Err(_) => {
                            stale = true;
                            break;
                        }
                    }
                }
            }
            if stale {
                let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
                conn.execute(
                    "UPDATE memory_entries SET dirty = 1 WHERE entry_id = ?1",
                    [&entry_id],
                )
                .map_err(sql_err)?;
                invalidated.push(entry_id);
            }
        }
        Ok(invalidated)
    }

    /// Recalls entries filtered by `tier`, strict `scope` (`session_id` for L0/L1,
    /// `workspace_id`/`project_id` for L2, global for L3), optional substring `query`,
    /// `include_dirty`, and `limit`.
    pub fn recall_scoped(
        &self,
        tier: Option<MemoryTier>,
        scope: &MemoryScope,
        query: Option<&str>,
        include_dirty: bool,
        limit: usize,
    ) -> io::Result<Vec<(MemoryEntry, bool)>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare("SELECT entry_id, tier, mem_key, content, node_id, project_id, session_id, workspace_id, updated_at_ms, dirty FROM memory_entries ORDER BY updated_at_ms DESC, entry_id ASC")
            .map_err(sql_err)?;
        let q_lower = query.map(|q| q.trim().to_ascii_lowercase());
        let mut out = Vec::new();
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)? != 0,
                ))
            })
            .map_err(sql_err)?;

        for row in rows {
            let (entry_id, tier_s, key, content, node_id, project_id, row_sid, row_ws, updated_ms, dirty) =
                row.map_err(sql_err)?;
            if !include_dirty && dirty {
                continue;
            }
            let parsed_tier = match tier_s.as_str() {
                "L0_working" => MemoryTier::L0Working,
                "L1_session" => MemoryTier::L1Session,
                "L2_project" => MemoryTier::L2Project,
                "L3_user" => MemoryTier::L3User,
                _ => continue,
            };
            if let Some(req_tier) = tier {
                if parsed_tier != req_tier {
                    continue;
                }
            }

            // Enforce strict isolation per tier:
            match parsed_tier {
                MemoryTier::L0Working | MemoryTier::L1Session => {
                    if let Some(req_sid) = scope.session_id.as_deref() {
                        if !row_sid.is_empty() && row_sid != req_sid {
                            continue;
                        }
                    } else if !row_sid.is_empty() {
                        continue;
                    }
                    if let Some(req_ws) = scope.workspace_id.as_deref() {
                        if !row_ws.is_empty() && row_ws != req_ws {
                            continue;
                        }
                    } else if !row_ws.is_empty() {
                        continue;
                    }
                }
                MemoryTier::L2Project => {
                    if let Some(req_ws) = scope.workspace_id.as_deref() {
                        if !row_ws.is_empty() && row_ws != req_ws {
                            continue;
                        }
                    } else if scope.project_id.is_none() && !row_ws.is_empty() {
                        continue;
                    }
                    if let Some(req_proj) = scope.project_id.as_deref() {
                        if project_id.as_deref() != Some(req_proj) {
                            continue;
                        }
                    }
                }
                MemoryTier::L3User => {}
            }

            if let Some(ref ql) = q_lower {
                if !ql.is_empty()
                    && !key.to_ascii_lowercase().contains(ql)
                    && !content.to_ascii_lowercase().contains(ql)
                {
                    continue;
                }
            }

            out.push((
                MemoryEntry {
                    entry_id,
                    tier: parsed_tier,
                    key,
                    content,
                    node_id,
                    project_id,
                    embedding: None,
                    updated_at_ms: Some(updated_ms as u64),
                },
                dirty,
            ));
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    pub fn recall(
        &self,
        tier: Option<MemoryTier>,
        project_id: Option<&str>,
        query: Option<&str>,
        include_dirty: bool,
        limit: usize,
    ) -> io::Result<Vec<(MemoryEntry, bool)>> {
        let scope = MemoryScope {
            session_id: None,
            workspace_id: None,
            project_id: project_id.map(str::to_owned),
        };
        self.recall_scoped(tier, &scope, query, include_dirty, limit)
    }

    pub fn is_dirty(&self, entry_id: &str) -> io::Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let d: Option<i64> = conn
            .query_row(
                "SELECT dirty FROM memory_entries WHERE entry_id = ?1",
                [entry_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        Ok(d == Some(1))
    }

    /// Exports a personal-scope `RemeRecord` for an entry (validated via `msghub_rules::reme`).
    pub fn to_personal_reme_record(&self, entry_id: &str) -> io::Result<Option<RemeRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(String, String, i64, String, i64)> = conn
            .query_row(
                "SELECT entry_id, content, updated_at_ms, source_files_json, dirty FROM memory_entries WHERE entry_id = ?1",
                [entry_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(sql_err)?;
        let Some((id, content, updated_ms, files_json, dirty)) = row else {
            return Ok(None);
        };
        let mut files: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();
        if files.is_empty() {
            files.push("local:personal".into());
        }
        let rec = RemeRecord {
            record_id: id,
            scope: RemeScope::Personal,
            content,
            confidence: if dirty != 0 { 0.3 } else { 0.95 },
            dirty: dirty != 0,
            expires_at: None,
            source_files: files,
            owner_actor: Some("local_user".into()),
            tags: Some(vec!["personal".into()]),
            updated_at_ms: Some(updated_ms as u64),
        };
        validate_mh::reme(&rec)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(Some(rec))
    }

    /// Deletes a local memory entry (transparent user control over L3/L2/L1/L0).
    pub fn delete(&self, entry_id: &str) -> io::Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let n = conn
            .execute("DELETE FROM memory_entries WHERE entry_id = ?1", [entry_id])
            .map_err(sql_err)?;
        Ok(n > 0)
    }
}

/// Formats recalled L0–L3 memory entries as a tail-injected JSON message and verifies against
/// `KvCachePrefixGuard` that the frozen system+tools prefix hash is NEVER mutated.
pub fn inject_memory_tail_preserving_prefix(
    guard: &mut KvCachePrefixGuard,
    user_turn: Value,
    entries: &[MemoryEntry],
) -> io::Result<(Vec<Value>, String)> {
    let prefix_before = guard.prefix_hash().to_owned();
    let mut tail = vec![user_turn];
    if !entries.is_empty() {
        let mut body = String::from("[local_memory injection_position=tail]\n");
        for e in entries {
            body.push_str(&format!("- [{}] {}: {}\n", e.tier.as_str(), e.key, e.content));
        }
        tail.push(json!({ "role": "user", "content": body }));
    }
    let assembled = guard.assemble(&tail);
    let prefix_after = guard.prefix_hash().to_owned();
    if prefix_before != prefix_after {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "KV-cache prefix mutated during memory injection",
        ));
    }
    Ok((assembled, prefix_after))
}

fn ensure_tiers_migrations(conn: &Connection) {
    let _ = conn.execute(
        "ALTER TABLE memory_entries ADD COLUMN session_id TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE memory_entries ADD COLUMN workspace_id TEXT NOT NULL DEFAULT ''",
        [],
    );
}

fn sql_err(e: rusqlite::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Other, format!("sqlite error: {e}"))
}
