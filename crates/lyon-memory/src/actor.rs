use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use lyon_contracts::msghub_reme::{InterruptRequest, InterruptResume};
use lyon_contracts::steering::{SteeringItem, SteeringPriority};
use lyon_contracts::validate::msghub_rules as validate_mh;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use tokio::sync::{oneshot, watch, Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinHandle;

use crate::cas::now_ms;

const ACTOR_WAL_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS actor_wal (
    actor_id TEXT PRIMARY KEY,
    interrupt_id TEXT NOT NULL,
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

/// Lightweight local priority steering queue + CP1 soft-cancel flag for each Actor.
#[derive(Debug, Default)]
pub struct ActorSteering {
    cancelled: AtomicBool,
    seq: AtomicU64,
    queue: Mutex<VecDeque<SteeringItem>>,
}

impl ActorSteering {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, mut item: SteeringItem) {
        if item.seq.unwrap_or(0) == 0 {
            item.seq = Some(self.seq.fetch_add(1, Ordering::Relaxed) + 1);
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(item);
        let mut vec: Vec<SteeringItem> = q.drain(..).collect();
        vec.sort_by(|a, b| {
            priority_rank(b.priority)
                .cmp(&priority_rank(a.priority))
                .then_with(|| a.seq.cmp(&b.seq))
        });
        *q = vec.into();
    }

    pub fn pop(&self) -> Option<SteeringItem> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front()
    }

    pub fn drain_all(&self) -> Vec<SteeringItem> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

fn priority_rank(p: SteeringPriority) -> u8 {
    match p {
        SteeringPriority::UserSteer => 4,
        SteeringPriority::ApprovalOrQuestion => 3,
        SteeringPriority::LoopSteer => 2,
        SteeringPriority::FollowUp => 1,
    }
}

#[derive(Debug, Clone)]
pub struct ActorHandle {
    pub actor_id: String,
    pub workspace_dir: PathBuf,
    pub steering: Arc<ActorSteering>,
}

#[derive(Debug, Clone)]
pub struct ActorCheckpoint {
    pub actor_id: String,
    pub interrupt_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub workspace_dir: PathBuf,
    pub checkpoint: String,
    pub snapshot_ref: String,
    pub state_json: String,
    pub status: String,
    pub suspended_at_ms: u64,
}

struct RunningActor {
    steering: Arc<ActorSteering>,
    handle: Option<JoinHandle<()>>,
    result_rx: Option<oneshot::Receiver<io::Result<String>>>,
}

#[derive(Default)]
struct ActorRegistry {
    closed: bool,
    shutdown_started: bool,
    actors: HashMap<String, RunningActor>,
}

/// Ultra-lightweight local Tokio Actor pool (zero Kafka/NATS/K8s/multi-tenant overhead).
/// Enforces bounded concurrency, atomic ID reservation + closed-state lifecycle safety,
/// isolated workspace directory per actor, per-actor `ActorSteering`, and SQLite WAL
/// suspend/resume with strict `interrupt_id` + single-use transactional binding.
pub struct LocalActorPool {
    max_concurrency: usize,
    slots: Arc<Semaphore>,
    registry: Arc<AsyncMutex<ActorRegistry>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    wal: Mutex<Connection>,
}

/// One `actor_wal` row as read by `LocalActorPool::resume_from_wal`.
type ActorWalRow = (String, String, String, String, String, String, String, String, i64);

impl LocalActorPool {
    pub fn open(wal_db_path: &Path, max_concurrency: usize) -> io::Result<Self> {
        if let Some(parent) = wal_db_path.parent()
            && !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        let conn = Connection::open(wal_db_path).map_err(sql_err)?;
        conn.pragma_update(None, "journal_mode", "WAL").map_err(sql_err)?;
        conn.pragma_update(None, "synchronous", "FULL").map_err(sql_err)?;
        conn.execute_batch(ACTOR_WAL_SCHEMA).map_err(sql_err)?;
        ensure_actor_wal_migrations(&conn);
        let cap = max_concurrency.max(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Ok(Self {
            max_concurrency: cap,
            slots: Arc::new(Semaphore::new(cap)),
            registry: Arc::new(AsyncMutex::new(ActorRegistry::default())),
            shutdown_tx,
            shutdown_rx,
            wal: Mutex::new(conn),
        })
    }

    pub fn open_in_memory(max_concurrency: usize) -> io::Result<Self> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        conn.execute_batch(ACTOR_WAL_SCHEMA).map_err(sql_err)?;
        ensure_actor_wal_migrations(&conn);
        let cap = max_concurrency.max(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Ok(Self {
            max_concurrency: cap,
            slots: Arc::new(Semaphore::new(cap)),
            registry: Arc::new(AsyncMutex::new(ActorRegistry::default())),
            shutdown_tx,
            shutdown_rx,
            wal: Mutex::new(conn),
        })
    }

    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    /// Spawns a bounded local actor with its own isolated `workspace_dir` and `ActorSteering`.
    /// Atomically reserves `actor_id` BEFORE spawning and rejects new spawns after `shutdown()`.
    pub async fn spawn_actor<F, Fut>(
        &self,
        actor_id: impl Into<String>,
        workspace_dir: impl Into<PathBuf>,
        task_fn: F,
    ) -> io::Result<ActorHandle>
    where
        F: FnOnce(ActorHandle) -> Fut + Send + 'static,
        Fut: Future<Output = io::Result<String>> + Send + 'static,
    {
        let actor_id = actor_id.into();
        let workspace_dir = workspace_dir.into();
        let steering = Arc::new(ActorSteering::new());
        let (tx, rx) = oneshot::channel();

        let handle_arg = ActorHandle {
            actor_id: actor_id.clone(),
            workspace_dir: workspace_dir.clone(),
            steering: Arc::clone(&steering),
        };
        let slots = Arc::clone(&self.slots);
        let task_handle_arg = handle_arg.clone();

        // Hold registry mutex continuously across closed check, ID check, tokio::spawn (O(1) non-blocking),
        // and JoinHandle installation so shutdown() can NEVER observe a live task without its JoinHandle!
        let mut reg = self.registry.lock().await;
        if reg.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "actor pool is shut down; refusing new spawn",
            ));
        }
        if reg.actors.contains_key(&actor_id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("actor {actor_id} already exists"),
            ));
        }

        let join = tokio::spawn(async move {
            let permit = match slots.acquire_owned().await {
                Ok(p) => p,
                Err(_) => {
                    let _ = tx.send(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "actor pool semaphore closed",
                    )));
                    return;
                }
            };
            let res = task_fn(task_handle_arg).await;
            drop(permit);
            let _ = tx.send(res);
        });

        reg.actors.insert(
            actor_id,
            RunningActor {
                steering,
                handle: Some(join),
                result_rx: Some(rx),
            },
        );
        drop(reg);

        Ok(handle_arg)
    }

    /// Sends a steering item (e.g., UserSteer / FollowUp) to an active actor.
    pub async fn steer_actor(&self, actor_id: &str, item: SteeringItem) -> io::Result<()> {
        let reg = self.registry.lock().await;
        let actor = reg.actors.get(actor_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("actor {actor_id} not found"))
        })?;
        actor.steering.push(item);
        Ok(())
    }

    /// Triggers CP1 soft-cancel on an active actor.
    pub async fn cancel_actor(&self, actor_id: &str) -> io::Result<()> {
        let reg = self.registry.lock().await;
        let actor = reg.actors.get(actor_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("actor {actor_id} not found"))
        })?;
        actor.steering.request_cancel();
        Ok(())
    }

    /// Awaits a spawned actor's completion while keeping it tracked in the registry so
    /// `shutdown()` can always cancel and await it if shutdown occurs concurrently.
    pub async fn join_actor(&self, actor_id: &str) -> io::Result<String> {
        let rx = {
            let mut reg = self.registry.lock().await;
            let entry = reg.actors.get_mut(actor_id).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("actor {actor_id} not found"))
            })?;
            entry.result_rx.take().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("actor {actor_id} is already being joined"),
                )
            })?
        };

        let result = match rx.await {
            Ok(inner) => inner,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("actor {actor_id} was cancelled/aborted before completing"),
            )),
        };

        // Remove entry and join task handle cleanly ONLY AFTER task has finished.
        let handle = {
            let mut reg = self.registry.lock().await;
            reg.actors.remove(actor_id).and_then(|e| e.handle)
        };
        if let Some(h) = handle {
            let _ = h.await;
        }
        result
    }

    /// Persists an actor's suspended state to the SQLite WAL bound to `req.interrupt_id`,
    /// validated against `msghub_reme::InterruptRequest`.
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
            "INSERT OR REPLACE INTO actor_wal (actor_id, interrupt_id, session_id, turn_id, workspace_dir, checkpoint, snapshot_ref, state_json, status, suspended_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'suspended', ?9)",
            params![
                actor_id,
                req.interrupt_id,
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
            interrupt_id: req.interrupt_id.clone(),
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

    /// Atomically resumes a suspended WAL checkpoint bound to `interrupt_id`, failing closed on
    /// wrong `interrupt_id` OR replay (`status != 'suspended'`), emitting a validated `InterruptResume`.
    pub fn resume_from_wal(
        &self,
        actor_id: &str,
        interrupt_id: &str,
        resumed_by: &str,
        inject_text: Option<String>,
    ) -> io::Result<(ActorCheckpoint, InterruptResume)> {
        let mut conn = self.wal.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let row: Option<ActorWalRow> = tx
            .query_row(
                "SELECT interrupt_id, session_id, turn_id, workspace_dir, checkpoint, snapshot_ref, state_json, status, suspended_at_ms FROM actor_wal WHERE actor_id = ?1",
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
                        r.get(8)?,
                    ))
                },
            )
            .optional()
            .map_err(sql_err)?;
        let Some((
            stored_interrupt_id,
            session_id,
            turn_id,
            ws_str,
            checkpoint,
            snapshot_ref,
            state_json,
            status,
            suspended_ms,
        )) = row
        else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no WAL checkpoint for actor {actor_id}"),
            ));
        };
        if stored_interrupt_id != interrupt_id {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "interrupt_id mismatch for actor {actor_id}: expected {stored_interrupt_id}, got {interrupt_id}"
                ),
            ));
        }
        if status != "suspended" {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "WAL checkpoint for actor {actor_id} ({interrupt_id}) already transitioned (status={status}); replay refused"
                ),
            ));
        }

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

        let updated = tx
            .execute(
                "UPDATE actor_wal SET status = 'resumed' WHERE actor_id = ?1 AND interrupt_id = ?2 AND status = 'suspended'",
                params![actor_id, interrupt_id],
            )
            .map_err(sql_err)?;
        if updated != 1 {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("concurrent WAL resume conflict for actor {actor_id}"),
            ));
        }
        tx.commit().map_err(sql_err)?;

        Ok((
            ActorCheckpoint {
                actor_id: actor_id.to_owned(),
                interrupt_id: stored_interrupt_id,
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

    /// Closes the pool (rejecting any new spawns), closes the semaphore, and cancels/aborts/awaits
    /// all live actors cleanly. Concurrent `shutdown()` callers share a completion barrier so NO
    /// caller returns until every live actor has finished exiting!
    pub async fn shutdown(&self) {
        self.slots.close();
        let (is_leader, drained): (bool, Vec<RunningActor>) = {
            let mut reg = self.registry.lock().await;
            reg.closed = true;
            if !reg.shutdown_started {
                reg.shutdown_started = true;
                (true, reg.actors.drain().map(|(_, v)| v).collect())
            } else {
                (false, Vec::new())
            }
        };
        if is_leader {
            // Pass 1: signal CP1 cancel + abort on EVERY live actor immediately so none wait
            // behind another handle's await.
            let mut handles = Vec::with_capacity(drained.len());
            for actor in drained {
                actor.steering.request_cancel();
                if let Some(h) = actor.handle {
                    h.abort();
                    handles.push(h);
                }
            }
            // Pass 2: await every aborted handle to completion, then release barrier.
            for h in handles {
                let _ = h.await;
            }
            let _ = self.shutdown_tx.send(true);
        } else {
            let mut rx = self.shutdown_rx.clone();
            let _ = rx.wait_for(|done| *done).await;
        }
    }
}

fn ensure_actor_wal_migrations(conn: &Connection) {
    let _ = conn.execute(
        "ALTER TABLE actor_wal ADD COLUMN interrupt_id TEXT NOT NULL DEFAULT ''",
        [],
    );
}

fn sql_err(e: rusqlite::Error) -> io::Error {
    io::Error::other(format!("sqlite error: {e}"))
}
