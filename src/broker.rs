//! Local multi-terminal session broker (`SessionHost` / `SessionClient`).
//!
//! When a terminal opens or resumes a session `id`:
//! - If another live terminal is already hosting `id`, [`SessionClient::try_attach`]
//!   connects to its loopback HTTP/SSE broker so both terminals mirror live streaming
//!   output, tool progress, approvals, and can submit prompts into the same execution
//!   thread.
//! - Otherwise [`SessionHost::start`] binds an ephemeral loopback port protected by a
//!   random bearer token and publishes a private descriptor under
//!   `<data_root>/runtime/<id>.json`.

use crate::engine::SandboxChoice;
use crate::{engine::Decision, platform, progress::{Event, ThoughtEvent, ToolStatus}};
use axum::{
    Json, RequestExt, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    response::sse::{Event as SseEvent, KeepAlive, Sse},
    routing::{get, post},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    convert::Infallible,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::sync::{broadcast, mpsc};

const RING_LIMIT: usize = 256;
/// Completed-turn events kept for authenticated replay after `TurnDone` cleared the
/// live ring. Bounded so a long session cannot grow the host without limit; the
/// replay endpoint reports truncation instead of silently serving a prefix.
const JOURNAL_LIMIT: usize = 4096;
const BROADCAST_CAP: usize = 512;
const HEALTH_TIMEOUT: Duration = Duration::from_millis(500);
const CMD_TIMEOUT: Duration = Duration::from_secs(5);
/// Server-side admission deadline for `POST /steer`, strictly shorter than `CMD_TIMEOUT`
/// so the host gate expires and fails closed BEFORE the HTTP client can time out.
const STEER_ADMIT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq)]
pub enum WireEvent {
    Prompt {
        text: String,
    },
    Progress(Event),
    Line {
        text: String,
    },
    Error {
        text: String,
    },
    State {
        status: String,
        queued: usize,
        busy: bool,
    },
    ApprovalRequested {
        id: u64,
        name: String,
        summary: String,
        rule: Option<String>,
        once_only: bool,
        sandbox_choice: SandboxChoice,
    },
    ApprovalResolved {
        id: u64,
        decision: String,
    },
    QuestionRequested {
        id: u64,
        question: String,
        options: Vec<String>,
        multi: bool,
    },
    QuestionResolved {
        id: u64,
    },
    Subagents {
        snapshots: Vec<crate::engine::Snapshot>,
        queued: usize,
    },
    /// A host window restore ran (or failed) for this session.
    WindowRestored {
        restored: bool,
        backend: String,
        reason: String,
        force: bool,
    },
    TurnDone,
    HostClosing,
}

#[derive(Debug)]
enum SteerGate {
    Pending {
        tx: tokio::sync::oneshot::Sender<lyon_contracts::steering::SteerHttpResponse>,
        deadline: std::time::Instant,
    },
    TimedOut,
    Responded,
}

/// Atomic admission + acknowledgment gate shared between `POST /steer` and the host loop.
/// Holding the internal mutex across deadline enforcement, HTTP drop cancellation, and host
/// admission guarantees that a timed-out or disconnected HTTP request can NEVER enqueue late.
#[derive(Clone, Debug)]
pub struct SteerResponder(Arc<Mutex<SteerGate>>);

impl SteerResponder {
    fn new_pair(
        timeout: Duration,
    ) -> (
        Self,
        tokio::sync::oneshot::Receiver<lyon_contracts::steering::SteerHttpResponse>,
    ) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let deadline = std::time::Instant::now() + timeout;
        (
            Self(Arc::new(Mutex::new(SteerGate::Pending { tx, deadline }))),
            rx,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> (
        Self,
        tokio::sync::oneshot::Receiver<lyon_contracts::steering::SteerHttpResponse>,
    ) {
        Self::new_pair(STEER_ADMIT_TIMEOUT)
    }

    /// Returns `true` if the admission deadline elapsed or the HTTP caller timed out, dropped,
    /// or already received a response.
    pub fn is_closed(&self) -> bool {
        let guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*guard {
            SteerGate::Pending { tx, deadline } => {
                std::time::Instant::now() >= *deadline || tx.is_closed()
            }
            SteerGate::TimedOut | SteerGate::Responded => true,
        }
    }

    /// Atomically runs `admit` and delivers its response ONLY if the admission deadline has not
    /// elapsed and the HTTP caller has not timed out or disconnected. Returns `None` without
    /// calling `admit` if expired or abandoned.
    pub fn admit_and_respond(
        &self,
        admit: impl FnOnce() -> lyon_contracts::steering::SteerHttpResponse,
    ) -> Option<lyon_contracts::steering::SteerHttpResponse> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let closed = match &*guard {
            SteerGate::Pending { tx, deadline } => {
                std::time::Instant::now() >= *deadline || tx.is_closed()
            }
            SteerGate::TimedOut | SteerGate::Responded => true,
        };
        if closed {
            if matches!(*guard, SteerGate::Pending { .. }) {
                *guard = SteerGate::TimedOut;
            }
            return None;
        }
        let resp = admit();
        let prev = std::mem::replace(&mut *guard, SteerGate::Responded);
        if let SteerGate::Pending { tx, .. } = prev {
            let _ = tx.send(resp.clone());
        }
        Some(resp)
    }

    #[cfg(test)]
    pub fn respond(&self, response: lyon_contracts::steering::SteerHttpResponse) {
        let _ = self.admit_and_respond(|| response);
    }

    fn cancel_on_timeout(&self) -> bool {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *guard {
            SteerGate::Pending { .. } => {
                *guard = SteerGate::TimedOut;
                true
            }
            SteerGate::TimedOut => true,
            SteerGate::Responded => false,
        }
    }
}

/// Cancels `SteerResponder` atomically if `steer_handler_with_timeout` is dropped early
/// (e.g. HTTP client disconnects or cancels the request before receiving a reply).
struct SteerCancelGuard(SteerResponder);

impl Drop for SteerCancelGuard {
    fn drop(&mut self) {
        let _ = self.0.cancel_on_timeout();
    }
}

impl PartialEq for SteerResponder {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

#[derive(Debug, PartialEq)]
pub enum RemoteCommand {
    Submit { prompt: String },
    Steer {
        turn_id: String,
        prompt: String,
        source: Option<lyon_contracts::steering::SteeringSource>,
        priority: Option<lyon_contracts::steering::SteeringPriority>,
        mode: Option<lyon_contracts::steering::DeliveryMode>,
        reply: SteerResponder,
    },
    Approve { id: u64, decision: Decision },
    AnswerQuestion { id: u64, answer: Option<String> },
    SetEffort { effort: crate::Effort },
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerPostResult {
    Accepted,
    Closed,
    Unsupported,
    Rejected,
    Disconnected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SteerClientError {
    Malformed(String),
    Transport,
}

impl WireEvent {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Prompt { text } => json!({"type": "prompt", "text": text}),
            Self::Progress(ev) => match ev {
                Event::TasksUpdated { tasks, done } => json!({"type":"tasks_updated","tasks":tasks,"done":done,"total":tasks.len()}),
                Event::PollWarning => json!({"type":"progress","phase":"poll_warning","source":"system","text":crate::progress::poll_label()}),
                Event::Checking => json!({"type":"progress","phase":"checking","source":"system","text":crate::progress::checking_label()}),
                Event::Delta(text) => json!({"type": "delta", "text": text}),
                Event::Thinking(text) => json!({"type": "thinking", "text": text}),
                Event::Thought(thought) => {
                    let mut value = json!({
                        "type": "thought",
                        "elapsed_ms": thought.elapsed.as_millis() as u64,
                    });
                    if thought.tokens > 0 {
                        value["tokens"] = json!(thought.tokens);
                    }
                    value
                }
                Event::Retry {
                    attempt,
                    max,
                    reason,
                } => json!({"type": "retry", "attempt": attempt, "max": max, "reason": reason}),
                Event::ToolStart { call_id, name, title } => {
                    json!({"type": "tool_start", "call_id": call_id, "name": name, "title": title})
                }
                Event::ToolEnd {
                    call_id,
                    status,
                    name,
                    summary,
                    ok,
                    elapsed,
                    preview,
                } => json!({
                    "type": "tool_end",
                    "call_id": call_id,
                    "status": status.as_str(),
                    "name": name,
                    "summary": summary,
                    "ok": ok,
                    "elapsed_ms": elapsed.as_millis() as u64,
                    "preview": preview,
                }),
                Event::Usage { usage, prefix_hash } => json!({"type": "usage", "usage": usage.to_json(), "prefix_hash": prefix_hash}),
                Event::Steered {
                    turn_id,
                    checkpoint,
                    delivered,
                    queue_depth_after,
                    text,
                    mode,
                    skipped_tools,
                } => json!({
                    "type": "steered",
                    "turn_id": turn_id,
                    "checkpoint": checkpoint,
                    "delivered": delivered,
                    "queue_depth_after": queue_depth_after,
                    "text": text,
                    "mode": mode,
                    "skipped_tools": skipped_tools,
                }),
            },
            Self::Subagents { snapshots, queued } => json!({
                "type": "subagents",
                "snapshots": snapshots,
                "queued": queued,
            }),
            Self::Line { text } => json!({"type": "line", "text": text}),
            Self::Error { text } => json!({"type": "error", "text": text}),
            Self::State {
                status,
                queued,
                busy,
            } => json!({"type": "state", "status": status, "queued": queued, "busy": busy}),
            Self::ApprovalRequested { id, name, summary, rule, once_only, sandbox_choice } => {
                json!({"type": "approval_requested", "id": id, "name": name, "summary": summary, "rule":rule, "once_only":once_only, "unsandboxed":sandbox_choice.is_required(), "offer_unsandboxed":*sandbox_choice == SandboxChoice::Optional})
            }
            Self::ApprovalResolved { id, decision } => {
                json!({"type": "approval_resolved", "id": id, "decision": decision})
            }
            Self::QuestionRequested {
                id,
                question,
                options,
                multi,
            } => json!({
                "type": "question_requested",
                "id": id,
                "question": question,
                "options": options,
                "multi": multi,
            }),
            Self::QuestionResolved { id } => json!({"type": "question_resolved", "id": id}),
            Self::WindowRestored {
                restored,
                backend,
                reason,
                force,
            } => json!({
                "type": "window_restored",
                "restored": restored,
                "backend": backend,
                "reason": reason,
                "force": force,
            }),
            Self::TurnDone => json!({"type": "turn_done"}),
            Self::HostClosing => json!({"type": "host_closing"}),
        }
    }

    /// Replay fingerprint that carries no content: event type, call id, tool name,
    /// status and outcome, plus the length and SHA-256 of the text for text-bearing
    /// events. Two consumers that rendered the same trace compare equal; the journal
    /// never holds the prompt, thinking, answer or tool text itself.
    pub(crate) fn fingerprint(&self) -> Value {
        fn digest(text: &str) -> Value {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut h);
            json!({"len": text.len(), "hash": format!("{:016x}", h.finish())})
        }
        match self {
            Self::Prompt { text } => json!({"type":"prompt","digest":digest(text)}),
            Self::Progress(Event::ToolStart { call_id, name, title }) => {
                json!({"type":"tool_start","call_id":call_id,"name":name,"digest":digest(title)})
            }
            Self::Progress(Event::ToolEnd { call_id, name, status, ok, summary, .. }) => {
                json!({"type":"tool_end","call_id":call_id,"name":name,"status":status.as_str(),"ok":ok,"digest":digest(summary)})
            }
            Self::Progress(Event::Delta(text)) => json!({"type":"delta","digest":digest(text)}),
            Self::Progress(Event::Thinking(text)) => json!({"type":"thinking","digest":digest(text)}),
            Self::Progress(Event::Thought(thought)) => {
                json!({"type":"thought","elapsed_ms":thought.elapsed.as_millis() as u64,"tokens":thought.tokens})
            }
            Self::Progress(Event::Usage { .. }) => json!({"type":"usage"}),
            Self::Progress(Event::TasksUpdated { done, .. }) => json!({"type":"tasks_updated","done":done}),
            Self::Progress(Event::Checking) => json!({"type":"progress","phase":"checking"}),
            Self::Progress(Event::PollWarning) => json!({"type":"progress","phase":"poll_warning"}),
            Self::Progress(Event::Retry { attempt, max, .. }) => json!({"type":"retry","attempt":attempt,"max":max}),
            Self::Progress(Event::Steered { text, mode, skipped_tools, .. }) => json!({"type":"steered","digest":digest(text),"mode":mode,"skipped_tools":skipped_tools}),
            Self::Line { text } => json!({"type":"line","digest":digest(text)}),
            Self::Error { text } => json!({"type":"error","digest":digest(text)}),
            Self::State { busy, queued, .. } => json!({"type":"state","busy":busy,"queued":queued}),
            Self::ApprovalRequested { id, name, rule, .. } => {
                json!({"type":"approval_requested","id":id,"name":name,"rule":rule})
            }
            Self::ApprovalResolved { id, decision } => json!({"type":"approval_resolved","id":id,"decision":decision}),
            Self::QuestionRequested { id, question, .. } => {
                json!({"type":"question_requested","id":id,"digest":digest(question)})
            }
            Self::QuestionResolved { id } => json!({"type":"question_resolved","id":id}),
            Self::Subagents { queued, snapshots } => json!({"type":"subagents","queued":queued,"snapshots":snapshots.len()}),
            Self::WindowRestored { restored, backend, .. } => {
                json!({"type":"window_restored","restored":restored,"backend":backend})
            }
            Self::TurnDone => json!({"type":"turn_done"}),
            Self::HostClosing => json!({"type":"host_closing"}),
        }
    }

    /// The semantic fingerprint a replay comparison uses: event type, call id, tool
    /// name and outcome. Timestamps, elapsed time and previews are excluded so a PTY
    /// and a loopback consumer comparing the same task see equal traces.
    pub(crate) fn semantic(&self) -> Value {
        match self {
            Self::Prompt { text } => json!({"type":"prompt","text":text}),
            Self::Progress(Event::ToolStart { call_id, name, .. }) => json!({"type":"tool_start","call_id":call_id,"name":name}),
            Self::Progress(Event::ToolEnd { call_id, name, status, ok, .. }) => json!({"type":"tool_end","call_id":call_id,"name":name,"status":status.as_str(),"ok":ok}),
            Self::Progress(Event::Delta(text)) => json!({"type":"delta","text":text}),
            Self::Progress(Event::Thought(_)) | Self::Progress(Event::Thinking(_)) => json!({"type":"thinking"}),
            Self::Progress(Event::Usage { .. }) => json!({"type":"usage"}),
            Self::Progress(Event::TasksUpdated { done, .. }) => json!({"type":"tasks_updated","done":done}),
            Self::Progress(Event::Checking) => json!({"type":"progress","phase":"checking"}),
            Self::Progress(Event::PollWarning) => json!({"type":"progress","phase":"poll_warning"}),
            Self::Progress(Event::Retry { attempt, max, .. }) => json!({"type":"retry","attempt":attempt,"max":max}),
            Self::Progress(Event::Steered { text, mode, skipped_tools, .. }) => json!({"type":"steered","text":text,"mode":mode,"skipped_tools":skipped_tools}),
            Self::Line { text } => json!({"type":"line","text":text}),
            Self::Error { text } => json!({"type":"error","text":text}),
            Self::State { busy, .. } => json!({"type":"state","busy":busy}),
            Self::ApprovalRequested { id, name, rule, .. } => json!({"type":"approval_requested","id":id,"name":name,"rule":rule}),
            Self::ApprovalResolved { id, decision } => json!({"type":"approval_resolved","id":id,"decision":decision}),
            Self::QuestionRequested { id, question, .. } => json!({"type":"question_requested","id":id,"question":question}),
            Self::QuestionResolved { id } => json!({"type":"question_resolved","id":id}),
            Self::Subagents { queued, .. } => json!({"type":"subagents","queued":queued}),
            Self::WindowRestored { restored, .. } => json!({"type":"window_restored","restored":restored}),
            Self::TurnDone => json!({"type":"turn_done"}),
            Self::HostClosing => json!({"type":"host_closing"}),
        }
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let kind = value.get("type")?.as_str()?;
        match kind {
            "prompt" => Some(Self::Prompt {
                text: value.get("text")?.as_str()?.to_owned(),
            }),
            "progress" if value["phase"] == "poll_warning" && value["source"] == "system" => Some(Self::Progress(Event::PollWarning)),
            "progress" if value["phase"] == "checking" && value["source"] == "system" => Some(Self::Progress(Event::Checking)),
            "tasks_updated" => Some(Self::Progress(Event::TasksUpdated {
                tasks: value["tasks"].as_array()?.clone(),
                done: value["done"].as_u64()? as usize,
            })),
            "usage" => {
                let data = &value["usage"];
                let mut usage = crate::model::Usage::from_value(data)?;
                usage.cached = data["cached_tokens"].as_u64().unwrap_or(usage.cached);
                usage.reasoning = data["reasoning_tokens"].as_u64().unwrap_or(usage.reasoning);
                Some(Self::Progress(Event::Usage {
                    usage, prefix_hash: value["prefix_hash"].as_str().unwrap_or_default().to_owned(),
                }))
            }
            "steered" => Some(Self::Progress(Event::Steered {
                turn_id: value
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .unwrap_or("turn")
                    .to_owned(),
                checkpoint: value
                    .get("checkpoint")
                    .and_then(Value::as_str)
                    .unwrap_or("cp1_thinking_soft_cancel")
                    .to_owned(),
                delivered: value
                    .get("delivered")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
                queue_depth_after: value
                    .get("queue_depth_after")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                text: value.get("text")?.as_str()?.to_owned(),
                mode: value
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("one-at-a-time")
                    .to_owned(),
                skipped_tools: value
                    .get("skipped_tools")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
            })),
            "delta" => Some(Self::Progress(Event::Delta(
                value.get("text")?.as_str()?.to_owned(),
            ))),
            "thinking" => Some(Self::Progress(Event::Thinking(
                value.get("text")?.as_str()?.to_owned(),
            ))),
            "thought" => Some(Self::Progress(Event::Thought(ThoughtEvent::new(
                Duration::from_millis(value.get("elapsed_ms")?.as_u64()?),
                value
                    .get("tokens")
                    .and_then(Value::as_u64)
                    .and_then(|tokens| usize::try_from(tokens).ok())
                    .unwrap_or(0),
            )))),
            "retry" => Some(Self::Progress(Event::Retry {
                attempt: value.get("attempt")?.as_u64()? as usize,
                max: value.get("max")?.as_u64()? as usize,
                reason: value.get("reason")?.as_str()?.to_owned(),
            })),
            "tool_start" => Some(Self::Progress(Event::ToolStart {
                call_id: value["call_id"].as_str().map(str::to_owned),
                name: value.get("name")?.as_str()?.to_owned(),
                title: value.get("title")?.as_str()?.to_owned(),
            })),
            "tool_end" => Some(Self::Progress(Event::ToolEnd {
                call_id: value["call_id"].as_str().map(str::to_owned),
                status: match value["status"].as_str() {
                    Some("succeeded") => ToolStatus::Succeeded,
                    Some("partial") => ToolStatus::Partial,
                    Some("failed") => ToolStatus::Failed,
                    Some("blocked") => ToolStatus::Blocked,
                    None if value["ok"] == true => ToolStatus::Succeeded,
                    None => ToolStatus::Failed,
                    _ => ToolStatus::Unknown,
                },
                name: value.get("name")?.as_str()?.to_owned(),
                summary: value.get("summary")?.as_str()?.to_owned(),
                ok: value.get("ok")?.as_bool()?,
                elapsed: Duration::from_millis(value.get("elapsed_ms")?.as_u64()?),
                preview: value
                    .get("preview")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
            })),
            "line" => Some(Self::Line {
                text: value.get("text")?.as_str()?.to_owned(),
            }),
            "error" => Some(Self::Error {
                text: value.get("text")?.as_str()?.to_owned(),
            }),
            "subagents" => Some(Self::Subagents {
                snapshots: serde_json::from_value(value["snapshots"].clone()).ok()?,
                queued: value.get("queued")?.as_u64()? as usize,
            }),
            "state" => Some(Self::State {
                status: value.get("status")?.as_str()?.to_owned(),
                queued: value.get("queued")?.as_u64()? as usize,
                busy: value.get("busy")?.as_bool()?,
            }),
            "approval_requested" => Some(Self::ApprovalRequested {
                id: value.get("id")?.as_u64()?,
                name: value.get("name")?.as_str()?.to_owned(),
                summary: value.get("summary")?.as_str()?.to_owned(),
                rule: value["rule"].as_str().map(str::to_owned),
                sandbox_choice: if value["unsandboxed"] == true {
                    SandboxChoice::Required { allow_session: false }
                } else if value["offer_unsandboxed"] == true {
                    SandboxChoice::Optional
                } else { SandboxChoice::None },
                once_only: value["once_only"].as_bool().unwrap_or(false),
            }),
            "approval_resolved" => Some(Self::ApprovalResolved {
                id: value.get("id")?.as_u64()?,
                decision: value.get("decision")?.as_str()?.to_owned(),
            }),
            "question_requested" => Some(Self::QuestionRequested {
                id: value.get("id")?.as_u64()?,
                question: value.get("question")?.as_str()?.to_owned(),
                options: value
                    .get("options")?
                    .as_array()?
                    .iter()
                    .map(|option| option.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()?,
                multi: value.get("multi")?.as_bool()?,
            }),
            "question_resolved" => Some(Self::QuestionResolved {
                id: value.get("id")?.as_u64()?,
            }),
            "window_restored" => Some(Self::WindowRestored {
                restored: value.get("restored")?.as_bool()?,
                backend: value.get("backend").and_then(Value::as_str).unwrap_or_default().to_owned(),
                reason: value.get("reason").and_then(Value::as_str).unwrap_or_default().to_owned(),
                force: value["force"] == true,
            }),
            "turn_done" => Some(Self::TurnDone),
            "host_closing" => Some(Self::HostClosing),
            _ => None,
        }
    }
}

#[derive(Default)]
struct HostSnapshot {
    status: String,
    queued: usize,
    busy: bool,
    high_water: u64,
    pending_approval: Option<(u64, WireEvent)>,
    /// `(id, question, options, multi, seq)` of a question still waiting for an answer.
    pending_question: Option<(u64, String, Vec<String>, bool, u64)>,
    /// Latest subagent roster of the running turn; replaced in place rather than appended
    /// to the ring so an attaching client replays only the current state.
    latest_subagents: Option<(u64, WireEvent)>,
    /// Latest live task checklist snapshot of the running turn; replayed on attach
    /// even if >256 progress events evicted the ring (PLAN-DOCK-01).
    latest_tasks: Option<(u64, WireEvent)>,
    turn_events: VecDeque<(u64, WireEvent)>,
    /// Redacted journal of every event of the current and recent completed turns,
    /// keyed by task id. Survives `TurnDone` so a late attacher can still replay a
    /// finished task and compare it with what the host terminal showed.
    journal: VecDeque<JournalEntry>,
    /// Task id of the turn in progress, if any; the journal keys every event by it.
    current_task: Option<String>,
    /// Tasks whose journaled rows were all evicted while more may still arrive; a
    /// later row of such a task is marked truncated when it is pushed.
    truncated_tasks: std::collections::HashSet<String>,
    /// Highest per-task sequence ever assigned, including stamped sequences and
    /// rows already evicted from the journal.
    task_seqs: std::collections::HashMap<String, u64>,
}

impl HostSnapshot {
    /// Appends to the completed-turn journal under a hard cap. Live state in
    /// `turn_events` and `latest_subagents` is unaffected.
    fn journal_push(&mut self, entry: JournalEntry) {
        if self.journal.len() >= JOURNAL_LIMIT {
            // Evict the oldest row that is not a task's terminal marker: a finished
            // task must stay replayable as finished (its answer plus `done`) even
            // after later traffic filled the journal. At most one row per task is
            // pinned this way, so the bound still holds for practical purposes.
            let victim = self
                .journal
                .iter()
                .position(|e| !e.terminal)
                .unwrap_or(0);
            if let Some(evicted) = self.journal.remove(victim) {
                // The task's head is gone (or was gone already): mark the row that
                // is now its oldest, so replay reports the truncation from the
                // journal itself instead of inferring it from sequence numbers.
                if evicted.head || evicted.truncated {
                    if let Some(oldest) = self.journal.iter_mut().rev().find(|e| e.task_id == evicted.task_id) {
                        oldest.truncated = true;
                    } else {
                        self.truncated_tasks.insert(evicted.task_id);
                    }
                }
            }
        }
        let truncated = self.truncated_tasks.contains(&entry.task_id);
        self.journal.push_back(JournalEntry { truncated, ..entry });
    }

    /// Allocates the next per-task sequence from one monotonic counter, also
    /// advancing past a stamped sequence so stale or interleaved stamps can never
    /// reuse a row's sequence.
    fn next_task_seq(&mut self, task_id: &str, stamped: Option<u64>) -> u64 {
        let seen = self.task_seqs.get(task_id).copied().unwrap_or_else(|| {
            self.journal
                .iter()
                .filter(|e| e.task_id == task_id)
                .map(|e| e.task_seq)
                .max()
                .unwrap_or(0)
        });
        let next = seen.saturating_add(1);
        let seq = stamped.map_or(next, |seq| seq.max(next));
        self.task_seqs.insert(task_id.to_owned(), seq);
        seq
    }

    /// Journals an event that belongs to the turn in progress. Per-task sequence is
    /// the next one from the task's monotonic counter, never behind the stamp.
    fn journal_current(&mut self, seq: u64, event: &WireEvent, stamp: Option<&(String, u64)>) {
        let (task_id, task_seq) = match stamp {
            Some((id, seq)) => {
                let task_seq = self.next_task_seq(id, Some(*seq));
                (id.clone(), task_seq)
            }
            None => {
                let id = self.current_task.clone().unwrap_or_default();
                let n = self.next_task_seq(&id, None);
                (id, n)
            }
        };
        if stamp.is_some() {
            // A stamped event names the turn that is running now.
            self.current_task = Some(task_id.clone());
        }
        self.journal_push(JournalEntry::new(task_id, task_seq, seq, event));
    }
}

/// Stable replay key for a turn: the prompt text's own `task_id` field when the
/// caller supplied one, else a hash of the normalized prompt. Two terminals that
/// submit the same task into one session therefore compare the same trace.
fn task_id_of(prompt: &str) -> String {
    crate::progress::task_key(prompt, None)
}

/// One row of the replay journal: identity and ordering only. The journal is the
/// replay source for every terminal that attaches late, so it keeps each event's
/// [`WireEvent::fingerprint`] (type, call id, tool name, outcome, and a digest of any
/// text) and never its content: prompts, thinking, answer text, tool summaries and
/// previews stay in the live ring, which `TurnDone` clears.
#[derive(Clone, Debug, PartialEq)]
struct JournalEntry {
    task_id: String,
    /// Per-task sequence; mirrors `task_seq` of the stamped envelope.
    task_seq: u64,
    seq: u64,
    /// The task's first row (its prompt). Replay reads a missing head as truncation
    /// regardless of the caller's cursor, so unrelated sequence gaps from other
    /// tasks never masquerade as evicted rows.
    head: bool,
    fingerprint: Value,
    category: &'static str,
    terminal: bool,
    /// Older rows of this task were evicted from the bounded journal.
    truncated: bool,
}

impl JournalEntry {
    fn new(task_id: String, task_seq: u64, seq: u64, event: &WireEvent) -> Self {
        Self {
            task_id,
            task_seq,
            seq,
            head: matches!(event, WireEvent::Prompt { .. }),
            fingerprint: event.fingerprint(),
            category: SessionHost::category_of(event),
            terminal: matches!(event, WireEvent::TurnDone | WireEvent::HostClosing),
            truncated: false,
        }
    }

    fn replay_json(&self) -> Value {
        json!({
            "seq": self.seq,
            "task_seq": self.task_seq,
            "fingerprint": self.fingerprint,
            "category": self.category,
        })
    }
}

struct BrokerState {
    session_id: String,
    token: String,
    tx: broadcast::Sender<(u64, WireEvent)>,
    cmd_tx: mpsc::UnboundedSender<RemoteCommand>,
    snapshot: Mutex<HostSnapshot>,
    bridge: Mutex<Option<BridgeSession>>,
    /// Host window restore callback; replaced by tests, defaults to the OS restorer.
    window_restorer: Mutex<Arc<HostWindowRestorer>>,
}

impl BrokerState {
    /// Runs the registered window restorer outside every lock so a slow OS call cannot
    /// stall the broadcast path. Returns what the restorer really did.
    fn restore_window(&self, request: &lyon_contracts::live_session::WindowRestoreRequest) -> WindowRestoreOutcome {
        let restorer = match self.window_restorer.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => Arc::new(restore_host_window),
        };
        restorer(request)
    }

    /// Publishes a host-level event through the same critical section as `SessionHost`
    /// so sequence order, journal and broadcast stay consistent.
    fn publish_event(&self, event: WireEvent) -> u64 {
        let Ok(mut snap) = self.snapshot.lock() else {
            return 0;
        };
        let seq = SessionHost::record(&mut snap, &event, None);
        let _ = self.tx.send((seq, event));
        seq
    }
}

/// Lowest bridge version this host speaks (SessionBridge v1).
const BRIDGE_VERSION_MIN: u32 = 1;
/// Highest bridge version this host speaks; a newer client negotiates down to it.
const BRIDGE_VERSION_MAX: u32 = 2;
/// Capabilities the host bridge can honour; negotiation intersects this with the client's.
const BRIDGE_CAPABILITIES: [&str; 7] = [
    "observe",
    "prompt",
    "steer",
    "approve",
    "cancel",
    "record",
    "window_restore",
];
/// Bounded ring of accepted live-session records and window-restore requests.
const BRIDGE_RING_LIMIT: usize = 256;

/// Negotiated SessionBridge state: the handshake result plus what the live UI recorded.
#[derive(Default)]
struct BridgeSession {
    negotiated_v: u32,
    capabilities: Vec<String>,
    workspace: String,
    model: String,
    records: std::collections::VecDeque<lyon_contracts::live_session::LiveRecordRequest>,
    restores: std::collections::VecDeque<lyon_contracts::live_session::WindowRestoreRequest>,
}

impl BrokerState {
    /// Replays the journal of one task for an authenticated caller. `after` is the
    /// last global `seq` the caller already holds. Returns the entries after it,
    /// whether older entries of this task were evicted from the bounded journal, the
    /// newest global seq, and whether the task has reached a terminal row.
    /// Truncation is read from the task's own rows (its head is missing or flagged),
    /// never from the global sequence: rows of other tasks fill that sequence and
    /// would otherwise read as gaps.
    fn replay_task(&self, task_id: &str, after: u64) -> (Vec<JournalEntry>, bool, u64, bool) {
        let Ok(snap) = self.snapshot.lock() else {
            return (Vec::new(), false, 0, false);
        };
        let newest = snap.journal.back().map_or(0, |e| e.seq);
        let mine = snap.journal.iter().filter(|e| e.task_id == task_id).collect::<Vec<_>>();
        let truncated = mine.first().is_some_and(|e| !e.head || e.truncated);
        // `done` is a property of the task, not of the caller's cursor: it stays
        // true once the terminal row exists, whether or not it is in the slice.
        let done = mine.iter().any(|e| e.terminal);
        let entries = mine.into_iter().filter(|e| e.seq > after).cloned().collect();
        (entries, truncated, newest, done)
    }
}

pub struct SessionHost {
    session_id: String,
    descriptor: PathBuf,
    _lock_file: HostLock,
    token: String,
    state: Arc<BrokerState>,
    cmd_rx: mpsc::UnboundedReceiver<RemoteCommand>,
    server: tokio::task::JoinHandle<()>,
    next_approval: AtomicU64,
}

pub struct SessionClient {
    session_id: String,
    host_pid: Option<u32>,
    host_version: Option<String>,
    base_url: String,
    token: String,
    client: reqwest::Client,
    runtime: tokio::runtime::Handle,
    rx: mpsc::Receiver<WireEvent>,
    closed: Arc<AtomicBool>,
    reader: tokio::task::JoinHandle<()>,
}

impl SessionHost {
    pub fn start(session_id: &str, runtime: &tokio::runtime::Handle) -> Option<Self> {
        let descriptor = descriptor_path(session_id).ok()?;
        Self::start_at(session_id, descriptor, runtime)
    }

    fn start_at(
        session_id: &str,
        descriptor: PathBuf,
        runtime: &tokio::runtime::Handle,
    ) -> Option<Self> {
        if !valid_session_id(session_id) {
            return None;
        }
        let lock_file = try_lock_host(&descriptor)?;
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .ok()?;
        let addr = listener.local_addr().ok()?;
        let token = random_token(fill_os_random)?;
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let state = Arc::new(BrokerState {
            session_id: session_id.to_owned(),
            token: token.clone(),
            tx,
            cmd_tx,
            snapshot: Mutex::new(HostSnapshot::default()),
            bridge: Mutex::new(None),
            window_restorer: Mutex::new(Arc::new(restore_host_window)),
        });
        let router = Router::new()
            .route("/health", get(health_handler))
            .route("/events", get(events_handler))
            .route("/replay", get(replay_handler))
            .route("/prompt", post(prompt_handler))
            .route("/steer", post(steer_handler))
            .route("/approve", post(approve_handler))
            .route("/question", post(question_handler))
            .route("/v1/question", post(question_handler))
            .route("/effort", post(effort_handler))
            .route("/cancel", post(cancel_handler))
            .route("/v1/handshake", post(v1_handshake_handler))
            .route("/v1/session/context", get(v1_session_context_handler))
            .route("/v1/events", get(v1_events_handler))
            .route("/v1/prompt", post(v1_prompt_handler))
            .route("/v1/steer", post(v1_steer_handler))
            .route("/v1/approve", post(v1_approve_handler))
            .route("/v1/cancel", post(v1_cancel_handler))
            .route("/v1/session/record", post(v1_record_handler))
            .route("/v1/window/restore", post(v1_window_restore_handler))
            .layer(axum::middleware::from_fn(move |req: Request, next: axum::middleware::Next| async move {
                use axum::response::IntoResponse;
                if req.headers().get("host").and_then(|v| v.to_str().ok()) != Some(addr.to_string().as_str()) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                next.run(req).await
            }))
            .with_state(state.clone());

        let server = runtime.spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let payload = json!({
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "addr": addr.to_string(),
            "token": token,
            "session_id": session_id,
            "started_at": now_secs(),
        });
        if write_descriptor(&descriptor, &payload).is_err() {
            server.abort();
            return None;
        }

        Some(Self {
            session_id: session_id.to_owned(),
            descriptor,
            _lock_file: lock_file,
            token,
            state,
            cmd_rx,
            server,
            next_approval: AtomicU64::new(1),
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn next_approval_id(&self) -> u64 {
        self.next_approval.fetch_add(1, Ordering::Relaxed)
    }

    /// Registers the callback `POST /v1/window/restore` invokes.
    #[allow(dead_code)]
    pub fn set_window_restorer(&self, restorer: Arc<HostWindowRestorer>) {
        if let Ok(mut guard) = self.state.window_restorer.lock() {
            *guard = restorer;
        }
    }

    /// Publishes the model this session runs on so `GET /v1/session/context` reports it.
    #[allow(dead_code)]
    pub fn set_active_model(&self, model: &str) {
        if model.trim().is_empty() {
            return;
        }
        if let Ok(mut guard) = self.state.bridge.lock() {
            guard.get_or_insert_with(BridgeSession::default).model = model.to_owned();
        }
    }

    /// Publishes the subagent roster only when it meaningfully changed (status, tools,
    /// queue depth); per-tick elapsed jitter alone does not trigger a broadcast.
    /// Returns `true` when an event was published.
    pub fn publish_subagents(
        &self,
        snapshots: &[crate::engine::Snapshot],
        queued: usize,
    ) -> bool {
        let unchanged = match self.state.snapshot.lock().ok().as_ref().and_then(|s| s.latest_subagents.as_ref()).map(|(_, ev)| ev) {
            Some(WireEvent::Subagents { snapshots: prev, queued: q }) => {
                *q == queued && prev.len() == snapshots.len()
                    && prev.iter().zip(snapshots).all(|(a, b)| {
                        a.id == b.id
                            && a.role == b.role
                            && a.model == b.model
                            && a.phase == b.phase
                            && a.current_tool == b.current_tool
                            && a.tools_done == b.tools_done
                            && a.status == b.status
                            && a.tail == b.tail
                    })
            }
            _ => snapshots.is_empty() && queued == 0,
        };
        if unchanged {
            return false;
        }
        self.publish(WireEvent::Subagents {
            snapshots: snapshots.to_vec(),
            queued,
        });
        true
    }

    pub fn publish(&self, event: WireEvent) {
        self.publish_inner(event, None);
    }

    /// Publishes an event that already carries a per-turn identity from the host's
    /// `Envelope`, so the journal records the host's `task_seq` instead of inferring one.
    pub fn publish_stamped(&self, event: WireEvent, task_id: &str, task_seq: u64) {
        self.publish_inner(event, Some((task_id.to_owned(), task_seq)));
    }

    fn publish_inner(&self, event: WireEvent, stamp: Option<(String, u64)>) {
        // Allocation, journal insertion, snapshot update and broadcast share one critical
        // section so broadcast order matches sequence order and a subscriber replaying the
        // snapshot can discard everything <= high_water.
        let Ok(mut snap) = self.state.snapshot.lock() else {
            return;
        };
        let seq = Self::record(&mut snap, &event, stamp.as_ref());
        let _ = self.state.tx.send((seq, event));
    }

    fn category_of(event: &WireEvent) -> &'static str {
        match event {
            WireEvent::Prompt { .. } => "prompt",
            WireEvent::Progress(Event::Delta(_)) => "answer",
            WireEvent::Progress(Event::Thinking(_)) | WireEvent::Progress(Event::Thought(_)) => "text",
            WireEvent::Progress(Event::ToolStart { .. }) | WireEvent::Progress(Event::ToolEnd { .. }) => "tool",
            WireEvent::Progress(Event::Checking) | WireEvent::Progress(Event::TasksUpdated { .. }) => "verification",
            WireEvent::Progress(_) => "meta",
            WireEvent::Line { .. } => "text",
            WireEvent::Error { .. } => "error",
            WireEvent::State { .. } => "state",
            WireEvent::ApprovalRequested { .. } | WireEvent::ApprovalResolved { .. } => "permission",
            WireEvent::QuestionRequested { .. } | WireEvent::QuestionResolved { .. } => "question",
            WireEvent::Subagents { .. } => "subagents",
            WireEvent::WindowRestored { .. } => "window",
            WireEvent::TurnDone => "terminal",
            WireEvent::HostClosing => "terminal",
        }
    }

    /// Updates the snapshot for `event` under the caller's lock. Returns the
    /// global sequence the journal saw for this event.
    fn record(snap: &mut HostSnapshot, event: &WireEvent, stamp: Option<&(String, u64)>) -> u64 {
        let seq = snap.high_water.saturating_add(1);
        snap.high_water = seq;
        match event {
            WireEvent::State {
                status,
                queued,
                busy,
            } => {
                snap.status = status.clone();
                snap.queued = *queued;
                snap.busy = *busy;
                // `busy: false` is the idle boundary the host publishes when no turn
                // follows; a finished checklist must not replay after it.
                if !*busy {
                    snap.latest_tasks = None;
                }
            }
            WireEvent::Prompt { text } => {
                // A prompt is published when it is enqueued, not when it starts
                // (PLAN-DOCK-01). While a turn is running it is a queued follow-up:
                // the running turn's checklist and ring stay replayable for a peer
                // attaching now, and the prompt is journaled as the head of its own
                // task while `current_task` stays on the running turn. An idle host
                // is at a real turn boundary, so the new prompt opens a fresh turn.
                if !snap.busy {
                    snap.latest_tasks = None;
                    snap.turn_events.clear();
                }
                if snap.turn_events.len() >= RING_LIMIT {
                    snap.turn_events.pop_front();
                }
                snap.turn_events.push_back((seq, event.clone()));
                // The task id is the publisher's when it stamps the prompt (headless,
                // PTY and shared terminals then replay one identical key), else the
                // prompt text's own `task_id:` field or its stable hash, which is
                // also what `Envelope::begin_for` allocates for the job.
                let task_id = stamp.map_or_else(|| task_id_of(text), |(id, _)| id.clone());
                if !snap.busy {
                    snap.current_task = Some(task_id.clone());
                }
                // The prompt is the task's first event: task_seq 1 unless the
                // publishing side already allocated a different sequence.
                let task_seq = snap.next_task_seq(&task_id, stamp.map(|(_, seq)| *seq));
                snap.journal_push(JournalEntry::new(task_id, task_seq, seq, event));
            }
            WireEvent::Subagents { .. } => {
                // Track the latest subagent roster separately from the bounded 256-event
                // turn_events ring so heavy progress traffic cannot evict it before attach.
                snap.latest_subagents = Some((seq, event.clone()));
                let task_id = snap.current_task.clone().unwrap_or_default();
                let task_seq = snap.next_task_seq(&task_id, None);
                snap.journal_push(JournalEntry::new(task_id, task_seq, seq, event));
            }
            WireEvent::Progress(Event::TasksUpdated { .. }) => {
                snap.latest_tasks = Some((seq, event.clone()));
                snap.journal_current(seq, event, stamp);
            }
            WireEvent::TurnDone => {
                snap.busy = false;
                snap.status.clear();
                snap.queued = 0;
                snap.pending_approval = None;
                snap.pending_question = None;
                snap.latest_subagents = None;
                snap.latest_tasks = None;
                snap.turn_events.clear();
                if let Some(task_id) = snap.current_task.take() {
                    let task_seq = snap.next_task_seq(&task_id, stamp.map(|(_, seq)| *seq));
                    snap.journal_push(JournalEntry::new(task_id, task_seq, seq, event));
                }
            }
            WireEvent::ApprovalRequested { .. } => {
                snap.pending_approval = Some((seq, event.clone()));
                snap.journal_current(seq, event, stamp);
            }
            WireEvent::ApprovalResolved { id, .. } => {
                if snap
                    .pending_approval
                    .as_ref()
                    .is_some_and(|(_, ev)| matches!(ev, WireEvent::ApprovalRequested { id: cur, .. } if cur == id))
                {
                    snap.pending_approval = None;
                }
                snap.journal_current(seq, event, stamp);
            }
            WireEvent::QuestionRequested {
                id,
                question,
                options,
                multi,
            } => {
                snap.pending_question = Some((*id, question.clone(), options.clone(), *multi, seq));
                snap.journal_current(seq, event, stamp);
            }
            WireEvent::QuestionResolved { id } => {
                if snap
                    .pending_question
                    .as_ref()
                    .is_some_and(|(cur, _, _, _, _)| cur == id)
                {
                    snap.pending_question = None;
                }
                snap.journal_current(seq, event, stamp);
            }
            WireEvent::Progress(_)
            | WireEvent::Line { .. }
            | WireEvent::Error { .. }
            | WireEvent::WindowRestored { .. } => {
                if snap.turn_events.len() >= RING_LIMIT {
                    snap.turn_events.pop_front();
                }
                snap.turn_events.push_back((seq, event.clone()));
                snap.journal_current(seq, event, stamp);
            }
            WireEvent::HostClosing => {
                snap.busy = false;
                snap.pending_approval = None;
                snap.pending_question = None;
            }
        }
        seq
    }

    pub fn try_recv(&mut self) -> Option<RemoteCommand> {
        self.cmd_rx.try_recv().ok()
    }
}

impl Drop for SessionHost {
    fn drop(&mut self) {
        self.publish(WireEvent::HostClosing);
        self.server.abort();
        // Only remove the descriptor if it still belongs to us.
        if let Some((_, existing_token)) = read_descriptor(&self.descriptor, &self.session_id)
            && existing_token == self.token
        {
            let _ = std::fs::remove_file(&self.descriptor);
        }
    }
}
mod host_window;
use host_window::{HostWindowRestorer, WindowRestoreOutcome, restore_host_window};

include!("broker/client.rs");
include!("broker/steer_tests.rs");

#[cfg(test)]
#[path = "broker/tests/mod.rs"]
mod tests;
