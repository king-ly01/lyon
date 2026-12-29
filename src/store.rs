use crate::{
    Result,
    platform::{Dir, Refusal, refusal},
    progress::ToolStatus,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) mod outputs;
pub(crate) use outputs::redact_output;

const APPLICATION_ID: i64 = 0x4c594f4e;
/// Marks a staging database while first-open initialization is still building it. Only
/// a leftover carrying this id is an orphan recovery may delete; a finished Lyon store
/// (even one named `.lyon-init-*`) carries `APPLICATION_ID` and is never touched.
const STAGING_APPLICATION_ID: i64 = 0x4c595354;
/// The pinned session ids, a JSON array kept next to the store file.
const PINNED: &str = "pinned.json";
const PINNED_LIMIT: usize = 64 * 1024;

#[derive(Clone)]
pub struct Revision {
    pub count: usize,
    updated: i64,
    journal: Arc<std::sync::OnceLock<std::fs::File>>,
}

// A permit follows each record through commit even if its caller is cancelled.
const MAX_COMPLETIONS: usize = 256;
struct Completion {
    _permit: tokio::sync::OwnedSemaphorePermit,
    row: i64,
    status: &'static str,
    bytes: usize,
    _journal: Arc<std::sync::OnceLock<std::fs::File>>,
    done: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
}

const BUDGET: &str = "CREATE TABLE IF NOT EXISTS turn_budget (session_id TEXT PRIMARY KEY REFERENCES sessions(id), version INTEGER NOT NULL, state TEXT NOT NULL, requests INTEGER NOT NULL, tokens INTEGER NOT NULL, in_flight INTEGER NOT NULL, request_limit INTEGER NOT NULL, token_limit INTEGER NOT NULL, updated INTEGER NOT NULL)";
const WAL: &str = "CREATE TABLE IF NOT EXISTS tool_wal (session_id TEXT NOT NULL REFERENCES sessions(id), call_id TEXT NOT NULL, tool_name TEXT NOT NULL, args_summary TEXT NOT NULL, status TEXT NOT NULL, result_summary TEXT NOT NULL, PRIMARY KEY(session_id, call_id))";

fn lock_name(id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(".lyon-tool-{:x}.lock", Sha256::digest(id))
}

fn pending(db: &Connection, id: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tool_wal WHERE session_id=?1)",
        [id],
        |r| r.get(0),
    )
}

fn recover(db: &mut Connection, dir: &Dir, id: &str, cwd: &str) -> Result<()> {
    if !pending(db, id)? {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_session(&tx, id, cwd)?;
    if !pending(&tx, id)? {
        return Ok(());
    }
    let name = lock_name(id);
    let lock = dir.open_file(&name)?;
    if let Some((file, _)) = &lock {
        match file.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    let calls = tx.prepare("SELECT tool_name || ': ' || status || ' (' || trim(args_summary || ' ' || result_summary) || ')' FROM tool_wal WHERE session_id=?1 ORDER BY rowid")?
        .query_map([id], |r| r.get::<_,String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?.join("; ");
    let content = crate::t!(
        "上次回合意外中断。请核对实际结果，避免重复执行。running 表示结果未知。{}",
        calls
    );
    let note = serde_json::json!({"role":"assistant","content":content});
    tx.execute(
        "INSERT INTO messages SELECT ?1,count(*),?2 FROM messages WHERE session_id=?1",
        params![id, note.to_string()],
    )?;
    tx.execute(
        "UPDATE sessions SET updated=(SELECT max(updated)+1 FROM sessions) WHERE id=?1",
        [id],
    )?;
    tx.execute("DELETE FROM tool_wal WHERE session_id=?1", [id])?;
    if lock.is_some() {
        dir.remove(name)?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) struct ImportedSession {
    pub id: String,
    pub title: String,
    pub messages: Vec<Value>,
}

#[derive(Clone)]
pub struct Store {
    completions: Arc<Mutex<Vec<Completion>>>,
    completion_slots: Arc<tokio::sync::Semaphore>,
    db: Arc<Mutex<Connection>>,
    audit: Arc<Mutex<Option<(std::fs::File, String)>>>,
    cwd: Arc<String>,
    /// An open handle to the store directory, the only way `pinned.json` and the
    /// project memory are reached: by name below this directory, never through a link.
    dirfd: Arc<Dir>,
    directory: Arc<PathBuf>,
    #[cfg_attr(not(all(feature = "compiler", feature = "memory")), allow(dead_code))]
    db_path: Arc<PathBuf>,
    memory_name: Arc<std::ffi::OsString>,
}

/// Whether the open store is one of ours: the application id, the schema version and
/// every table as this build creates them.
fn checked(db: &Connection) -> Result<()> {
    let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let mut stmt = db.prepare(
        "SELECT name, sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' AND name != 'session_prompts' AND name NOT LIKE 'dag_%' ORDER BY name",
    )?;
    let objects = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut expected = schema();
    let names: Vec<&str> = objects.iter().map(|(name, _)| name.as_str()).collect();
    match names.as_slice() {
        // Pre-WAL and pre-budget stores are migrated on the write open below.
        ["messages", "sessions"] if version == 1 => expected.truncate(2),
        ["messages", "sessions", "tool_wal"] if version == 1 => expected.truncate(3),
        // A store missing only its WAL table re-creates it on the write open.
        ["messages", "sessions", "turn_budget"] => expected.retain(|(name, _)| name.as_str() != "tool_wal"),
        ["messages", "sessions", "tool_wal", "turn_budget"] if version == 2 => {}
        _ => {}
    }
    let normalize = |sql: &str| {
        sql.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    if app != APPLICATION_ID
        || !matches!(version, 1 | 2)
        || objects.len() != expected.len()
        || objects
            .iter()
            .zip(&expected)
            .any(|((name, sql), (wanted, definition))| {
                name != wanted || normalize(sql) != normalize(definition)
            })
    {
        return Err("not a supported private Lyon store".into());
    }
    Ok(())
}

/// Whether a read-only check refused the store because a writer died mid-transaction:
/// the hot journal needs a rollback, which a read-only connection cannot do.
fn hot_journal(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    matches!(
        error.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(error, _))
            if matches!(error.extended_code, rusqlite::ffi::SQLITE_READONLY_ROLLBACK
                | rusqlite::ffi::SQLITE_READONLY_RECOVERY)
    )
}

/// Busy_timeout and trusted_schema of every connection: a lock waits instead of
/// failing at once, and no schema object may run code when read.
fn configure(db: &Connection) -> rusqlite::Result<()> {
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "trusted_schema", false)?;
    // cache_size can open the schema. Leave read-only probes to checked(),
    // which detects a hot rollback journal before reopening for recovery.
    if !db.is_readonly(rusqlite::MAIN_DB)? {
        db.execute_batch("PRAGMA cache_size = -2000; PRAGMA mmap_size = 0;")?;
    }
    Ok(())
}

/// Puts the store in write-ahead logging, so a window reading never waits for a window
/// writing: the writer appends to `<store>-wal` and readers keep seeing the last commit
/// in the store file. With it comes `synchronous=NORMAL`: a power loss can lose the last
/// commits but never corrupt the store, a trade only WAL makes safe (the rollback journal
/// keeps `FULL`). A filesystem without the shared memory WAL needs keeps the rollback
/// journal; the store then works exactly as before.
fn write_ahead_log(db: &Connection) -> rusqlite::Result<()> {
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    if mode.eq_ignore_ascii_case("wal") {
        db.pragma_update(None, "synchronous", "NORMAL")?;
    }
    Ok(())
}

/// The write-ahead log and its index SQLite opens by name next to the store: when one
/// exists it must be the regular single-link file SQLite leaves behind, never a link to
/// or another name of a file that is not the store's own.
fn unlinked_side_files(path: &Path) -> Result<()> {
    for side in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(side);
        let Ok(metadata) = std::fs::symlink_metadata(&name) else {
            continue;
        };
        if !metadata.is_file() {
            return Err("store side files must be regular non-symlink files".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 {
                return Err("store side files must not have hard links".into());
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredBudget {
    pub version: i64,
    pub state: String,
    pub requests: usize,
    pub tokens: u64,
    pub in_flight: u64,
    pub request_limit: usize,
    pub token_limit: u64,
}

impl Store {
    /// Loads the persisted accounting of a turn that has not settled yet.
    pub(crate) fn load_turn_budget(&self, session: &str) -> Result<Option<StoredBudget>> {
        use rusqlite::OptionalExtension;
        let db = self.db.lock().map_err(|_| "store lock poisoned")?;
        let row = db
            .query_row(
                "SELECT version,state,requests,tokens,in_flight,request_limit,token_limit FROM turn_budget WHERE session_id=?1",
                [session],
                |r| Ok(StoredBudget {
                    version: r.get(0)?,
                    state: r.get(1)?,
                    requests: r.get::<_, i64>(2)?.max(0) as usize,
                    tokens: r.get::<_, i64>(3)?.max(0) as u64,
                    in_flight: r.get::<_, i64>(4)?.max(0) as u64,
                    request_limit: r.get::<_, i64>(5)?.max(0) as usize,
                    token_limit: r.get::<_, i64>(6)?.max(0) as u64,
                }),
            )
            .optional()?;
        Ok(row)
    }

    /// A fallback may continue only at a committed turn boundary: no unresolved tool
    /// calls and no active turn-budget row that another turn still owns.
    pub(crate) async fn continuation_eligible(&self, session: &str) -> Result<bool> {
        if self.has_pending_tools(session).await? {
            return Ok(false);
        }
        if let Some(budget) = self.load_turn_budget(session)?
            && !matches!(budget.state.as_str(), "settled" | "refunded")
        {
            return Ok(false);
        }
        let mut unresolved = BTreeSet::new();
        for message in self.load(session).await? {
            match message["role"].as_str() {
                Some("assistant") => {
                    if let Some(calls) = message["tool_calls"].as_array() {
                        for call in calls {
                            let Some(id) = call["id"].as_str() else { return Ok(false) };
                            unresolved.insert(id.to_owned());
                        }
                    }
                }
                Some("tool") => {
                    if let Some(id) = message["tool_call_id"].as_str() {
                        unresolved.remove(id);
                    }
                }
                _ => {}
            }
        }
        Ok(unresolved.is_empty())
    }

    /// Writes one reserved/dispatched/settled/refunded snapshot. Only version 1 row
    /// layouts are accepted; an unknown version is refused rather than misread.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn save_turn_budget(
        &self,
        session: &str,
        version: i64,
        state: &str,
        requests: usize,
        tokens: u64,
        in_flight: u64,
        request_limit: usize,
        token_limit: u64,
    ) -> Result<()> {
        if version != 1 {
            return Err("unsupported turn budget version".into());
        }
        if !matches!(state, "reserved" | "dispatched" | "settled" | "refunded" | "recovered") {
            return Err("invalid turn budget state".into());
        }
        let db = self.db.lock().map_err(|_| "store lock poisoned")?;
        db.execute(
            "INSERT INTO turn_budget (session_id,version,state,requests,tokens,in_flight,request_limit,token_limit,updated) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,1) ON CONFLICT(session_id) DO UPDATE SET version=excluded.version,state=excluded.state,requests=excluded.requests,tokens=excluded.tokens,in_flight=excluded.in_flight,request_limit=excluded.request_limit,token_limit=excluded.token_limit,updated=updated+1",
            rusqlite::params![session, version, state, requests as i64, tokens as i64, in_flight as i64, request_limit as i64, token_limit as i64],
        )?;
        Ok(())
    }

    pub fn open(path: &Path) -> Result<Self> {
        let cwd = std::env::current_dir()?.canonicalize()?;
        Self::open_in(path, cwd.to_str().ok_or("working directory is not UTF-8")?)
    }

    fn open_in(path: &Path, cwd: &str) -> Result<Self> {
        if !path.try_exists()? {
            initialize(path)?;
        }
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err("store must be a regular non-symlink file".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 {
                return Err("store must not have hard links".into());
            }
        }
        unlinked_side_files(path)?;
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        configure(&db)?;
        if let Err(error) = checked(&db) {
            if !hot_journal(error.as_ref()) {
                return Err(error);
            }
            // A writer that died mid-transaction left a hot journal behind, which a
            // read-only connection cannot roll back. Opened for writing once, the store
            // recovers itself as it does for any program opening it; then it is checked
            // like any other.
            drop(db);
            db = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            configure(&db)?;
            checked(&db)?;
        }
        drop(db);
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        configure(&db)?;
        let _ = write_ahead_log(&db);
        db.execute_batch(WAL)?;
        db.execute_batch(BUDGET)?;
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version == 1 {
            db.pragma_update(None, "user_version", 2)?;
        }
        db.execute_batch("PRAGMA temp_store=MEMORY; CREATE TEMP TABLE redo (id TEXT, revision INTEGER, seq INTEGER, data TEXT, PRIMARY KEY(id,seq))")?;
        let mut memory_name = path.file_name().ok_or("missing store name")?.to_owned();
        memory_name.push(".lyon-memory.json");
        let canon_path = path.canonicalize()?;
        let directory = canon_path
            .parent()
            .ok_or("missing store directory")?
            .to_path_buf();
        Ok(Self {
            memory_name: Arc::new(memory_name),
            dirfd: Arc::new(Dir::open_absolute(&directory)?),
            directory: Arc::new(directory),
            db_path: Arc::new(canon_path),
            db: Arc::new(Mutex::new(db)),
            audit: Arc::default(),
            completions: Arc::default(),
            completion_slots: Arc::new(tokio::sync::Semaphore::new(MAX_COMPLETIONS)),
            cwd: Arc::new(cwd.to_owned()),
        })
    }

    /// The directory the store file lives in, where `/worktrees` puts its worktrees.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The canonical SQLite file path for single-DB co-located DAG + session storage.
    #[cfg_attr(not(all(feature = "compiler", feature = "memory")), allow(dead_code))]
    pub(crate) fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub(crate) fn audit(&self, event: &Value) -> Result<()> {
        use std::io::Write;
        static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let mut event = event.clone();
        event["host_principal_hash"] = serde_json::json!(HOST.get_or_init(crate::platform::audit_principal));
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        let mut writer = self.audit.lock().map_err(|_| "audit writer unavailable")?;
        // Checked before every write, not only the first: an open descriptor alone would
        // keep recording after the directory was opened up, or the file unlinked, replaced
        // or made readable by others, and what is appended is as sensitive as what came
        // before. A failure here refuses the write; the caller refuses the action.
        #[cfg(unix)]
        let dir = crate::platform::strict_private_dir(&self.dirfd, "execution-audit", writer.is_none())?;
        #[cfg(windows)]
        let dir = self.dirfd.child_or_create("execution-audit")?;
        // A retried terminal audit must be idempotent even when its record
        // checkpoint failed after the first commit. No task data in file names.
        if event["stage"] == "background_final" && event["origin"] == "recovery" {
            use sha2::{Digest, Sha256};
            let identity = |e: &Value| serde_json::json!([
                e["session"], e["task_id"], e["started_at"], e["finished_at"], e["status"], e["exit_code"]
            ]);
            let digest = Sha256::digest(identity(&event).to_string().as_bytes());
            let name = format!("recovery-{digest:x}.jsonl");
            if let Some((file, _)) = dir.open_file(&name)? {
                use std::io::Read;
                crate::platform::same_private_file(&dir, &name, &file)?;
                let existing: Value = serde_json::from_reader(file.take(16 * 1024))?;
                if existing["stage"] != "background_final" || existing["origin"] != "recovery"
                    || identity(&existing) != identity(&event) {
                    return Err("conflicting recovery audit".into());
                }
                return Ok(());
            }
            return dir.stage(&line, None)?.publish(name.as_ref(), false);
        }
        let (file, name) = match writer.as_mut() {
            Some(opened) => opened,
            None => {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let name = format!("{}-{}-{seq}.jsonl", crate::log::now_ms(), std::process::id());
                *writer = Some((dir.create_exclusive(&name)?, name));
                writer.as_mut().unwrap()
            }
        };
        crate::platform::same_private_file(&dir, name, file)?;
        if let Err(error) = file.write_all(&line).and_then(|_| file.sync_data()) {
            *writer = None;
            return Err(error.into());
        }
        Ok(())
    }

    /// [`Self::audit`] off the async worker: the append is followed by an fsync, and a
    /// slow disk must not hold a reactor thread (FS-P1-037). Every async caller uses this.
    pub(crate) async fn audit_async(&self, event: Value) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.audit(&event)).await?
    }

    /// The store below `path`, for tools that pin their working directory.
    pub fn in_directory(&self, path: &Path) -> Result<Self> {
        Ok(Self {
            cwd: Arc::new(
                path.canonicalize()?
                    .to_str()
                    .ok_or("working directory is not UTF-8")?
                    .to_owned(),
            ),
            ..self.clone()
        })
    }

    fn prompt_cache_name(id: &str) -> Option<String> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return None;
        }
        Some(format!("{id}.txt"))
    }

    pub async fn get_system_prompt(&self, id: &str) -> Option<String> {
        let name = Self::prompt_cache_name(id)?;
        let root = self.dirfd.clone();
        tokio::task::spawn_blocking(move || {
            let dir = prompt_cache_dir(&root, false).ok()?;
            let (mut file, _) = dir.open_file(&name).ok()??;
            let mut prompt = String::new();
            std::io::Read::read_to_string(&mut file, &mut prompt).ok()?;
            Some(prompt)
        })
        .await
        .ok()
        .flatten()
    }

    pub async fn set_system_prompt(&self, id: &str, prompt: &str) {
        let Some(name) = Self::prompt_cache_name(id) else {
            return;
        };
        let prompt = prompt.to_owned();
        let root = self.dirfd.clone();
        let _ = tokio::task::spawn_blocking(move || -> Result<()> {
            let dir = prompt_cache_dir(&root, true)?;
            dir.write(&name, prompt.as_bytes(), private())
        })
        .await;
    }

    pub async fn rename(&self, id: &str, title: &str) -> Result<()> {
        let (id, title) = (id.to_owned(), title.to_owned());
        self.blocking(move |db, cwd| {
            if title.trim().is_empty()
                || db.execute(
                    "UPDATE sessions SET title=?3 WHERE id=?1 AND cwd=?2",
                    params![id, cwd, title],
                )? != 1
            {
                return Err("无法重命名会话".into());
            }
            Ok(())
        })
        .await
    }

    pub async fn fork(&self, id: &str, title: &str) -> Result<String> {
        let (id, title) = (id.to_owned(), title.to_owned());
        let root = self.dirfd.clone();
        self.blocking(move |db, cwd| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_session(&tx, &id, cwd)?;
            let new: String =
                tx.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO sessions SELECT ?1,?2,?3,max(updated)+1 FROM sessions",
                params![new, cwd, title],
            )?;
            tx.execute(
                "INSERT INTO messages SELECT ?1,seq,data FROM messages WHERE session_id=?2",
                params![new, id],
            )?;
            let mut spills = BTreeSet::new();
            {
                let mut q = tx.prepare("SELECT data FROM messages WHERE session_id=?1")?;
                for row in q.query_map([&new], |row| row.get::<_, String>(0))? {
                    let msg: Value = serde_json::from_str(&row?)?;
                    if msg["role"] == "tool"
                        && let Some(line) = msg["content"].as_str().and_then(|s| s.lines().last())
                        && let Ok(footer) = serde_json::from_str::<Value>(line)
                        && footer["spilled"] == true && footer["anchor_lines"].is_array()
                        && let Some(output) = footer["output_id"].as_str()
                    {
                        spills.insert(output.to_owned());
                    }
                }
            }
            outputs::fork_spills(&root, &id, &new, &spills)?;
            if let Some(name) = Self::prompt_cache_name(&id) {
                match prompt_cache_dir(&root, false) {
                    Ok(cache) => {
                        if let Some((mut input, _)) = cache.open_file(name)? {
                            cache.stage_with(private(), |output| {
                                std::io::copy(&mut input, output)?;
                                Ok(())
                            })?.publish(format!("{new}.txt").as_ref(), false)?;
                        }
                    }
                    Err(e) if matches!(refusal(e.as_ref()), Some(Refusal::Missing)) => (),
                    Err(e) => return Err(e),
                }
            }
            tx.commit()?;
            Ok(new)
        })
        .await
    }

    #[cfg(test)]
    pub async fn undo(&self, id: &str) -> Result<()> {
        self.move_turn(id, false, |_, commit| commit()).await
    }
    #[cfg(test)]
    pub async fn redo(&self, id: &str) -> Result<()> {
        self.move_turn(id, true, |_, commit| commit()).await
    }

    // Keep the immediate transaction open through file restoration. A failed restore
    // drops the transaction, without issuing a compensating move against newer data.
    pub(crate) async fn move_turn<T: Send + 'static>(
        &self,
        id: &str,
        redo: bool,
        restore: impl FnOnce(&str, Box<dyn FnOnce() -> Result<()> + '_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let id = id.to_owned();
        self.blocking(move |db, cwd| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_session(&tx, &id, cwd)?;
            if pending(&tx, &id)? {
                return Err("session changed; reload before writing".into());
            }
            tx.execute(
                "DELETE FROM redo WHERE id=?1 AND revision!=(SELECT updated FROM sessions WHERE id=?1)",
                [&id],
            )?;
            // Legacy transcripts have no turn marker. New synthetic prompts explicitly opt out.
            if redo {
                let end: Option<i64> = tx.query_row(
                    "SELECT min(seq) FROM redo WHERE id=?1
                     AND seq>(SELECT min(seq) FROM redo WHERE id=?1)
                     AND json_extract(data,'$.role')='user'
                     AND coalesce(json_extract(data,'$.lyon_user_turn'),1)=1",
                    [&id], |r| r.get(0),
                )?;
                let end = end.unwrap_or(i64::MAX);
                let restored = tx.execute(
                    "INSERT INTO messages SELECT id,seq,data FROM redo WHERE id=?1 AND seq<?2",
                    params![id,end],
                )?;
                if restored == 0 {
                    return Err("没有可重做的对话".into());
                }
                tx.execute("DELETE FROM redo WHERE id=?1 AND seq<?2", params![id,end])?;
            } else {
                let start: Option<i64> = tx.query_row(
                    "SELECT max(seq) FROM messages WHERE session_id=?1 AND json_extract(data,'$.role')='user'
                     AND coalesce(json_extract(data,'$.lyon_user_turn'),1)=1",
                    [&id], |r| r.get(0),
                )?;
                let start = start.ok_or("没有可撤销的对话")?;
                tx.execute(
                    "INSERT INTO redo SELECT session_id,0,seq,data FROM messages WHERE session_id=?1 AND seq>=?2",
                    params![id,start],
                )?;
                tx.execute("DELETE FROM messages WHERE session_id=?1 AND seq>=?2", params![id,start])?;
            }
            tx.execute("UPDATE sessions SET updated=(SELECT max(updated)+1 FROM sessions) WHERE id=?1", [&id])?;
            tx.execute("UPDATE redo SET revision=(SELECT updated FROM sessions WHERE id=?1) WHERE id=?1", [&id])?;
            restore(&id, Box::new(move || Ok(tx.commit()?)))
        }).await
    }

    pub async fn remember(&self, note: &str) -> Result<String> {
        self.memory(Memory::Add(note.trim().to_owned())).await
    }
    pub async fn recall(&self, query: &str) -> Result<String> {
        self.memory(Memory::Read(query.trim().to_owned())).await
    }
    pub async fn forget(&self, query: &str) -> Result<String> {
        self.memory(Memory::Delete(query.trim().to_owned())).await
    }

    async fn memory(&self, op: Memory) -> Result<String> {
        let directory = self.dirfd.clone();
        let name = self.memory_name.clone();
        self.blocking(move |_, cwd| op.apply(&directory, &name, cwd))
            .await
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = store.db.lock().map_err(|_| "store lock poisoned")?;
            f(&mut db, &store.cwd)
        })
        .await?
    }

    pub async fn create(&self, title: &str) -> Result<String> {
        let title = title.to_owned();
        self.blocking(move |db, cwd| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id: String = tx.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO sessions VALUES (?1, ?2, ?3, (SELECT coalesce(max(updated), 0) + 1 FROM sessions))",
                params![id, cwd, title],
            )?;
            tx.commit()?;
            Ok(id)
        }).await
    }

    /// Makes sure a session row exists for a caller-chosen id (Routines, Hidden Bots,
    /// resumed TUI sessions). Every per-session ledger is foreign-keyed to
    /// `sessions(id)`, so the row must exist before the first budget write.
    pub async fn ensure_session(&self, id: &str, title: &str) -> Result<()> {
        let id = id.to_owned();
        let title = title.to_owned();
        self.blocking(move |db, cwd| {
            db.execute(
                "INSERT OR IGNORE INTO sessions VALUES (?1, ?2, ?3, (SELECT coalesce(max(updated), 0) + 1 FROM sessions))",
                params![id, cwd, title],
            )?;
            Ok(())
        }).await
    }

    /// The sessions of the working directory, the pinned ones first; within each group
    /// the most recently updated comes first. A `pinned.json` that cannot be read
    /// changes no order.
    pub async fn list(&self) -> Result<Vec<(String, String)>> {
        let root = self.dirfd.clone();
        self.blocking(move |db, cwd| {
            let mut stmt = db.prepare(
                "SELECT id, title FROM sessions WHERE cwd = ?1 ORDER BY updated DESC, id DESC",
            )?;
            let sessions: Vec<(String, String)> = stmt
                .query_map([cwd], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let pinned = read_pinned(&root).unwrap_or_default();
            let (mut head, tail): (Vec<_>, Vec<_>) = sessions
                .into_iter()
                .partition(|(id, _)| pinned.contains(id));
            head.extend(tail);
            Ok(head)
        })
        .await
    }

    pub async fn list_with_counts(&self) -> Result<Vec<(String, String, usize)>> {
        let root = self.dirfd.clone();
        self.blocking(move |db, cwd| {
            let mut stmt = db.prepare(
                "SELECT s.id, s.title, (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
                 FROM sessions s WHERE s.cwd = ?1 ORDER BY s.updated DESC, s.id DESC",
            )?;
            let sessions: Vec<(String, String, usize)> = stmt
                .query_map([cwd], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?.max(0) as usize)))?
                .collect::<rusqlite::Result<_>>()?;
            let pinned = read_pinned(&root).unwrap_or_default();
            let (mut head, tail): (Vec<_>, Vec<_>) = sessions
                .into_iter()
                .partition(|(id, _, _)| pinned.contains(id));
            head.extend(tail);
            Ok(head)
        })
        .await
    }

    /// The most recently updated session in the working directory, independent of pin order.
    /// Used by `-c` / `/continue` so pinned sessions do not shadow the latest conversation.
    #[allow(dead_code)]
    pub async fn latest(&self) -> Result<Option<String>> {
        self.blocking(move |db, cwd| {
            Ok(db
                .query_row(
                    "SELECT id FROM sessions WHERE cwd = ?1 ORDER BY updated DESC, id DESC LIMIT 1",
                    [cwd],
                    |r| r.get(0),
                )
                .optional()?)
        })
        .await
    }

    /// The pinned session ids. A `pinned.json` that is missing, a link, not a regular
    /// file, larger than 64 KiB or not a JSON array of strings reads as no pins.
    pub fn pinned(&self) -> Result<BTreeSet<String>> {
        read_pinned(&self.dirfd)
    }

    /// Pins or unpins a session; the file is replaced atomically and a repeated call
    /// changes nothing.
    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        let dir = self.dirfd.reopen()?;
        let _lock = dir.lock()?;
        let mut set = read_pinned(&dir)?;
        let changed = if pinned {
            set.insert(id.to_owned())
        } else {
            set.remove(id)
        };
        if changed {
            write_pinned(&dir, &set)?;
        }
        Ok(())
    }

    pub(crate) async fn projects(&self) -> Result<Vec<String>> {
        self.blocking(|db, _| {
            let mut stmt = db.prepare(
                "SELECT cwd FROM sessions GROUP BY cwd ORDER BY max(updated) DESC, cwd LIMIT 100",
            )?;
            Ok(stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub async fn load(&self, id: &str) -> Result<Vec<Value>> {
        Ok(self.read(id, false).await?.1)
    }

    /// True while a tool call has a WAL row that has not been committed into the
    /// transcript. Auto-continuation on another model is refused until reconciled.
    pub(crate) async fn has_pending_tools(&self, id: &str) -> Result<bool> {
        let id = id.to_owned();
        self.blocking(move |db, _| pending(db, &id).map_err(Into::into)).await
    }

    pub async fn context(&self, id: &str) -> Result<(usize, Vec<Value>)> {
        let (revision, mut messages) = self.snapshot(id).await?;
        for message in &mut messages {
            if let Some(object) = message.as_object_mut() {
                object.remove("lyon_user_turn");
            }
        }
        Ok((revision.count, messages))
    }

    // Compaction needs the turn boundary until it has selected real user prompts.
    pub async fn snapshot(&self, id: &str) -> Result<(Revision, Vec<Value>)> {
        self.read(id, true).await
    }

    async fn read(&self, id: &str, context: bool) -> Result<(Revision, Vec<Value>)> {
        let id = id.to_owned();
        let dir = self.dirfd.clone();
        self.blocking(move |db, cwd| {
            recover(db, &dir, &id, cwd)?;
            let tx = db.transaction()?;
            let updated=tx.query_row("SELECT updated FROM sessions WHERE id=?1 AND cwd=?2",params![id,cwd],|r|r.get(0))?;
            let start:usize = if context {
                tx.query_row("SELECT coalesce(max(seq),0) FROM messages WHERE session_id=?1 AND json_extract(data,'$.role')='system'", [&id], |r|r.get(0))?
            } else {0};
            let mut stmt = tx.prepare("SELECT data FROM messages WHERE session_id = ?1 AND seq>=?2 ORDER BY seq")?;
            let data = stmt.query_map(params![id,start], |r| r.get::<_, String>(0))?;
            let messages:Vec<Value> = data.map(|row| Ok(serde_json::from_str(&row?)?)).collect::<Result<_>>()?;
            Ok((Revision{count:start+messages.len(),updated,journal:Arc::default()},messages))
        })
        .await
    }

    pub async fn start_tool(
        &self,
        revision: &Revision,
        id: &str,
        call: &str,
        tool: &str,
        bytes: usize,
    ) -> Result<i64> {
        let (id, call, tool) = (id.to_owned(), call.to_owned(), tool.to_owned());
        let (journal, updated, dir) = (
            revision.journal.clone(),
            revision.updated,
            self.dirfd.clone(),
        );
        self.blocking(move |db, cwd| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.query_row(
                "SELECT 1 FROM sessions WHERE id=?1 AND cwd=?2 AND updated=?3",
                params![id, cwd, updated],
                |_| Ok(()),
            )?;
            if journal.get().is_none() {
                if pending(&tx, &id)? {
                    return Err("session changed; reload before writing".into());
                }
                let name = lock_name(&id);
                let file = match dir.open_file(&name)? {
                    Some((file, _)) => file,
                    None => dir.create_exclusive(name)?,
                };
                file.try_lock()?;
                journal
                    .set(file)
                    .map_err(|_| "session changed; reload before writing")?;
            }
            tx.execute(
                "INSERT INTO tool_wal VALUES (?1,?2,?3,?4,'running','')",
                params![id, call, tool, format!("args={bytes}B")],
            )?;
            let row = tx.last_insert_rowid();
            tx.commit()?;
            Ok(row)
        })
        .await
    }

    pub async fn finish_tool(
        &self,
        revision: &Revision,
        row: i64,
        status: ToolStatus,
        bytes: usize,
    ) -> Result<()> {
        let status = match status {
            ToolStatus::Succeeded => "ok",
            ToolStatus::Failed => "error",
            ToolStatus::Partial | ToolStatus::Blocked | ToolStatus::Unknown => status.as_str(),
        };
        // Coalesce concurrent completions waiting for the same connection. Starts and
        // audit writes remain synchronous; never acknowledge a result before commit.
        let permit = self.completion_slots.clone().acquire_owned().await?;
        let (done, wait) = tokio::sync::oneshot::channel();
        {
            let mut queue = self.completions.lock().unwrap();
            queue.push(Completion { _permit: permit, row, status, bytes, _journal: revision.journal.clone(), done });
            if queue.len() == 1 {
                let store = self.clone();
                tokio::task::spawn_blocking(move || store.flush_completions());
            }
        }
        wait.await?.map_err(Into::into)
    }

    fn flush_completions(&self) {
        let db = self.db.lock();
        let batch = std::mem::take(&mut *self.completions.lock().unwrap());
        let flush = || -> Result<Vec<bool>> {
            let mut db = db.map_err(|_| "store lock poisoned")?;
            let tx = db.transaction()?;
            let mut update = tx.prepare_cached("UPDATE tool_wal SET status=?1,result_summary=?2 WHERE rowid=?3")?;
            let mut changed = Vec::with_capacity(batch.len());
            for c in &batch {
                changed.push(update.execute(params![c.status, format!("result={}B", c.bytes), c.row])? == 1);
            }
            drop(update);
            tx.commit()?;
            Ok(changed)
        };
        let result = flush();
        for (i, completion) in batch.into_iter().enumerate() {
            let status = match &result {
                Ok(changed) if changed[i] => Ok(()),
                Ok(_) => Err("session changed; reload before writing".into()),
                Err(e) => Err(e.to_string()),
            };
            let _ = completion.done.send(status);
        }
    }

    #[cfg(test)]
    pub async fn append(&self, id: &str, expected: usize, messages: &[Value]) -> Result<()> {
        let (mut revision, _) = self.snapshot(id).await?;
        revision.count = expected;
        self.save(id, revision, messages).await
    }

    pub async fn save(&self, id: &str, revision: Revision, messages: &[Value]) -> Result<()> {
        self.write(id, revision, messages).await.map(drop)
    }

    /// Synchronously snapshots all raw JSON message rows for `id` (preserving all fields).
    #[cfg_attr(not(all(feature = "compiler", feature = "memory")), allow(dead_code))]
    pub(crate) fn snapshot_session_messages(&self, id: &str) -> Result<Vec<Value>> {
        let db = self.db.lock().map_err(|_| "store mutex poisoned")?;
        require_session(&db, id, &self.cwd)?;
        let mut stmt =
            db.prepare_cached("SELECT data FROM messages WHERE session_id = ?1 ORDER BY seq ASC")?;
        let rows = stmt
            .query_map([id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for raw in rows {
            out.push(serde_json::from_str(&raw)?);
        }
        Ok(out)
    }

    /// Executes `f(&db_path)` while holding this `Store`'s DB mutex so an external
    /// `ATTACH DATABASE` transaction (e.g. Phase 4 unified atomic `/rewind`) commits
    /// DAG + `sessions.db` messages/tasks atomically with zero concurrent Store writer races.
    /// Clears stale temp `redo` rows for `session_id` only if `f` succeeds.
    #[cfg_attr(not(all(feature = "compiler", feature = "memory")), allow(dead_code))]
    pub(crate) fn with_locked_db_path<T>(
        &self,
        session_id: &str,
        f: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<T> {
        let db = self.db.lock().map_err(|_| "store mutex poisoned")?;
        require_session(&db, session_id, &self.cwd)?;
        let out = f(&self.db_path)?;
        let _ = db.execute("DELETE FROM redo WHERE id = ?1", [session_id]);
        Ok(out)
    }

    /// Atomically rewinds a session's persisted SQLite message log to exactly `keep_count` messages
    /// (deleting `seq >= keep_count` and clearing stale redo history).
    pub async fn truncate_to(&self, id: &str, keep_count: usize) -> Result<usize> {
        let id = id.to_owned();
        let keep = i64::try_from(keep_count)?;
        self.blocking(move |db, cwd| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_session(&tx, &id, cwd)?;
            if pending(&tx, &id)? {
                return Err("session has pending tool writes; cannot rewind".into());
            }
            let current: i64 = tx.query_row(
                "SELECT count(*) FROM messages WHERE session_id = ?1",
                [&id],
                |r| r.get(0),
            )?;
            if keep > current {
                return Err(format!("rewind target {keep} exceeds current message count {current}").into());
            }
            tx.execute("DELETE FROM messages WHERE session_id = ?1 AND seq >= ?2", params![id, keep])?;
            tx.execute("DELETE FROM redo WHERE id = ?1", [&id])?;
            let updated: i64 = tx.query_row("SELECT coalesce(max(updated), 0) + 1 FROM sessions", [], |r| r.get(0))?;
            tx.execute("UPDATE sessions SET updated = ?1 WHERE id = ?2", params![updated, &id])?;
            tx.commit()?;
            Ok(usize::try_from(keep)?)
        })
        .await
    }

    /// [`Self::save`] for a session that is written again in the same turn: on success
    /// `revision` becomes what that next write has to present.
    pub async fn save_more(&self, id: &str, revision: &mut Revision, messages: &[Value]) -> Result<()> {
        let copy = Revision {
            count: revision.count,
            updated: revision.updated,
            journal: revision.journal.clone(),
        };
        *revision = self.write(id, copy, messages).await?;
        Ok(())
    }

    /// Appends `messages` to session `id` and returns the revision of the result.
    async fn write(&self, id: &str, revision: Revision, messages: &[Value]) -> Result<Revision> {
        let id = id.to_owned();
        let messages = messages
            .iter()
            .map(serde_json::to_string)
            .collect::<serde_json::Result<Vec<_>>>()?;
        let expected = i64::try_from(revision.count)?;
        let dir = self.dirfd.clone();
        self.blocking(move |db, cwd| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let updated:i64=tx.query_row("SELECT updated FROM sessions WHERE id=?1 AND cwd=?2",params![id,cwd],|r|r.get(0))?;
            let actual: i64 = tx.query_row("SELECT count(*) FROM messages WHERE session_id = ?1", [&id], |r| r.get(0))?;
            if actual != expected || revision.updated!=updated {
                return Err("session changed; reload before writing".into());
            }
            let start = actual;
            // The lock file only stays behind while a tool is still running; otherwise
            // the next tool call of the session has to lock it again.
            let mut held = false;
            if revision.journal.get().is_some() {
                tx.execute("DELETE FROM tool_wal WHERE session_id=?1 AND status!='running'",[&id])?;
                if pending(&tx,&id)? { held = true; } else { dir.remove(lock_name(&id))?; }
            } else if pending(&tx, &id)? {
                return Err("session changed; reload before writing".into());
            }
            tx.execute("DELETE FROM redo WHERE id=?1",[&id])?;
            for (offset, data) in messages.iter().enumerate() {
                let seq = start.checked_add(i64::try_from(offset)?).ok_or("too many messages")?;
                tx.execute("INSERT INTO messages VALUES (?1, ?2, ?3)", params![id, seq, data])?;
            }
            let updated:i64=tx.query_row("SELECT coalesce(max(updated), 0) + 1 FROM sessions", [], |r| r.get(0))?;
            tx.execute("UPDATE sessions SET updated = ?1 WHERE id = ?2", params![updated, &id])?;
            tx.commit()?;
            let count = usize::try_from(start)? + messages.len();
            let journal = if held { revision.journal } else { Arc::default() };
            Ok(Revision { count, updated, journal })
        }).await
    }

    pub(crate) async fn import_sessions(&self, sessions: Vec<ImportedSession>) -> Result<usize> {
        self.blocking(move |db, cwd| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut imported = 0;
            for session in sessions {
                use rusqlite::OptionalExtension;
                let existing: Option<(String, String)> = tx.query_row(
                    "SELECT cwd, title FROM sessions WHERE id = ?1", [&session.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                ).optional()?;
                if let Some((directory, title)) = existing {
                    let mut stmt = tx.prepare("SELECT data FROM messages WHERE session_id = ?1 ORDER BY seq")?;
                    let data = stmt.query_map([&session.id], |r| r.get::<_, String>(0))?;
                    let messages = data.map(|row| Ok(serde_json::from_str::<Value>(&row?)?)).collect::<Result<Vec<_>>>()?;
                    if directory != cwd || title != session.title || messages != session.messages {
                        return Err(format!("import conflicts with existing session {:?}", session.id).into());
                    }
                    continue;
                }
                tx.execute("INSERT INTO sessions VALUES (?1, ?2, ?3, (SELECT coalesce(max(updated), 0) + 1 FROM sessions))", params![session.id, cwd, session.title])?;
                for (seq, message) in session.messages.iter().enumerate() {
                    tx.execute("INSERT INTO messages VALUES (?1, ?2, ?3)", params![session.id, i64::try_from(seq)?, serde_json::to_string(message)?])?;
                }
                imported += 1;
            }
            tx.commit()?;
            Ok(imported)
        }).await
    }
}

enum Memory {
    Add(String),
    Read(String),
    Delete(String),
}

impl Memory {
    fn apply(self, root: &Dir, name: &std::ffi::OsStr, cwd: &str) -> Result<String> {
        use std::{collections::BTreeMap, io::Read};
        let dir = root.reopen()?;
        let _lock = dir.lock()?;
        let mut all: BTreeMap<String, BTreeMap<u64, String>> = match dir.open_file(name) {
            Ok(Some((file, _))) => {
                let meta = file.metadata()?;
                #[cfg(unix)]
                let linked = {
                    use std::os::unix::fs::MetadataExt;
                    meta.nlink() != 1
                };
                #[cfg(not(unix))]
                let linked = false;
                if !meta.is_file() || linked || meta.len() > 4 * 1024 * 1024 {
                    return Err("不安全或过大的记忆文件".into());
                }
                let (format, projects): (String, _) =
                    serde_json::from_reader(file.take(4 * 1024 * 1024))
                        .map_err(|_| "项目记忆格式错误")?;
                if format != "lyon-memory-v1" {
                    return Err("不支持的项目记忆格式".into());
                }
                projects
            }
            Ok(None) => BTreeMap::new(),
            // Anything but a single-link regular file: the same verdict as a file that is
            // too large, not a failure to read it.
            Err(error) if refusal(error.as_ref()) == Some(Refusal::Irregular) => {
                return Err("不安全或过大的记忆文件".into());
            }
            Err(error) => return Err(error),
        };
        let notes = all.entry(cwd.into()).or_default();
        let response = match self {
            Self::Read(query) => {
                let lines = notes
                    .iter()
                    .filter(|(_, text)| text.contains(&query))
                    .map(|(id, text)| format!("{id}: {text}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                if lines.len() > 65536 {
                    return Err("记忆过多，请按关键词查询".into());
                }
                return Ok(if lines.is_empty() {
                    "暂无匹配记忆".into()
                } else {
                    lines
                });
            }
            Self::Add(note) => {
                if note.is_empty() || note.len() > 4096 {
                    return Err("记忆需要 1 至 4096 字节".into());
                }
                let id = notes
                    .keys()
                    .next_back()
                    .copied()
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or("记忆数量超限")?;
                let result = format!("已记住 {id}: {note}");
                notes.insert(id, note);
                result
            }
            Self::Delete(query) => {
                if query.is_empty() {
                    return Err("请提供记忆 ID 或关键词".into());
                }
                let before = notes.len();
                if let Ok(id) = query.parse::<u64>() {
                    notes.remove(&id);
                } else {
                    notes.retain(|_, text| !text.contains(&query));
                }
                let count = before - notes.len();
                if count == 0 {
                    return Err("没有匹配的记忆".into());
                }
                format!("已删除 {count} 条记忆")
            }
        };
        let bytes = serde_json::to_vec(&("lyon-memory-v1", all))?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err("记忆容量已满".into());
        }
        dir.write(name, &bytes, private())?;
        Ok(response)
    }
}

/// The permissions of a replaced pin or memory file: owner-only where there are modes.
fn private() -> Option<std::fs::Permissions> {
    #[cfg(unix)]
    {
        Some(std::os::unix::fs::PermissionsExt::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The `prompt_cache` directory below the store directory: created or tightened private
/// to the current user where there are modes, and reached without following a link.
fn prompt_cache_dir(root: &Dir, create: bool) -> Result<Dir> {
    #[cfg(unix)]
    {
        if create {
            root.create_private("prompt_cache")
        } else {
            root.child("prompt_cache")
        }
    }
    #[cfg(windows)]
    {
        if create {
            root.child_or_create("prompt_cache")
        } else {
            root.child("prompt_cache")
        }
    }
}

/// `pinned.json` below the store directory, read without following links. Only a regular
/// file of at most 64 KiB holding a JSON array of strings counts; everything else is no
/// pins, so a listing never fails because of it. Only an unexpected I/O error fails.
fn read_pinned(root: &Dir) -> Result<BTreeSet<String>> {
    use std::io::Read;
    let file = match root.open_file(PINNED) {
        Ok(Some((file, _))) => file,
        Ok(None) => return Ok(BTreeSet::new()),
        // A link, a directory or a file with other names is no pin file, not a failure.
        Err(error)
            if matches!(
                refusal(error.as_ref()),
                Some(Refusal::Missing | Refusal::Link | Refusal::Irregular)
            ) =>
        {
            return Ok(BTreeSet::new());
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    let mut bytes = Vec::new();
    if !metadata.is_file() || metadata.len() > PINNED_LIMIT as u64 {
        return Ok(BTreeSet::new());
    }
    file.take(PINNED_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > PINNED_LIMIT {
        return Ok(BTreeSet::new());
    }
    Ok(serde_json::from_slice::<Vec<String>>(&bytes)
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default())
}

/// Replaces `pinned.json` the way the project memory is written: a private temporary
/// file below the store directory is renamed over the name, so a link planted there is
/// never followed, and the next write replaces it.
fn write_pinned(dir: &Dir, pinned: &BTreeSet<String>) -> Result<()> {
    let bytes = serde_json::to_vec(&pinned.iter().collect::<Vec<_>>())?;
    if bytes.len() > PINNED_LIMIT {
        return Err("置顶的会话过多".into());
    }
    dir.write(PINNED, &bytes, private())
}

fn schema() -> Vec<(String, String)> {
    vec![
        ("messages".into(), "CREATE TABLE messages (session_id TEXT NOT NULL REFERENCES sessions(id), seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(session_id, seq))".into()),
        ("sessions".into(), "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, title TEXT NOT NULL, updated INTEGER NOT NULL)".into()),
        ("tool_wal".into(), WAL.replace("IF NOT EXISTS ", "")),
        ("turn_budget".into(), BUDGET.replace("IF NOT EXISTS ", "")),
    ]
}

/// A staging name this module creates: `.lyon-init-<pid>-<counter>`, both decimal. Only a
/// name of exactly that shape is a leftover of ours; a user file that merely shares the
/// prefix is never ours to delete.
fn staging_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(".lyon-init-"))
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(pid, counter)| {
            [pid, counter]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

/// Positive evidence that `path` is an unfinished staging database this module built, not
/// a user file that merely has a staging name: a SQLite database whose header carries the
/// staging-only application id and schema version. A published or publishable Lyon store
/// carries `APPLICATION_ID` instead, so even a populated store named like `.lyon-init-123-456`
/// is the user's and is never deleted.
fn owned_staging(path: &Path) -> bool {
    use std::io::Read;
    let mut header = [0u8; 100];
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    if file.read_exact(&mut header).is_err() || &header[..16] != b"SQLite format 3\0" {
        return false;
    }
    let version = u32::from_be_bytes(header[60..64].try_into().unwrap());
    let app = u32::from_be_bytes(header[68..72].try_into().unwrap());
    (version == 1 || version == 2) && app == STAGING_APPLICATION_ID as u32
}

fn initialize(path: &Path) -> Result<()> {
    initialize_with(path, |_| Ok(()))
}

/// `before_publish` runs once the staging database is complete and still unpublished. The
/// caller above passes a no-op; a test cancels initialization there, the way an interrupted
/// first open stops after the schema is durable and before the final name exists.
fn initialize_with<B>(path: &Path, before_publish: B) -> Result<()>
where
    B: FnOnce(&Path) -> Result<()>,
{
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Serialize first-open initialization across processes. Besides avoiding redundant
    // builders, the exclusive directory lock makes it safe to recover a staging file a
    // crashed initializer left behind before creating our own.
    let _lock = crate::platform::Dir::open_absolute(parent)?.lock()?;
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if staging_name(&name)
                && entry.file_type().is_ok_and(|kind| kind.is_file())
                && owned_staging(&entry.path())
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    if path.try_exists()? {
        return Ok(());
    }
    let (temporary, file) = loop {
        let temporary = parent.join(format!(
            ".lyon-init-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    let result = (|| -> Result<()> {
        drop(file);
        let mut db = Connection::open_with_flags(&temporary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (_, sql) in schema() {
            tx.execute_batch(&sql)?;
        }
        // While unpublished the database wears the staging id, so an interrupted builder's
        // leftover is recognizable as ours without mistaking any Lyon store for an orphan.
        tx.pragma_update(None, "application_id", STAGING_APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", 2)?;
        tx.commit()?;
        drop(db);
        before_publish(&temporary)?;
        // Flip to the ordinary Lyon id only now that the store is complete and about to be
        // published. A crash before this point leaves the staging id behind and recovery
        // removes it; a crash between the flip and the rename leaves a complete unpublished
        // Lyon store under a staging-shaped name, which recovery conservatively leaves
        // untouched rather than risk deleting a user's store.
        let db = Connection::open_with_flags(&temporary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.pragma_update(None, "application_id", APPLICATION_ID)?;
        drop(db);
        // Published under the final name only when nothing is there yet, so a store
        // another process created meanwhile is never replaced.
        publish_new(&temporary, path)
    })();
    let cleanup = std::fs::remove_file(&temporary);
    result?;
    match cleanup {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// `temporary` under `path`, and nothing already there is ever replaced. The first
/// choice is `renameat2(RENAME_NOREPLACE)`; a kernel or filesystem without it answers
/// ENOSYS or EINVAL (overlayfs, older kernels, some FUSE), and then the second name
/// is made with `link(2)`, which refuses an existing target exactly as NOREPLACE does,
/// followed by removing the temporary name (HM-SBX-P0-4). No path ever falls back to
/// a plain rename.
#[cfg(unix)]
fn publish_new(temporary: &Path, path: &Path) -> Result<()> {
    match crate::platform::publish_new(temporary, path) {
        Err(error) if rename_unsupported(&*error) => link_fallback(temporary, path),
        other => other,
    }
}

/// `renameat2` is not in play here, so the platform's own publication is final.
#[cfg(not(unix))]
fn publish_new(temporary: &Path, path: &Path) -> Result<()> {
    crate::platform::publish_new(temporary, path)
}

/// The name `temporary` already carries the finished content; `link(2)` gives it a
/// second name, `path`, only when nothing has that name, and the temporary name is
/// then dropped. An existing `path` is left exactly as it is, as NOREPLACE would.
#[cfg(unix)]
fn link_fallback(temporary: &Path, path: &Path) -> Result<()> {
    match std::fs::hard_link(temporary, path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    match std::fs::remove_file(temporary) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Whether `error` is the kernel saying `renameat2(RENAME_NOREPLACE)` is not available.
/// The boxed error may wrap the raw `rustix::Errno` or its `io::Error` form; both are read.
#[cfg(unix)]
fn rename_unsupported(error: &(dyn std::error::Error + 'static)) -> bool {
    fn unsupported(kind: i32) -> bool {
        kind == libc::ENOSYS || kind == libc::EINVAL
    }
    if let Some(errno) = error.downcast_ref::<rustix::io::Errno>() {
        return unsupported(errno.raw_os_error());
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>()
        && let Some(code) = io.raw_os_error() {
            return unsupported(code);
        }
    // A boxed errno travels as `io::Error`'s custom payload (`From<Errno>`), which is
    // reached through `get_ref`, not `source()`.
    if let Some(io) = error.downcast_ref::<std::io::Error>()
        && let Some(inner) = io.get_ref()
    {
        return errno_code(inner).is_some_and(unsupported);
    }
    let mut source = error.source();
    while let Some(inner) = source {
        if errno_code(inner).is_some_and(unsupported) {
            return true;
        }
        source = inner.source();
    }
    false
}

/// The OS code of `error` when it is an errno or a raw `io::Error`.
#[cfg(unix)]
fn errno_code(error: &(dyn std::error::Error + 'static)) -> Option<i32> {
    if let Some(errno) = error.downcast_ref::<rustix::io::Errno>() {
        return Some(errno.raw_os_error());
    }
    error.downcast_ref::<std::io::Error>().and_then(|io| io.raw_os_error())
}

fn require_session(db: &Connection, id: &str, cwd: &str) -> Result<()> {
    db.query_row(
        "SELECT 1 FROM sessions WHERE id = ?1 AND cwd = ?2",
        (id, cwd),
        |_| Ok(()),
    )?;
    Ok(())
}
#[cfg(test)]
#[path = "store/tests/mod.rs"]
mod tests;
