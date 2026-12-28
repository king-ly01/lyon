use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use lyon_contracts::msghub_reme::{InterruptRequest, InterruptResume};
use lyon_contracts::steering::{SteeringItem, SteeringPriority, SteeringSource};
use lyon_contracts::validate::{msghub_rules as validate_mh, steering_rules as validate_st};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinHandle;

use crate::cas::now_ms;

const ACTOR_WAL_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS actor_wal (
    actor_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    workspace_dir TEXT NOT NULL,
    checkpoint TEXT NOT NULL,
    snapshot_ref TEXT NOT NULL,
    state_json TEXT NOT NULL,
    status TEXT NOT NULL,
    suspended_at_ms INTEGER NOT NULL
);
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActorCheckpoint {
    pub actor_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub workspace_dir: PathBuf,
    pub checkpoint: String,
    pub snapshot_ref: String,
    pub state_json: String,
    pub status: String,
    pub suspended_at_ms: u64,
}

/// Per-actor isolated priority steering & soft-cancel channel (contract-validated).
pub struct SteeringChannel {
    next_id: AtomicU64,
    cancelled: AtomicBool,
    queue: StdMutex<Vec<SteeringItem>>,
}

impl Default for SteeringChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl SteeringChannel {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            cancelled: AtomicBool::new(false),
            queue: StdMutex::new(Vec::new()),
        }
    }

    pub fn push(
        &self,
        text: String,
        priority: SteeringPriority,
        source: SteeringSource,
    ) -> io::Result<SteeringItem> {
        let item = SteeringItem {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            text,
            priority,
            source,
            created_at_ms: Some(now_ms()),
            seq: None,
            checkpoint: None,
        };
        validate_st::item(&item)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push(item.clone());
        Ok(item)
    }

    /// Drains all queued steering items sorted by descending priority, then ascending id.
    pub fn drain_all(&self) -> Vec<SteeringItem> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = std::mem::take(&mut *q);
        out.sort_by(|a, b| (b.priority as u8).cmp(&(a.priority as u8)).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

pub struct ActorContext {
    pub actor_id: String,
    pub session_id: String,
    pub workspace_dir: PathBuf,
    pub steering: Arc<SteeringChannel>,
}

struct RunningActor {
    steering: Arc<SteeringChannel>,
    handle: JoinHandle<io::Result<String>>,
}

/// Ultra-light in-process local Actor swarm (zero enterprise SSO/RBAC/multi-tenant bloat).
/// Each actor gets an isolated `SteeringChannel`, bounded concurrency, isolated worktree/workspace
/// path, and SQLite WAL checkpoint suspend/resume.
pub struct LocalActorPool {
    wal: StdMutex<Connection>,
    sem: Arc<Semaphore>,
    actors: Mutex<HashMap<String, RunningActor>>,
}

impl LocalActorPool {
    pub fn open(wal_db_path: &Path, max_concurrency: usize) -> io::Result<Self> {
        if let Some(parent) = wal_db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(wal_db_path).map_err(sql_err)?;
        conn.pragma_update(None, "journal_mode", "WAL").map_err(sql_err)?;
        conn.execute_batch(ACTOR_WAL_SCHEMA).map_err(sql_err)?;
        Ok(Self {
            wal: StdMutex::new(conn),
            sem: Arc::new(Semaphore::new(max_concurrency.max(1))),
            actors: Mutex::new(HashMap::new()),
        })
    }

    pub fn open_in_memory(max_concurrency: usize) -> io::Result<Self> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        conn.execute_batch(ACTOR_WAL_SCHEMA).map_err(sql_err)?;
        Ok(Self {
            wal: StdMutex::new(conn),
            sem: Arc::new(Semaphore::new(max_concurrency.max(1))),
            actors: Mutex::new(HashMap::new()),
        })
    }

    /// Spawns a local actor with its own isolated `SteeringChannel` and bounded concurrency permit.
    pub async fn spawn_actor<F, Fut>(
        &self,
        actor_id: impl Into<String>,
        session_id: impl Into<String>,
        workspace_dir: PathBuf,
        task_fn: F,
    ) -> io::Result<()>
    where
        F: FnOnce(ActorContext) -> Fut + Send + 'static,
        Fut: Future<Output = io::Result<String>> + Send + 'static,
    {
        let actor_id = actor_id.into();
        let session_id = session_id.into();
        let steering = Arc::new(SteeringChannel::new());
        let sem = Arc::clone(&self.sem);
        let ctx = ActorContext {
            actor_id: actor_id.clone(),
            session_id,
            workspace_dir,
            steering: Arc::clone(&steering),
        };
        let handle = tokio::spawn(async move {
            let _permit = sem
                .acquire_owned()
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "actor pool closed"))?;
            task_fn(ctx).await
        });
        let mut map = self.actors.lock().await;
        if map.contains_key(&actor_id) {
            handle.abort();
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("actor already running: {actor_id}"),
            ));
        }
        map.insert(actor_id, RunningActor { steering, handle });
        Ok(())
    }

    /// Delivers a real-time steering directive to an active local actor (`steer_agent`).
    pub async fn steer_actor(
        &self,
        actor_id: &str,
        text: impl Into<String>,
        priority: SteeringPriority,
    ) -> io::Result<u64> {
        let steering = {
            let map = self.actors.lock().await;
            map.get(actor_id)
                .map(|a| Arc::clone(&a.steering))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, format!("actor not found: {actor_id}"))
                })?
        };
        let item = steering
            .push(text.into(), priority, SteeringSource::Subagent)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        Ok(item.id)
    }

    /// Cancels a running local actor via its `SteeringChannel` soft-cancel signal.
    pub async fn cancel_actor(&self, actor_id: &str) -> io::Result<()> {
        let map = self.actors.lock().await;
        let actor = map.get(actor_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("actor not found: {actor_id}"))
        })?;
        actor.steering.request_cancel();
        Ok(())
    }

    /// Awaits completion of a spawned actor and removes it from the active map.
    pub async fn join_actor(&self, actor_id: &str) -> io::Result<String> {
        let running = self.actors.lock().await.remove(actor_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("actor not found: {actor_id}"))
        })?;
        running
            .handle
            .await
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("actor join error: {e}")))?
    }

    /// Persists a durable WAL checkpoint for an actor interrupt (validated `InterruptRequest`).
    pub fn suspend_to_wal(
        &self,
        actor_id: &str,
        workspace_dir: &Path,
        state_json: &str,
        req: &InterruptRequest,
    ) -> io::Result<ActorCheckpoint> {
        validate_mh::interrupt(req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let snap = req.snapshot_ref.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "WAL suspend requires a 64-hex snapshot_ref",
            )
        })?;
        let ts = now_ms();
        let conn = self.wal.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO actor_wal (actor_id, session_id, turn_id, workspace_dir, checkpoint, snapshot_ref, state_json, status, suspended_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'suspended', ?8)",
            params![
                actor_id,
                req.session_id,
                req.turn_id,
                workspace_dir.to_string_lossy().as_ref(),
                req.checkpoint,
                snap,
                state_json,
                ts as i64,
            ],
        )
        .map_err(sql_err)?;
        Ok(ActorCheckpoint {
            actor_id: actor_id.to_owned(),
            session_id: req.session_id.clone(),
            turn_id: req.turn_id.clone(),
            workspace_dir: workspace_dir.to_path_buf(),
            checkpoint: req.checkpoint.clone(),
            snapshot_ref: snap,
            state_json: state_json.to_owned(),
            status: "suspended".into(),
            suspended_at_ms: ts,
        })
    }

    /// Loads and marks a WAL checkpoint as resumed, emitting a contract-validated `InterruptResume`.
    pub fn resume_from_wal(
        &self,
        actor_id: &str,
        interrupt_id: &str,
        resumed_by: &str,
        inject_text: Option<String>,
    ) -> io::Result<(ActorCheckpoint, InterruptResume)> {
        let conn = self.wal.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(String, String, String, String, String, String, String, i64)> = conn
            .query_row(
                "SELECT session_id, turn_id, workspace_dir, checkpoint, snapshot_ref, state_json, status, suspended_at_ms FROM actor_wal WHERE actor_id = ?1",
                [actor_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()
            .map_err(sql_err)?;
        let Some((session_id, turn_id, ws_str, checkpoint, snapshot_ref, state_json, _status, suspended_ms)) =
            row
        else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no WAL checkpoint for actor {actor_id}"),
            ));
        };
        let resumed_ms = now_ms().max(suspended_ms as u64);
        let resume = InterruptResume {
            interrupt_id: interrupt_id.to_owned(),
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
            checkpoint: checkpoint.clone(),
            state_persisted: true,
            resumed_by: resumed_by.to_owned(),
            snapshot_ref: Some(snapshot_ref.clone()),
            suspended_at_ms: Some(suspended_ms as u64),
            resumed_at_ms: Some(resumed_ms),
            inject_text,
        };
        validate_mh::resume(&resume)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

        conn.execute(
            "UPDATE actor_wal SET status = 'resumed' WHERE actor_id = ?1",
            [actor_id],
        )
        .map_err(sql_err)?;
        Ok((
            ActorCheckpoint {
                actor_id: actor_id.to_owned(),
                session_id,
                turn_id,
                workspace_dir: PathBuf::from(ws_str),
                checkpoint,
                snapshot_ref,
                state_json,
                status: "resumed".into(),
                suspended_at_ms: suspended_ms as u64,
            },
            resume,
        ))
    }

    /// Cancels and aborts all active actors cleanly (zero leftover tasks).
    pub async fn shutdown(&self) {
        let drained: Vec<RunningActor> = self.actors.lock().await.drain().map(|(_, v)| v).collect();
        for actor in drained {
            actor.steering.request_cancel();
            actor.handle.abort();
            let _ = actor.handle.await;
        }
    }
}

fn sql_err(e: rusqlite::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Other, format!("sqlite error: {e}"))
}
