//! Production ACP / JSON-RPC 2.0 session handler for `lyon --acp`.
//!
//! Backs every JSON-RPC method with real Lyon subsystems:
//! - SQLite `Store` persistence + atomic checkpoint `session/rewind`
//! - Real `Engine` turns (`cancellable_job`) with live `SteeringChannel` mid-turn steering
//! - Real `Approval` / `Question` oneshot resolution (fail-closed on unknown/mismatched IDs)
//! - Real per-session follow-up queue, `ToolRouter`, and strict `plugins.lock.json` reader.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use lyon_contracts::desktop::RiskLevel;
use lyon_contracts::steering as contract_steering;
use lyon_contracts::tool_router::{ToolCluster, ToolDescriptor};
use lyon_core::tool_router::ToolRouter;
use lyon_protocol::acp_jsonrpc::{
    AnswerCommand, ApproveCommand, CancelCommand, FollowUpCommand, RewindCommand, SteerCommand,
    SubmitCommand,
};
use lyon_protocol::tool_router::{ToolRouteRequest, ToolRouteResponse};
use lyon_server::{AcpServer, RpcError, SessionHandler};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::engine::{
    self, Approval, ApprovalReply, Decision, Engine, Question, SteeringChannel, SteeringPriority,
    SteeringSource,
};
use crate::model::Model;
use crate::permissions::Permissions;
use crate::plugins;
use crate::progress::Event;
use crate::store::Store;
use crate::tools::Tools;

struct ActiveTurn {
    turn_id: String,
    steering: SteeringChannel,
    engine_job: Option<Engine>,
    running: bool,
    cancelled: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

struct CheckpointRecord {
    node_id: String,
    turn_id: String,
    message_count: usize,
}

struct PendingApproval {
    session_id: String,
    turn_id: String,
    tool: String,
    reply: Option<ApprovalReply>,
}

struct PendingQuestion {
    session_id: String,
    turn_id: String,
    reply: Option<oneshot::Sender<Option<String>>>,
}

#[derive(Default)]
struct AcpRuntimeState {
    session_store_ids: HashMap<String, String>,
    active_turns: HashMap<String, ActiveTurn>,
    followups: HashMap<String, VecDeque<String>>,
    checkpoints: HashMap<String, Vec<CheckpointRecord>>,
    pending_approvals: HashMap<String, PendingApproval>,
    pending_questions: HashMap<String, PendingQuestion>,
    next_cp_seq: u64,
    next_req_seq: u64,
}

impl AcpRuntimeState {
    fn alloc_checkpoint_id(&mut self) -> String {
        self.next_cp_seq += 1;
        format!("cp_{}", self.next_cp_seq)
    }

    fn alloc_request_id(&mut self, prefix: &str) -> String {
        self.next_req_seq += 1;
        format!("{prefix}_{}", self.next_req_seq)
    }

    /// Finalizes one finished turn. The completed entry is removed so the `Engine`
    /// (and with it the pinned `Tools`/`Dir` FDs and HTTP client) is dropped at
    /// completion instead of being retained in `active_turns` forever. A stale
    /// completion of an already-replaced turn leaves the current turn untouched.
    fn finish_turn(&mut self, session_id: &str, turn_id: &str, cancelled: bool) -> Option<String> {
        if !self
            .active_turns
            .get(session_id)
            .is_some_and(|a| a.turn_id == turn_id)
        {
            return None;
        }
        self.active_turns.remove(session_id);
        self.pending_approvals
            .retain(|_, p| !(p.session_id == session_id && p.turn_id == turn_id));
        self.pending_questions
            .retain(|_, p| !(p.session_id == session_id && p.turn_id == turn_id));
        if cancelled {
            return None;
        }
        let next = self
            .followups
            .get_mut(session_id)
            .and_then(VecDeque::pop_front);
        if self
            .followups
            .get(session_id)
            .is_some_and(VecDeque::is_empty)
        {
            self.followups.remove(session_id);
        }
        next
    }
}

pub(crate) struct LyonAcpHandler {
    rt: tokio::runtime::Handle,
    store: Store,
    db_path: PathBuf,
    model: Option<Model>,
    permissions: Permissions,
    router: ToolRouter,
    denied_tools: Vec<String>,
    state: Arc<Mutex<AcpRuntimeState>>,
    event_tx: mpsc::UnboundedSender<(String, Value)>,
}

impl LyonAcpHandler {
    pub(crate) fn new(
        rt: tokio::runtime::Handle,
        store: Store,
        db_path: PathBuf,
        model: Option<Model>,
        permissions: Permissions,
        event_tx: mpsc::UnboundedSender<(String, Value)>,
    ) -> Self {
        let defaults = [
            ("read_file", ToolCluster::Codeintel, RiskLevel::SafeRead),
            ("edit_file", ToolCluster::Codeintel, RiskLevel::ReversibleUi),
            ("write_file", ToolCluster::Codeintel, RiskLevel::ReversibleUi),
            ("grep_search", ToolCluster::Codeintel, RiskLevel::SafeRead),
            ("find_files", ToolCluster::Codeintel, RiskLevel::SafeRead),
            ("list_dir", ToolCluster::Codeintel, RiskLevel::SafeRead),
            ("shell", ToolCluster::SystemDocs, RiskLevel::IrreversibleCommit),
            ("update_tasks", ToolCluster::SystemDocs, RiskLevel::SafeRead),
            ("desktop_observe", ToolCluster::Desktop, RiskLevel::SafeRead),
            ("desktop_act", ToolCluster::Desktop, RiskLevel::IrreversibleCommit),
            ("browser", ToolCluster::Browser, RiskLevel::SafeRead),
            ("web_search", ToolCluster::Browser, RiskLevel::SafeRead),
        ];
        let descriptors = defaults
            .into_iter()
            .map(|(name, cluster, risk)| ToolDescriptor {
                name: name.to_owned(),
                cluster,
                description: Some(format!("lyon built-in tool {name}")),
                risk,
                cost_ms: 10,
                input_schema: None,
                requires_approval: Some(matches!(risk, RiskLevel::IrreversibleCommit)),
                plugin: None,
            })
            .collect();
        Self {
            rt,
            store,
            db_path,
            model,
            permissions,
            router: ToolRouter::new(descriptors),
            denied_tools: Vec::new(),
            state: Arc::new(Mutex::new(AcpRuntimeState::default())),
            event_tx,
        }
    }

    fn ensure_store_session(&self, session_id: &str) -> Result<String, RpcError> {
        {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.session_store_ids.get(session_id) {
                return Ok(existing.clone());
            }
        }
        let store = self.store.clone();
        let sid_owned = session_id.to_owned();
        let store_id = tokio::task::block_in_place(|| {
            self.rt.block_on(async move {
                if store.load(&sid_owned).await.is_ok() {
                    Ok(sid_owned)
                } else {
                    store.create(&format!("acp:{sid_owned}")).await
                }
            })
        })
        .map_err(|e| RpcError::internal(format!("failed to open SQLite session: {e}")))?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .session_store_ids
            .insert(session_id.to_owned(), store_id.clone());
        Ok(store_id)
    }

    fn snapshot_count(&self, store_id: &str) -> Result<usize, RpcError> {
        let store = self.store.clone();
        let sid = store_id.to_owned();
        tokio::task::block_in_place(|| {
            self.rt
                .block_on(async move { store.snapshot(&sid).await.map(|(rev, _)| rev.count) })
        })
        .map_err(|e| RpcError::internal(format!("failed to snapshot SQLite session: {e}")))
    }

    fn map_priority(p: Option<contract_steering::SteeringPriority>) -> SteeringPriority {
        match p {
            Some(contract_steering::SteeringPriority::FollowUp) => SteeringPriority::FollowUp,
            Some(contract_steering::SteeringPriority::LoopSteer) => SteeringPriority::LoopSteer,
            Some(contract_steering::SteeringPriority::ApprovalOrQuestion) => {
                SteeringPriority::ApprovalOrQuestion
            }
            Some(contract_steering::SteeringPriority::UserSteer) | None => {
                SteeringPriority::UserSteer
            }
        }
    }

    fn map_source(s: Option<contract_steering::SteeringSource>) -> SteeringSource {
        match s {
            Some(contract_steering::SteeringSource::Terminal) => SteeringSource::Terminal,
            Some(contract_steering::SteeringSource::Voice) => SteeringSource::Voice,
            Some(contract_steering::SteeringSource::Subagent) => SteeringSource::Subagent,
            Some(contract_steering::SteeringSource::System) => SteeringSource::System,
            Some(contract_steering::SteeringSource::Broker)
            | Some(contract_steering::SteeringSource::Sharing)
            | Some(contract_steering::SteeringSource::Acp)
            | None => SteeringSource::Broker,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_engine_turn(
        &self,
        session_id: String,
        store_id: String,
        turn_id: String,
        checkpoint_id: String,
        prompt: String,
        cwd: Option<String>,
        model: Model,
    ) -> Result<(), RpcError> {
        let workdir = match cwd {
            Some(ref raw) if !raw.trim().is_empty() => PathBuf::from(raw),
            _ => std::env::current_dir()
                .map_err(|e| RpcError::internal(format!("resolve cwd: {e}")))?,
        };
        let tools = Tools::new(&workdir, true, true)
            .map_err(|e| RpcError::invalid_params(format!("invalid cwd: {e}")))?;
        let (app_tx, mut app_rx) = mpsc::channel::<Approval>(16);
        let (q_tx, mut q_rx) = mpsc::channel::<Question>(16);
        let engine = Engine::new(model, self.store.clone(), Some(tools.clone()), 4)
            .map_err(|e| RpcError::internal(format!("init engine: {e}")))?
            .local(tools)
            .with_permissions(self.permissions)
            .with_approvals(app_tx)
            .with_questions(q_tx);
        let job = engine.cancellable_job();
        let steering = job.steering().clone();
        let cancelled = Arc::new(AtomicBool::new(false));

        // Approval watcher scoped to this session/turn.
        let state_app = Arc::clone(&self.state);
        let ev_app = self.event_tx.clone();
        let sid_app = session_id.clone();
        let tid_app = turn_id.clone();
        self.rt.spawn(async move {
            while let Some(approval) = app_rx.recv().await {
                let req_id = {
                    let mut guard = state_app.lock().unwrap_or_else(|e| e.into_inner());
                    let id = guard.alloc_request_id("apr");
                    guard.pending_approvals.insert(
                        id.clone(),
                        PendingApproval {
                            session_id: sid_app.clone(),
                            turn_id: tid_app.clone(),
                            tool: approval.name.clone(),
                            reply: Some(approval.reply),
                        },
                    );
                    id
                };
                let _ = ev_app.send((
                    "approval_requested".to_owned(),
                    json!({
                        "session_id": sid_app,
                        "turn_id": tid_app,
                        "request_id": req_id,
                        "tool": approval.name,
                        "summary": approval.summary,
                    }),
                ));
            }
        });

        // Question watcher scoped to this session/turn.
        let state_q = Arc::clone(&self.state);
        let ev_q = self.event_tx.clone();
        let sid_q = session_id.clone();
        let tid_q = turn_id.clone();
        self.rt.spawn(async move {
            while let Some(question) = q_rx.recv().await {
                let req_id = {
                    let mut guard = state_q.lock().unwrap_or_else(|e| e.into_inner());
                    let id = guard.alloc_request_id("qst");
                    guard.pending_questions.insert(
                        id.clone(),
                        PendingQuestion {
                            session_id: sid_q.clone(),
                            turn_id: tid_q.clone(),
                            reply: Some(question.reply),
                        },
                    );
                    id
                };
                let _ = ev_q.send((
                    "question_requested".to_owned(),
                    json!({
                        "session_id": sid_q,
                        "turn_id": tid_q,
                        "request_id": req_id,
                        "question": question.question,
                        "options": question.options,
                        "multi": question.multi,
                    }),
                ));
            }
        });

        let (prog_tx, mut prog_rx) = mpsc::channel::<Event>(256);
        let ev_prog = self.event_tx.clone();
        let sid_prog = session_id.clone();
        let tid_prog = turn_id.clone();
        let forwarder = self.rt.spawn(async move {
            while let Some(ev) = prog_rx.recv().await {
                match ev {
                    Event::Delta(delta) => {
                        let _ = ev_prog.send((
                            "text_delta".to_owned(),
                            json!({
                                "session_id": sid_prog,
                                "turn_id": tid_prog,
                                "delta": delta,
                            }),
                        ));
                    }
                    Event::ToolStart {
                        call_id,
                        name,
                        title,
                    } => {
                        let _ = ev_prog.send((
                            "tool_start".to_owned(),
                            json!({
                                "session_id": sid_prog,
                                "turn_id": tid_prog,
                                "call_id": call_id,
                                "tool": name,
                                "title": title,
                            }),
                        ));
                    }
                    Event::ToolEnd {
                        call_id,
                        name,
                        ok,
                        summary,
                        ..
                    } => {
                        let _ = ev_prog.send((
                            "tool_end".to_owned(),
                            json!({
                                "session_id": sid_prog,
                                "turn_id": tid_prog,
                                "call_id": call_id,
                                "tool": name,
                                "ok": ok,
                                "summary": summary,
                            }),
                        ));
                    }
                    Event::Steered {
                        checkpoint,
                        text,
                        mode,
                        skipped_tools,
                        queue_depth_after,
                        ..
                    } => {
                        let _ = ev_prog.send((
                            "steer_delivered".to_owned(),
                            json!({
                                "session_id": sid_prog,
                                "turn_id": tid_prog,
                                "checkpoint": checkpoint,
                                "text": text,
                                "mode": mode,
                                "skipped_tools": skipped_tools,
                                "queue_depth_after": queue_depth_after,
                            }),
                        ));
                    }
                    _ => {}
                }
            }
        });

        // Pre-register the active turn BEFORE spawning the engine task and gate execution
        // behind a oneshot start barrier so ultra-fast completion can NEVER race registration.
        let (start_tx, start_rx) = oneshot::channel::<()>();
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_turns.insert(
                session_id.clone(),
                ActiveTurn {
                    turn_id: turn_id.clone(),
                    steering,
                    engine_job: Some(job.clone()),
                    running: true,
                    cancelled: Arc::clone(&cancelled),
                    task: None,
                },
            );
        }

        let job_run = job;
        let state_run = Arc::clone(&self.state);
        let ev_run = self.event_tx.clone();
        let sid_run = session_id.clone();
        let tid_run = turn_id.clone();
        let store_id_run = store_id;
        let cp_run = checkpoint_id;
        let cancelled_run = cancelled;
        let handle = self.rt.spawn(async move {
            // Wait until the registration + task handle commit is finalized.
            if start_rx.await.is_err() {
                return;
            }
            let res = job_run
                .answer(&store_id_run, &prompt, prog_tx)
                .await;
            let _ = forwarder.await;

            let next_followup = {
                let mut guard = state_run.lock().unwrap_or_else(|e| e.into_inner());
                guard.finish_turn(
                    &sid_run,
                    &tid_run,
                    cancelled_run.load(Ordering::Acquire),
                )
            };

            match res {
                Ok(reply) => {
                    let _ = ev_run.send((
                        "turn_completed".to_owned(),
                        json!({
                            "session_id": sid_run,
                            "turn_id": tid_run,
                            "checkpoint_id": cp_run,
                            "reply": reply,
                            "next_followup": next_followup,
                        }),
                    ));
                }
                Err(err) => {
                    let event_name = if cancelled_run.load(Ordering::Acquire) {
                        "turn_cancelled"
                    } else {
                        "turn_failed"
                    };
                    let _ = ev_run.send((
                        event_name.to_owned(),
                        json!({
                            "session_id": sid_run,
                            "turn_id": tid_run,
                            "checkpoint_id": cp_run,
                            "error": err.to_string(),
                        }),
                    ));
                }
            }
        });

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = guard.active_turns.get_mut(&session_id)
                && active.turn_id == turn_id {
                    active.task = Some(handle);
                }
        }
        let _ = start_tx.send(());
        Ok(())
    }
}

impl SessionHandler for LyonAcpHandler {
    fn initialize(&mut self, _params: Option<&Value>) -> Result<Value, RpcError> {
        Ok(json!({
            "protocol_version": 1,
            "server": {"name": "lyon", "version": env!("CARGO_PKG_VERSION")},
            "mode": if self.model.is_some() { "engine" } else { "store_only" },
            "db_path": self.db_path.to_string_lossy(),
            "capabilities": {
                "prompt": true,
                "steer": true,
                "followup": true,
                "approve": true,
                "answer": true,
                "cancel": true,
                "rewind": true,
                "tools_route": true,
                "plugins": true
            }
        }))
    }

    fn submit(&mut self, cmd: SubmitCommand) -> Result<Value, RpcError> {
        {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .active_turns
                .get(&cmd.session_id)
                .is_some_and(|t| t.running)
            {
                return Err(RpcError::invalid_params(
                    "session already has a running turn; use session/steer or session/followup",
                ));
            }
        }

        let store_id = self.ensure_store_session(&cmd.session_id)?;
        let pre_count = self.snapshot_count(&store_id)?;
        let turn_id = format!("turn_{}", engine::next_attempt());
        let checkpoint_id = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let cp = guard.alloc_checkpoint_id();
            guard
                .checkpoints
                .entry(cmd.session_id.clone())
                .or_default()
                .push(CheckpointRecord {
                    node_id: cp.clone(),
                    turn_id: turn_id.clone(),
                    message_count: pre_count,
                });
            cp
        };

        if let Some(model) = self.model.clone() {
            self.spawn_engine_turn(
                cmd.session_id.clone(),
                store_id.clone(),
                turn_id.clone(),
                checkpoint_id.clone(),
                cmd.prompt,
                cmd.cwd,
                model,
            )?;
            Ok(json!({
                "accepted": true,
                "mode": "engine",
                "session_id": cmd.session_id,
                "store_session_id": store_id,
                "turn_id": turn_id,
                "checkpoint_id": checkpoint_id,
            }))
        } else {
            // Store-only mode: persist the user turn directly into SQLite and keep a live
            // SteeringChannel bound to `turn_id` so steer/followup/cancel/rewind are exercised
            // against real SQLite + SteeringChannel state without requiring a remote LLM.
            let store = self.store.clone();
            let sid = store_id.clone();
            let prompt_msg = json!({"role": "user", "content": cmd.prompt});
            tokio::task::block_in_place(|| {
                self.rt.block_on(async move {
                    let (rev, _) = store.snapshot(&sid).await?;
                    store.save(&sid, rev, &[prompt_msg]).await
                })
            })
            .map_err(|e| RpcError::internal(format!("persist prompt: {e}")))?;

            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_turns.insert(
                cmd.session_id.clone(),
                ActiveTurn {
                    turn_id: turn_id.clone(),
                    steering: SteeringChannel::from_env(),
                    engine_job: None,
                    running: false,
                    cancelled: Arc::new(AtomicBool::new(false)),
                    task: None,
                },
            );
            Ok(json!({
                "accepted": true,
                "mode": "store_only",
                "session_id": cmd.session_id,
                "store_session_id": store_id,
                "turn_id": turn_id,
                "checkpoint_id": checkpoint_id,
                "persisted": true,
            }))
        }
    }

    fn steer(&mut self, cmd: SteerCommand) -> Result<Value, RpcError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let active = guard.active_turns.get(&cmd.session_id).ok_or_else(|| {
            RpcError::invalid_params(format!("no active turn for session '{}'", cmd.session_id))
        })?;
        if active.turn_id != cmd.turn_id {
            return Err(RpcError::invalid_params(format!(
                "turn_id mismatch: expected '{}', got '{}'",
                active.turn_id, cmd.turn_id
            )));
        }
        let item = active
            .steering
            .push_with_priority(
                cmd.text,
                Self::map_priority(cmd.priority),
                Self::map_source(cmd.source),
            )
            .map_err(RpcError::invalid_params)?;
        Ok(json!({
            "applied": true,
            "session_id": cmd.session_id,
            "turn_id": cmd.turn_id,
            "steering_id": item.id,
        }))
    }

    fn follow_up(&mut self, cmd: FollowUpCommand) -> Result<Value, RpcError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let queue = guard.followups.entry(cmd.session_id.clone()).or_default();
        if queue.len() >= 32 {
            return Err(RpcError::invalid_params("followup queue full (max 32)"));
        }
        queue.push_back(cmd.text);
        let depth = queue.len();
        Ok(json!({
            "queued": true,
            "session_id": cmd.session_id,
            "queue_depth": depth,
        }))
    }

    fn approve(&mut self, cmd: ApproveCommand) -> Result<Value, RpcError> {
        let decision = match cmd.decision.as_str() {
            "allow" => Decision::Once,
            "always" => Decision::Always,
            "deny" => Decision::Deny,
            other => {
                return Err(RpcError::invalid_params(format!(
                    "unsupported approval decision: {other}"
                )));
            }
        };
        let pending = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let matches_session = guard
                .pending_approvals
                .get(&cmd.request_id)
                .is_some_and(|p| p.session_id == cmd.session_id);
            if !matches_session {
                return Err(RpcError::invalid_params(format!(
                    "no pending approval '{}' for session '{}'",
                    cmd.request_id, cmd.session_id
                )));
            }
            guard.pending_approvals.remove(&cmd.request_id)
        };
        let mut pending = pending.expect("checked pending approval");
        let reply = pending
            .reply
            .take()
            .ok_or_else(|| RpcError::invalid_params("approval already resolved"))?;
        reply
            .send(decision)
            .map_err(|e| RpcError::internal(format!("deliver approval decision: {e}")))?;
        Ok(json!({
            "resolved": true,
            "session_id": cmd.session_id,
            "request_id": cmd.request_id,
            "tool": pending.tool,
            "decision": cmd.decision,
            "allow_raw": cmd.allow_raw.unwrap_or(false),
        }))
    }

    fn answer(&mut self, cmd: AnswerCommand) -> Result<Value, RpcError> {
        if cmd.answers.is_empty() || cmd.answers.iter().any(|a| a.trim().is_empty()) {
            return Err(RpcError::invalid_params(
                "answers must contain at least one non-empty string",
            ));
        }
        let pending = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let matches_session = guard
                .pending_questions
                .get(&cmd.request_id)
                .is_some_and(|p| p.session_id == cmd.session_id);
            if !matches_session {
                return Err(RpcError::invalid_params(format!(
                    "no pending question '{}' for session '{}'",
                    cmd.request_id, cmd.session_id
                )));
            }
            guard.pending_questions.remove(&cmd.request_id)
        };
        let mut pending = pending.expect("checked pending question");
        let reply = pending
            .reply
            .take()
            .ok_or_else(|| RpcError::invalid_params("question already answered"))?;
        let joined = cmd.answers.join("\n");
        reply
            .send(Some(joined))
            .map_err(|_| RpcError::internal("question waiter closed before answer arrived"))?;
        Ok(json!({
            "answered": true,
            "session_id": cmd.session_id,
            "request_id": cmd.request_id,
            "answer_count": cmd.answers.len(),
        }))
    }

    fn cancel(&mut self, cmd: CancelCommand) -> Result<Value, RpcError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.active_turns.get_mut(&cmd.session_id) else {
            if let Some(tid) = cmd.turn_id {
                return Err(RpcError::invalid_params(format!(
                    "no active turn '{}' for session '{}'",
                    tid, cmd.session_id
                )));
            }
            return Ok(json!({
                "cancelled": false,
                "session_id": cmd.session_id,
                "reason": "no_active_turn",
            }));
        };
        if let Some(ref tid) = cmd.turn_id
            && &active.turn_id != tid {
                return Err(RpcError::invalid_params(format!(
                    "turn_id mismatch: active '{}', requested '{}'",
                    active.turn_id, tid
                )));
            }
        let turn_id = active.turn_id.clone();
        active.cancelled.store(true, Ordering::Release);
        active.steering.close();
        if let Some(job) = active.engine_job.take() {
            let _ = job.try_cancel();
        }
        active.task = None;
        active.running = false;
        guard
            .pending_approvals
            .retain(|_, p| p.session_id != cmd.session_id);
        guard
            .pending_questions
            .retain(|_, p| p.session_id != cmd.session_id);
        Ok(json!({
            "cancelled": true,
            "session_id": cmd.session_id,
            "turn_id": turn_id,
        }))
    }

    fn rewind(&mut self, cmd: RewindCommand) -> Result<Value, RpcError> {
        let (store_id, target_count, target_turn_id, cp_idx) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .active_turns
                .get(&cmd.session_id)
                .is_some_and(|t| t.running)
            {
                return Err(RpcError::invalid_params(
                    "cannot rewind while a turn is running; cancel it first",
                ));
            }
            let store_id = guard
                .session_store_ids
                .get(&cmd.session_id)
                .cloned()
                .ok_or_else(|| {
                    RpcError::invalid_params(format!("unknown session '{}'", cmd.session_id))
                })?;
            let cps = guard.checkpoints.get(&cmd.session_id).ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "no checkpoints recorded for session '{}'",
                    cmd.session_id
                ))
            })?;
            let idx = cps
                .iter()
                .position(|c| c.node_id == cmd.node_id)
                .ok_or_else(|| {
                    RpcError::invalid_params(format!(
                        "unknown checkpoint node_id '{}' for session '{}'",
                        cmd.node_id, cmd.session_id
                    ))
                })?;
            (store_id, cps[idx].message_count, cps[idx].turn_id.clone(), idx)
        };

        let store = self.store.clone();
        let sid = store_id.clone();
        let restored = tokio::task::block_in_place(|| {
            self.rt
                .block_on(async move { store.truncate_to(&sid, target_count).await })
        })
        .map_err(|e| RpcError::internal(format!("rewind SQLite session: {e}")))?;

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cps) = guard.checkpoints.get_mut(&cmd.session_id) {
                cps.truncate(cp_idx + 1);
            }
            if let Some(active) = guard.active_turns.get_mut(&cmd.session_id) {
                active.steering.close();
            }
            guard.active_turns.remove(&cmd.session_id);
        }

        Ok(json!({
            "rewound": true,
            "session_id": cmd.session_id,
            "node_id": cmd.node_id,
            "turn_id": target_turn_id,
            "restored_messages": restored,
            "restore_files": cmd.restore_files.unwrap_or(false),
        }))
    }

    fn tools_route(&mut self, req: ToolRouteRequest) -> Result<ToolRouteResponse, RpcError> {
        lyon_server::route_tools(&self.router, &req, &self.denied_tools)
    }

    fn plugins_list(&mut self) -> Result<Value, RpcError> {
        let Ok(root) = plugins::plugins_root() else {
            return Ok(json!({ "plugins": [] }));
        };
        let lockfile = plugins::load_lockfile_strict(&root)
            .map_err(|e| RpcError::internal(format!("plugins.lock.json error: {e}")))?;
        let entries: Vec<Value> = lockfile
            .plugins
            .values()
            .map(|p| {
                json!({
                    "name": p.name,
                    "version": p.version,
                    "commit": p.commit,
                    "sha256": p.sha256,
                    "enabled": p.enabled,
                })
            })
            .collect();
        Ok(json!({ "plugins": entries }))
    }

    fn shutdown(&mut self) {
        let tasks: Vec<JoinHandle<()>> = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending_approvals.clear();
            guard.pending_questions.clear();
            guard
                .active_turns
                .values_mut()
                .filter_map(|active| {
                    active.cancelled.store(true, Ordering::Release);
                    active.steering.close();
                    if let Some(job) = active.engine_job.take() {
                        let _ = job.try_cancel();
                    }
                    active.running = false;
                    active.task.take()
                })
                .collect()
        };
        for task in tasks {
            task.abort();
        }
    }
}

pub(crate) fn run_stdio(
    db_path: PathBuf,
    model: Option<Model>,
    permissions: Permissions,
) -> crate::Result<()> {
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    let store = Store::open(&db_path)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let handler = LyonAcpHandler::new(
        rt.handle().clone(),
        store,
        db_path,
        model,
        permissions,
        event_tx,
    );
    let mut server = AcpServer::new(handler).with_events(event_rx);
    rt.block_on(server.run_stdio())
        .map_err(|e| format!("acp server error: {e}").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Serializes the FD-counting tests: both build engines and stores, and the
    /// global `/proc/self/fd` count is only meaningful while no sibling test does.
    static FD_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lyon_acp_fd_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp root");
        dir
    }

    /// A real turn holding a real `Engine` that owns `Tools` (pinned `Dir` FD), plus a
    /// probe reporting how many handles to that `Dir` still exist.
    fn engine_turn(root: &Path, rt: &tokio::runtime::Runtime) -> (ActiveTurn, impl Fn() -> usize) {
        let tools = Tools::new(root, true, true).expect("tools");
        let dir = Arc::clone(&tools.root);
        let store = Store::open(&root.join("unit.db")).expect("store");
        let model = Model::new("http://127.0.0.1:1/v1", None, "test").expect("model");
        let engine = Engine::new(model, store, Some(tools.clone()), 4)
            .expect("engine")
            .local(tools);
        let job = engine.cancellable_job();
        let steering = job.steering().clone();
        drop(engine);
        (
            ActiveTurn {
                turn_id: "turn_x".to_owned(),
                steering,
                engine_job: Some(job),
                running: true,
                cancelled: Arc::new(AtomicBool::new(false)),
                task: Some(rt.spawn(async {})),
            },
            move || Arc::strong_count(&dir),
        )
    }

    #[test]
    fn finishing_a_turn_releases_engine_and_tools() {
        let _lock = FD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let root = temp_root("finish");
        let (active, retained) = engine_turn(&root, &rt);
        let mut state = AcpRuntimeState::default();
        state.active_turns.insert("s1".to_owned(), active);
        assert!(retained() > 1, "engine must hold the Tools root while running");

        let next = state.finish_turn("s1", "turn_x", false);

        assert_eq!(next, None);
        assert!(!state.active_turns.contains_key("s1"), "completed turn entry retained");
        assert_eq!(retained(), 1, "Engine/Tools retained after turn completion");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn repeated_sessions_do_not_leak_engine_fds() {
        let _lock = FD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let root = temp_root("repeat");
        let mut state = AcpRuntimeState::default();
        #[cfg(target_os = "linux")]
        let fd_before = std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0);

        for i in 0..16 {
            let (active, retained) = engine_turn(&root, &rt);
            let sid = format!("session_{i}");
            state.active_turns.insert(sid.clone(), active);
            assert!(retained() > 1, "session {i} engine did not own Tools");
            state.finish_turn(&sid, "turn_x", false);
            assert!(!state.active_turns.contains_key(&sid), "session {i} entry retained");
            assert_eq!(retained(), 1, "session {i} leaked Engine/Tools");
        }

        #[cfg(target_os = "linux")]
        {
            let fd_after = std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0);
            assert!(
                fd_after.saturating_sub(fd_before) <= 4,
                "fd leak across repeated sessions: {fd_before} -> {fd_after}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
