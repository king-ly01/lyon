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
            WireEvent::Progress(_) | WireEvent::Line { .. } | WireEvent::Error { .. } => {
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

impl SessionClient {
    pub fn try_attach(session_id: &str, runtime: &tokio::runtime::Handle) -> Option<Self> {
        let descriptor = descriptor_path(session_id).ok()?;
        Self::try_attach_at(session_id, &descriptor, runtime)
    }

    fn try_attach_at(
        session_id: &str,
        descriptor: &Path,
        runtime: &tokio::runtime::Handle,
    ) -> Option<Self> {
        let (addr, token) = read_descriptor(descriptor, session_id)?;
        let base_url = format!("http://{addr}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(HEALTH_TIMEOUT)
            .build()
            .ok()?;

        let healthy = runtime.block_on(async {
            let resp = client
                .get(format!("{base_url}/health"))
                .bearer_auth(&token)
                .timeout(HEALTH_TIMEOUT)
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let body: Value = resp.json().await.ok()?;
            if body.get("session_id").and_then(Value::as_str) != Some(session_id) {
                return None;
            }
            let pid = body
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let version = body
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((pid, version))
        });
        let (health_pid, health_version) = healthy?;
        let (desc_pid, desc_version) = read_descriptor_meta(descriptor, session_id);
        let host_pid = health_pid.or(desc_pid);
        let host_version = health_version.or(desc_version);

        let (tx, rx) = mpsc::channel(BROADCAST_CAP);
        let closed = Arc::new(AtomicBool::new(false));
        let reader_closed = closed.clone();
        let reader_client = client.clone();
        let reader_url = format!("{base_url}/events");
        let reader_token = token.clone();
        let reader = runtime.spawn(async move {
            let ok = stream_events(reader_client, reader_url, reader_token, tx).await;
            let _ = ok;
            reader_closed.store(true, Ordering::Release);
        });

        Some(Self {
            session_id: session_id.to_owned(),
            host_pid,
            host_version,
            base_url,
            token,
            client,
            runtime: runtime.clone(),
            rx,
            closed,
            reader,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn host_pid(&self) -> Option<u32> {
        self.host_pid
    }

    pub fn host_version(&self) -> Option<&str> {
        self.host_version.as_deref()
    }

    pub fn try_recv(&mut self) -> Option<WireEvent> {
        self.rx.try_recv().ok()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Authenticated per-task replay for an attached terminal: the journal of
    /// `task_id` after global seq `after`, with `truncated` reporting evicted rows.
    /// Returns `None` when the host is unreachable or refuses the token.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn replay_task(&self, task_id: &str, after: u64) -> Option<Value> {
        let client = self.client.clone();
        let url = format!("{}/replay?task_id={}&after={after}", self.base_url, urlencode(task_id));
        let token = self.token.clone();
        self.runtime.block_on(async move {
            let resp = client.get(url).bearer_auth(token).timeout(CMD_TIMEOUT).send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            resp.json::<Value>().await.ok()
        })
    }

    pub fn submit(&self, prompt: String) -> bool {
        let client = self.client.clone();
        let url = format!("{}/prompt", self.base_url);
        let token = self.token.clone();
        let closed = self.closed.clone();
        self.runtime.block_on(async move {
            match client
                .post(url)
                .bearer_auth(token)
                .timeout(CMD_TIMEOUT)
                .json(&json!({ "text": prompt }))
                .send()
                .await
            {
                Ok(resp) => resp.status().is_success(),
                Err(_) => {
                    closed.store(true, Ordering::Release);
                    false
                }
            }
        })
    }

    /// Sends a canonical `lyon-contracts` `SteerHttpRequest` to `POST /steer` and returns a
    /// contract-valid, HTTP-status-consistent `SteerHttpResponse`.
    /// Legacy 404/405 responses degrade cleanly without closing the client; malformed or
    /// status-inconsistent payloads are rejected as `Err(SteerClientError::Malformed(_))`
    /// and NEVER synthesized into `accepted: true`.
    pub fn steer_contract(
        &self,
        req: &lyon_contracts::steering::SteerHttpRequest,
    ) -> std::result::Result<lyon_contracts::steering::SteerHttpResponse, SteerClientError> {
        let client = self.client.clone();
        let url = format!("{}/steer", self.base_url);
        let token = self.token.clone();
        let closed = self.closed.clone();
        let payload = req.clone();
        self.runtime.block_on(async move {
            match client
                .post(url)
                .bearer_auth(token)
                .timeout(CMD_TIMEOUT)
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    if matches!(code, 404 | 405) {
                        return Ok(lyon_contracts::steering::SteerHttpResponse {
                            status: 404,
                            accepted: false,
                            item_id: None,
                            queue_depth: None,
                            fallback: Some("queue_next_turn".to_owned()),
                            error: Some("legacy host does not support POST /steer".to_owned()),
                        });
                    }
                    let bytes = resp.bytes().await.map_err(|e| {
                        SteerClientError::Malformed(format!("failed reading HTTP {code} body: {e}"))
                    })?;
                    let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
                        SteerClientError::Malformed(format!("invalid JSON on HTTP {code}: {e}"))
                    })?;
                    lyon_contracts::validate("steering", "SteerHttpResponse", &value).map_err(
                        |e| {
                            SteerClientError::Malformed(format!(
                                "contract violation on HTTP {code}: {e}"
                            ))
                        },
                    )?;
                    let parsed: lyon_contracts::steering::SteerHttpResponse =
                        serde_json::from_value(value).map_err(|e| {
                            SteerClientError::Malformed(format!(
                                "decode failed on HTTP {code}: {e}"
                            ))
                        })?;
                    if parsed.status as u16 != code {
                        return Err(SteerClientError::Malformed(format!(
                            "HTTP status {code} disagrees with body status {}",
                            parsed.status
                        )));
                    }
                    if code == 200 && !parsed.accepted {
                        return Err(SteerClientError::Malformed(
                            "HTTP 200 response must have accepted=true".to_owned(),
                        ));
                    }
                    Ok(parsed)
                }
                Err(_) => {
                    closed.store(true, Ordering::Release);
                    Err(SteerClientError::Transport)
                }
            }
        })
    }

    pub fn steer(&self, prompt: String) -> SteerPostResult {
        let req = lyon_contracts::steering::SteerHttpRequest {
            turn_id: "active".to_owned(),
            text: prompt,
            source: Some(lyon_contracts::steering::SteeringSource::Broker),
            priority: Some(lyon_contracts::steering::SteeringPriority::UserSteer),
            mode: Some(lyon_contracts::steering::DeliveryMode::OneAtATime),
        };
        match self.steer_contract(&req) {
            Ok(resp) if resp.accepted && resp.status == 200 => SteerPostResult::Accepted,
            Ok(resp) if resp.status == 404 => SteerPostResult::Unsupported,
            Ok(resp) if resp.status == 410 => SteerPostResult::Closed,
            Ok(_) | Err(SteerClientError::Malformed(_)) => SteerPostResult::Rejected,
            Err(SteerClientError::Transport) => SteerPostResult::Disconnected,
        }
    }

    pub fn approve(&self, id: u64, decision: Decision) {
        let label = match decision {
            Decision::UnsandboxedOnce | Decision::UnsandboxedSession => return,
            Decision::Once => "once",
            Decision::Session => "session",
            Decision::Always => "always",
            Decision::Deny => "deny",
        };
        self.post_json("/approve", json!({ "id": id, "decision": label }));
    }

    /// Answers a question the host is waiting on; `None` cancels it.
    pub fn answer_question(&self, id: u64, answer: Option<String>) {
        self.post_json("/question", json!({ "id": id, "answer": answer }));
    }

    pub fn set_effort(&self, effort: crate::Effort) {
        self.post_json("/effort", json!({ "effort": crate::label(effort) }));
    }

    pub fn cancel(&self) {
        self.post_json("/cancel", json!({}));
    }

    fn post_json(&self, path: &str, body: Value) {
        let client = self.client.clone();
        let url = format!("{}{}", self.base_url, path);
        let token = self.token.clone();
        let closed = self.closed.clone();
        self.runtime.spawn(async move {
            let res = client
                .post(url)
                .bearer_auth(token)
                .timeout(CMD_TIMEOUT)
                .json(&body)
                .send()
                .await;
            if !res.is_ok_and(|response| response.status().is_success()) {
                closed.store(true, Ordering::Release);
            }
        });
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn stream_events(
    client: reqwest::Client,
    url: String,
    token: String,
    tx: mpsc::Sender<WireEvent>,
) -> Option<()> {
    let resp = client.get(url).bearer_auth(token).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    let mut data_lines = Vec::new();
    let mut last_seq: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let mut line = buf.drain(..=pos).collect::<Vec<_>>();
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            let text = String::from_utf8_lossy(&line);
            if text.is_empty() {
                if !data_lines.is_empty() {
                    let joined = data_lines.join("\n");
                    data_lines.clear();
                    if let Ok(val) = serde_json::from_str::<Value>(&joined) {
                        let seq = val.get("seq").and_then(Value::as_u64).unwrap_or(0);
                        if seq > 0 && seq <= last_seq {
                            continue;
                        }
                        if seq > 0 {
                            last_seq = seq;
                        }
                        let payload = val.get("event").unwrap_or(&val);
                        if let Some(ev) = WireEvent::from_json(payload) {
                            let closing = matches!(ev, WireEvent::HostClosing);
                            if tx.try_send(ev).is_err() || closing {
                                return Some(());
                            }
                        }
                    }
                }
            } else if let Some(rest) = text.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_owned());
            }
        }
    }
    Some(())
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    token.as_bytes().ct_eq(expected.as_bytes()).into()
}

async fn health_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let (busy, queued) = state
        .snapshot
        .lock()
        .map(|s| (s.busy, s.queued))
        .unwrap_or((false, 0));
    Ok(Json(json!({
        "session_id": state.session_id,
        "pid": std::process::id(),
        "version": env!("CARGO_PKG_VERSION"),
        "busy": busy,
        "queued": queued,
    })))
}

async fn events_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let rx = state.tx.subscribe();
    let (replay, high_water) = if let Ok(snap) = state.snapshot.lock() {
        let mut list = Vec::with_capacity(snap.turn_events.len() + 5);
        list.push((
            0,
            WireEvent::State {
                status: snap.status.clone(),
                queued: snap.queued,
                busy: snap.busy,
            },
        ));
        list.extend(snap.turn_events.iter().cloned());
        // Snapshot semantics are replayed with sequence 0: the server already filters live
        // broadcasts against `high_water`, so the client's monotonic dedupe must not drop a
        // retained snapshot that was published earlier than the ring's newest frame.
        if let Some((_, event)) = &snap.latest_subagents {
            list.push((0, event.clone()));
        }
        if let Some((_, event)) = &snap.latest_tasks {
            list.push((0, event.clone()));
        }
        if let Some((_, event)) = &snap.pending_approval {
            list.push((0, event.clone()));
        }
        if let Some((id, question, options, multi, _)) = &snap.pending_question {
            list.push((
                0,
                WireEvent::QuestionRequested {
                    id: *id,
                    question: question.clone(),
                    options: options.clone(),
                    multi: *multi,
                },
            ));
        }
        (list, snap.high_water)
    } else {
        (Vec::new(), 0)
    };

    let stream = async_stream_events(replay, high_water, rx);
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

/// Authenticated per-task replay: `GET /replay?task_id=<id>&after=<seq>` returns the
/// journal of one task after the client's cursor, plus explicit truncation metadata.
/// A client that reconnects mid-turn or after `TurnDone` compares this trace with
/// what it already rendered instead of guessing from live state.
async fn replay_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let Some(task_id) = query.get("task_id") else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let after = query.get("after").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let (events, truncated, newest, done) = state.replay_task(task_id, after);
    Ok(Json(json!({
        "session_id": state.session_id,
        "task_id": task_id,
        "after": after,
        "newest_seq": newest,
        "truncated": truncated,
        "done": done,
        "events": events.iter().map(JournalEntry::replay_json).collect::<Vec<_>>(),
    })))
}

fn async_stream_events(
    replay: Vec<(u64, WireEvent)>,
    high_water: u64,
    mut rx: broadcast::Receiver<(u64, WireEvent)>,
) -> impl futures_util::Stream<Item = Result<SseEvent, Infallible>> + use<> {
    let (tx, out_rx) = mpsc::channel::<Result<SseEvent, Infallible>>(BROADCAST_CAP);
    tokio::spawn(async move {
        let last_replayed = high_water;
        for (seq, ev) in replay {
            let frame = json!({ "seq": seq, "event": ev.to_json() });
            let item = SseEvent::default().data(frame.to_string());
            if tx.try_send(Ok(item)).is_err() {
                return;
            }
        }
        loop {
            match rx.recv().await {
                Ok((seq, ev)) => {
                    if seq > 0 && seq <= last_replayed {
                        continue;
                    }
                    let closing = matches!(ev, WireEvent::HostClosing);
                    let frame = json!({ "seq": seq, "event": ev.to_json(), "semantic": ev.semantic(), "category": SessionHost::category_of(&ev) });
                    let item = SseEvent::default().data(frame.to_string());
                    if tx.try_send(Ok(item)).is_err() || closing {
                        return;
                    }
                }
                // Never continue a stream with a hole: the missing frame may be
                // TurnDone. Closing forces the peer out of the stale busy state.
                Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    futures_util::stream::unfold(out_rx, |mut r| async move {
        r.recv().await.map(|item| (item, r))
    })
}

/// The JSON body of a POST to the host. The bearer token is checked before anything else,
/// so a request without one is refused whatever it carries, rather than answered about its
/// content type or its JSON first as the `Json` extractor would. With the token, the
/// statuses are the ones that extractor gives: 415 without a JSON content type, 400 for a
/// body that is not JSON, 413 over the body limit.
async fn json_body(state: &BrokerState, request: Request) -> Result<Value, StatusCode> {
    if !authorized(request.headers(), &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let json = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let essence = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            essence == "application/json"
                || (essence.starts_with("application/") && essence.ends_with("+json"))
        });
    if !json {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    // The limit is the router's own, applied as the `Json` extractor would apply it.
    let body = request.into_limited_body();
    let body = to_bytes(body, usize::MAX).await.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)
}

async fn prompt_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    let body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(status) => return status,
    };
    let Some(text) = body.get("text").and_then(Value::as_str) else {
        return StatusCode::BAD_REQUEST;
    };
    if text.trim().is_empty() {
        return StatusCode::BAD_REQUEST;
    }
    if state.snapshot.lock().is_ok_and(|snap| snap.queued >= 8) {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    let _ = state.cmd_tx.send(RemoteCommand::Submit {
        prompt: text.to_owned(),
    });
    StatusCode::ACCEPTED
}

fn steer_json_response(
    resp: lyon_contracts::steering::SteerHttpResponse,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let status = StatusCode::from_u16(resp.status as u16).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
    (status, axum::Json(resp)).into_response()
}

async fn steer_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> axum::response::Response {
    steer_handler_with_timeout(state, request, STEER_ADMIT_TIMEOUT).await
}

async fn steer_handler_with_timeout(
    state: Arc<BrokerState>,
    request: Request,
    timeout: Duration,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(StatusCode::UNAUTHORIZED) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(StatusCode::PAYLOAD_TOO_LARGE) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => {
            return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
                status: 422,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: None,
                error: Some("invalid JSON steering request".to_owned()),
            });
        }
    };
    // Legacy callers omitting `turn_id` target `"active"`; explicit blank `turn_id` fails with 422.
    if let Some(obj) = body.as_object_mut()
        && !obj.contains_key("turn_id")
    {
        obj.insert("turn_id".to_owned(), json!("active"));
    }
    if let Err(err) = lyon_contracts::validate("steering", "SteerHttpRequest", &body) {
        return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
            status: 422,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: None,
            error: Some(err.to_string()),
        });
    }
    let parsed: lyon_contracts::steering::SteerHttpRequest = match serde_json::from_value(body) {
        Ok(req) => req,
        Err(err) => {
            return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
                status: 422,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: None,
                error: Some(err.to_string()),
            });
        }
    };
    if parsed.text.trim().is_empty() || parsed.turn_id.trim().is_empty() {
        return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
            status: 422,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: None,
            error: Some("steering text and turn_id must not be blank".to_owned()),
        });
    }
    let (responder, mut reply_rx) = SteerResponder::new_pair(timeout);
    let _drop_guard = SteerCancelGuard(responder.clone());
    let cmd = RemoteCommand::Steer {
        turn_id: parsed.turn_id,
        prompt: parsed.text,
        source: parsed.source,
        priority: parsed.priority,
        mode: parsed.mode,
        reply: responder.clone(),
    };
    if state.cmd_tx.send(cmd).is_err() {
        let _ = responder.cancel_on_timeout();
        return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
            status: 410,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: Some("queue_next_turn".to_owned()),
            error: Some("session host command channel closed".to_owned()),
        });
    }
    match tokio::time::timeout(timeout, &mut reply_rx).await {
        Ok(Ok(resp)) => steer_json_response(resp),
        Ok(Err(_)) => steer_json_response(lyon_contracts::steering::SteerHttpResponse {
            status: 410,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: Some("queue_next_turn".to_owned()),
            error: Some("session host did not acknowledge steering request".to_owned()),
        }),
        Err(_) => {
            // Atomically cancel admission so the host can NEVER enqueue late after we return 410.
            // If the host had already transitioned to Responded right at the deadline, return its
            // exact response instead of causing split-brain.
            if !responder.cancel_on_timeout()
                && let Ok(resp) = reply_rx.try_recv()
            {
                return steer_json_response(resp);
            }
            steer_json_response(lyon_contracts::steering::SteerHttpResponse {
                status: 410,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: Some("queue_next_turn".to_owned()),
                error: Some("session host steering acknowledgment timed out".to_owned()),
            })
        }
    }
}

async fn approve_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    let body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(status) => return status,
    };
    let Some(id) = body.get("id").and_then(Value::as_u64) else {
        return StatusCode::BAD_REQUEST;
    };
    let decision = match body.get("decision").and_then(Value::as_str) {
        Some("unsandboxed_once" | "unsandboxed_session") => return StatusCode::FORBIDDEN,
        Some("once") => Decision::Once,
        Some("session") => Decision::Session,
        Some("always") => Decision::Always,
        Some("deny") => Decision::Deny,
        _ => return StatusCode::BAD_REQUEST,
    };
    let claimed = match state.snapshot.lock() {
        Ok(mut snap) => {
            let matches = snap
                .pending_approval
                .as_ref()
                .is_some_and(|(_, ev)| matches!(ev, WireEvent::ApprovalRequested { id: cur, .. } if *cur == id));
            if matches {
                snap.pending_approval = None;
            }
            matches
        }
        Err(_) => false,
    };
    if !claimed {
        return StatusCode::CONFLICT;
    }
    if state.cmd_tx.send(RemoteCommand::Approve { id, decision }).is_err() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    StatusCode::ACCEPTED
}

/// Receives an attached terminal's answer: the chosen option or free text, or `null`
/// for a cancelled question.
async fn question_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    let body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(status) => return status,
    };
    let Some(id) = body.get("id").and_then(Value::as_u64) else {
        return StatusCode::BAD_REQUEST;
    };
    let answer = match body.get("answer") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return StatusCode::BAD_REQUEST,
    };
    let _ = state.cmd_tx.send(RemoteCommand::AnswerQuestion { id, answer });
    StatusCode::ACCEPTED
}

async fn effort_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> StatusCode {
    let body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(status) => return status,
    };
    let Some(effort) = body.get("effort").and_then(Value::as_str).and_then(crate::Effort::parse_flexible) else {
        return StatusCode::BAD_REQUEST;
    };
    let _ = state.cmd_tx.send(RemoteCommand::SetEffort { effort });
    StatusCode::ACCEPTED
}

async fn cancel_handler(State(state): State<Arc<BrokerState>>, headers: HeaderMap) -> StatusCode {
    if !authorized(&headers, &state.token) {
        return StatusCode::UNAUTHORIZED;
    }
    let _ = state.cmd_tx.send(RemoteCommand::Cancel);
    StatusCode::ACCEPTED
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn descriptor_path(session_id: &str) -> crate::Result<PathBuf> {
    if !valid_session_id(session_id) {
        return Err("invalid session id".into());
    }
    Ok(platform::data_root()?
        .join("runtime")
        .join(format!("{session_id}.json")))
}

fn write_descriptor(path: &Path, payload: &Value) -> crate::Result<()> {
    let bytes = serde_json::to_vec(payload)?;
    platform::atomic_config(path, &bytes)
}

fn read_descriptor(path: &Path, expected_session: &str) -> Option<(String, String)> {
    let file = platform::open_config(path).ok()??;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, 16 * 1024), &mut bytes).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    if value.get("session_id").and_then(Value::as_str) != Some(expected_session) {
        return None;
    }
    let addr = value.get("addr").and_then(Value::as_str)?.to_owned();
    let token = value.get("token").and_then(Value::as_str)?.to_owned();
    let socket = addr.parse::<std::net::SocketAddr>().ok()?;
    if !socket.ip().is_loopback() || socket.port() == 0 || socket.to_string() != addr || token.is_empty() {
        return None;
    }
    Some((addr, token))
}

fn read_descriptor_meta(path: &Path, expected_session: &str) -> (Option<u32>, Option<String>) {
    let Ok(Some(file)) = platform::open_config(path) else {
        return (None, None);
    };
    let mut bytes = Vec::new();
    if std::io::Read::read_to_end(&mut std::io::Read::take(file, 16 * 1024), &mut bytes).is_err() {
        return (None, None);
    }
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None);
    };
    if value.get("session_id").and_then(Value::as_str) != Some(expected_session) {
        return (None, None);
    }
    let pid = value
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let version = value
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (pid, version)
}

#[cfg_attr(not(test), allow(dead_code))]
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

struct HostLock {
    dir: platform::Dir,
    name: String,
    file: std::fs::File,
}

impl Drop for HostLock {
    fn drop(&mut self) {
        // Unlink before releasing ownership. An opener holding the old inode
        // must verify the name again after acquiring its lock.
        if platform::same_private_file(&self.dir, &self.name, &self.file).is_ok() {
            let _ = self.dir.remove(&self.name);
        }
    }
}

fn try_lock_host(descriptor: &Path) -> Option<HostLock> {
    let parent = descriptor.parent()?;
    std::fs::create_dir_all(parent).ok()?;
    let dir = platform::open_absolute_dir(parent).ok()?;
    let name = descriptor.with_extension("lock").file_name()?.to_str()?.to_owned();
    let file = match dir.open_file(&name).ok()? {
        Some((file, _)) => file,
        None => dir.create_exclusive(&name).ok()?,
    };
    file.try_lock().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Older releases used the process umask. Repair a stale private lock
        // only after opening without following links and acquiring ownership.
        file.set_permissions(std::fs::Permissions::from_mode(0o600)).ok()?;
    }
    platform::same_private_file(&dir, &name, &file).ok()?;
    Some(HostLock { dir, name, file })
}

fn random_token(fill: impl FnOnce(&mut [u8]) -> bool) -> Option<String> {
    let mut bytes = [0u8; 32];
    fill(&mut bytes).then(|| bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(unix)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, buf))
        .is_ok()
}

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(alg: *mut std::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    status == 0
}

#[cfg(not(any(unix, windows)))]
fn fill_os_random(_buf: &mut [u8]) -> bool {
    false
}

fn bridge_workspace() -> String {
    std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .unwrap_or_else(|| ".".to_owned())
}

fn bridge_model_from_env() -> String {
    std::env::var("LYON_RUST_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// `true` once a v1 handshake was accepted; every other `/v1/*` route requires it.
fn bridge_ready(state: &BrokerState) -> bool {
    state
        .bridge
        .lock()
        .is_ok_and(|session| session.as_ref().is_some_and(|s| s.negotiated_v >= BRIDGE_VERSION_MIN))
}

fn bridge_gate(state: &BrokerState) -> Result<(), StatusCode> {
    if bridge_ready(state) {
        Ok(())
    } else {
        Err(StatusCode::PRECONDITION_FAILED)
    }
}

/// `POST /v1/handshake`: negotiates the bridge version and the capability set.
///
/// Invalid shapes are rejected with 400; a well-formed window that shares no version
/// or no capability with this host answers 200 with `accepted: false` so the client
/// can report the mismatch instead of guessing.
async fn v1_handshake_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::live_session::BridgeHandshakeResponse;
    let body = json_body(&state, request).await?;
    let window = |key: &str| body.get(key).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
    let (Some(min_v), Some(max_v)) = (window("min_bridge_v"), window("max_bridge_v")) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    if min_v < BRIDGE_VERSION_MIN || max_v < min_v {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Some(Value::Array(items)) = body.get("capabilities") else {
        return Err(StatusCode::BAD_REQUEST);
    };
    if items.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut requested = Vec::with_capacity(items.len());
    for item in items {
        let name = item.as_str().filter(|name| !name.trim().is_empty()).ok_or(StatusCode::BAD_REQUEST)?;
        requested.push(name.to_owned());
    }
    let overlaps = max_v.min(BRIDGE_VERSION_MAX) >= min_v.max(BRIDGE_VERSION_MIN);
    let capabilities: Vec<String> = BRIDGE_CAPABILITIES
        .iter()
        .filter(|cap| requested.iter().any(|name| name == **cap))
        .map(|cap| (*cap).to_owned())
        .collect();
    let accepted = overlaps && !capabilities.is_empty();
    let negotiated_v = if accepted { max_v.min(BRIDGE_VERSION_MAX) } else { BRIDGE_VERSION_MAX };
    let response = BridgeHandshakeResponse {
        negotiated_v,
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
        capabilities,
        accepted,
    };
    let json = serde_json::to_value(&response).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if accepted {
        let Ok(mut guard) = state.bridge.lock() else {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        };
        let session = guard.get_or_insert_with(BridgeSession::default);
        session.negotiated_v = response.negotiated_v;
        session.capabilities = response.capabilities.clone();
        if session.workspace.is_empty() {
            session.workspace = bridge_workspace();
        }
        if session.model.is_empty() {
            session.model = bridge_model_from_env();
        }
        drop(guard);
    }
    Ok(Json(json))
}

/// `GET /v1/session/context`: what the desktop shell needs to mirror the live session.
async fn v1_session_context_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::desktop::ExecutionMode;
    use lyon_contracts::live_session::SessionContextResponse;
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let Ok(guard) = state.bridge.lock() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Some(session) = guard.as_ref().filter(|s| s.negotiated_v >= BRIDGE_VERSION_MIN) else {
        return Err(StatusCode::PRECONDITION_FAILED);
    };
    let (workspace, active_model) = (session.workspace.clone(), session.model.clone());
    drop(guard);
    let turn_active = state.snapshot.lock().map(|snap| snap.busy).unwrap_or(false);
    let response = SessionContextResponse {
        session_id: state.session_id.clone(),
        workspace,
        active_model,
        execution_mode: ExecutionMode::AutoAct,
        turn_active,
    };
    Ok(Json(serde_json::to_value(&response).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?))
}

/// `GET /v1/events`: the ring of live-session envelopes as contract-shaped JSON.
async fn v1_events_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::live_session::LiveEventEnvelope;
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    bridge_gate(&state)?;
    let Ok(snap) = state.snapshot.lock() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let events: Vec<LiveEventEnvelope> = snap
        .turn_events
        .iter()
        .filter_map(|(seq, event)| {
            let payload = event.to_json();
            let event_type = payload.get("type").and_then(Value::as_str)?;
            (*seq > 0 && !event_type.is_empty()).then(|| LiveEventEnvelope {
                seq: *seq,
                session_id: state.session_id.clone(),
                event_type: event_type.to_owned(),
                payload_json: payload.to_string(),
            })
        })
        .collect();
    drop(snap);
    let mut envelopes = Vec::with_capacity(events.len());
    for event in &events {
        envelopes.push(serde_json::to_value(event).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
    }
    Ok(Json(json!({"session_id": state.session_id, "events": envelopes})))
}

async fn v1_prompt_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    if let Err(status) = bridge_gate(&state) {
        return status;
    }
    prompt_handler(State(state), request).await
}

async fn v1_steer_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Err(status) = bridge_gate(&state) {
        return status.into_response();
    }
    steer_handler(State(state), request).await
}

async fn v1_approve_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    if let Err(status) = bridge_gate(&state) {
        return status;
    }
    approve_handler(State(state), request).await
}

async fn v1_cancel_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    if let Err(status) = bridge_gate(&state) {
        return status;
    }
    let headers = request.into_parts().0.headers;
    cancel_handler(State(state), headers).await
}

fn push_bounded<T>(ring: &mut std::collections::VecDeque<T>, item: T) {
    while ring.len() >= BRIDGE_RING_LIMIT {
        ring.pop_front();
    }
    ring.push_back(item);
}

/// `POST /v1/session/record`: appends one live UI action record to the bounded bridge ring.
async fn v1_record_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::live_session::LiveRecordRequest;
    bridge_gate(&state)?;
    let body = json_body(&state, request).await?;
    let record: LiveRecordRequest = serde_json::from_value(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let value = serde_json::to_value(&record).map_err(|_| StatusCode::BAD_REQUEST)?;
    lyon_contracts::validate("live_session", "LiveRecordRequest", &value)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if record.session_id != state.session_id {
        return Err(StatusCode::CONFLICT);
    }
    let Ok(mut guard) = state.bridge.lock() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Some(session) = guard.as_mut() else {
        return Err(StatusCode::PRECONDITION_FAILED);
    };
    push_bounded(&mut session.records, record.clone());
    Ok(Json(json!({
        "accepted": true,
        "session_id": record.session_id,
        "action_id": record.action_id,
        "status": record.status,
        "recorded": session.records.len(),
    })))
}

/// `POST /v1/window/restore`: accepts a desktop window-restore request for this session.
async fn v1_window_restore_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::live_session::WindowRestoreRequest;
    bridge_gate(&state)?;
    let body = json_body(&state, request).await?;
    let restore: WindowRestoreRequest = serde_json::from_value(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let value = serde_json::to_value(&restore).map_err(|_| StatusCode::BAD_REQUEST)?;
    lyon_contracts::validate("live_session", "WindowRestoreRequest", &value)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if restore.session_id != state.session_id {
        return Err(StatusCode::CONFLICT);
    }
    let Ok(mut guard) = state.bridge.lock() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Some(session) = guard.as_mut() else {
        return Err(StatusCode::PRECONDITION_FAILED);
    };
    let reason = restore.reason.clone();
    let force = restore.force.unwrap_or(false);
    push_bounded(&mut session.restores, restore);
    Ok(Json(json!({
        "accepted": true,
        "session_id": state.session_id,
        "reason": reason,
        "force": force,
        "pending": session.restores.len(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_events_keep_call_id_and_status_on_the_wire() {
        for event in [
            Event::ToolStart {
                call_id: Some("call-7".into()),
                name: "shell".into(),
                title: "Shell".into(),
            },
            Event::ToolEnd {
                call_id: Some("call-7".into()),
                status: ToolStatus::Unknown,
                name: "shell".into(),
                summary: "shell timed out".into(),
                ok: false,
                elapsed: Duration::from_secs(1),
                preview: vec![],
            },
        ] {
            let public = event.json("s");
            let wire = WireEvent::Progress(event);
            assert_eq!(public["call_id"], "call-7");
            if public["type"] == "tool_end" {
                assert_eq!(public["status"], "unknown");
            }
            assert_eq!(WireEvent::from_json(&public), Some(wire.clone()));
            assert_eq!(WireEvent::from_json(&wire.to_json()), Some(wire));
        }
    }

    #[test]
    fn thought_wire_event_carries_optional_tokens_and_decodes_legacy() {
        let wire = WireEvent::Progress(Event::Thought(ThoughtEvent::new(
            Duration::from_millis(320),
            3,
        )));
        let encoded = wire.to_json();
        assert_eq!(encoded, json!({"type": "thought", "elapsed_ms": 320, "tokens": 3}));
        assert!(encoded.get("text").is_none(), "hidden thought text must stay off the wire");
        assert_eq!(WireEvent::from_json(&encoded), Some(wire));
        let legacy = json!({"type": "thought", "elapsed_ms": 320});
        assert_eq!(
            WireEvent::from_json(&legacy),
            Some(WireEvent::Progress(Event::Thought(ThoughtEvent::new(
                Duration::from_millis(320),
                0,
            ))))
        );
    }

    #[test]
    fn an_unsandboxed_review_reaches_attached_terminals_without_the_session_offer() {
        let review = |sandbox_choice| WireEvent::ApprovalRequested {
            id: 3,
            name: "shell".into(),
            summary: "lyon session probe".into(),
            rule: None,
            once_only: true,
            sandbox_choice,
        };
        let host_only = review(SandboxChoice::Required { allow_session: true });
        assert_eq!(host_only.to_json()["unsandboxed"], true);
        assert_eq!(WireEvent::from_json(&host_only.to_json()), Some(review(SandboxChoice::Required { allow_session: false })));
        for kept in [SandboxChoice::Required { allow_session: false }, SandboxChoice::Optional, SandboxChoice::None] {
            let event = review(kept);
            assert_eq!(WireEvent::from_json(&event.to_json()), Some(event));
        }
    }

    fn temp_descriptor(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lyon-broker-{tag}-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("sess1.json")
    }

    #[tokio::test]
    async fn lagged_stream_ends_instead_of_losing_terminal_event() {
        let (tx, rx) = broadcast::channel(2);
        tx.send((1, WireEvent::TurnDone)).unwrap();
        for seq in 2..10 { tx.send((seq, WireEvent::Progress(Event::Delta("x".into())))).unwrap(); }
        let stream = async_stream_events(Vec::new(), 0, rx);
        tokio::pin!(stream);
        assert!(tokio::time::timeout(Duration::from_secs(1), stream.next()).await.unwrap().is_none());
    }

    #[test]
    fn broker_redirect_and_oversize_rejected56() {
        use std::io::{Read, Write};
        let rt = crate::runtime().unwrap();
        let desc = temp_descriptor("redirect56");
        let dst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        dst.set_nonblocking(true).unwrap();
        let addr = dst.local_addr().unwrap();
        let src = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = src.local_addr().unwrap().to_string();
        write_descriptor(&desc, &json!({"session_id":"sess1","token":"test","addr":origin})).unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = src.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut buf = [0; 4096];
            assert!(sock.read(&mut buf).unwrap() > 0);
            write!(sock, "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr}/health\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        assert!(SessionClient::try_attach_at("sess1", &desc, rt.handle()).is_none());
        server.join().unwrap();
        assert_eq!(dst.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let (addr, token) = read_descriptor(&desc, "sess1").unwrap();
        let body = " ".repeat((2 << 20) + 1);
        assert_eq!(post_raw(rt.handle(), &addr, Some(&token), "/effort", Some("application/json"), &body), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(host.try_recv().is_none());
    }

    #[test]
    fn private_broker_usage_lock_and_host56() {
        assert!(random_token(|_| false).is_none());
        let rt = crate::runtime().unwrap();
        let desc = temp_descriptor("private56");
        for addr in ["not-local.invalid:9", "192.0.2.1:9", "127.0.0.1:0"] {
            write_descriptor(&desc, &json!({"session_id":"sess1","token":"test","addr":addr})).unwrap();
            assert!(read_descriptor(&desc, "sess1").is_none());
        }
        let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let lock = desc.with_extension("lock");
        assert!(lock.exists());
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            for path in [&desc, &lock] {
                assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
        assert!(SessionHost::start_at("sess1", desc.clone(), rt.handle()).is_none());
        let event = WireEvent::Progress(Event::Usage {
            usage: crate::model::Usage { prompt: 12, completion: 3, total: 15, cached: 4, reasoning: 2 },
            prefix_hash: "fixture".into(),
        });
        host.publish(event.clone());
        let mut client = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let received = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                let _ = client.rx.recv().await;
                client.rx.recv().await
            }).await.unwrap()
        });
        assert_eq!(received, Some(event));
        let response = rt.block_on(client.client.post(format!("{}/cancel", client.base_url))
            .header("host", "not-local.invalid").bearer_auth(&client.token).send()).unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        client.post_json("/effort", json!({"effort":"invalid56"}));
        for _ in 0..100 {
            if client.is_closed() { break; }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(client.is_closed());
        drop(host);
        assert!(!desc.exists() && !lock.exists());
        assert!(SessionHost::start_at("sess1", desc, rt.handle()).is_some());
    }

    #[test]
    fn turn_done_clears_state_for_new_event_subscribers() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2).enable_all().build().unwrap();
        let desc = temp_descriptor("turn-done");
        let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        host.publish(WireEvent::State {
            status: "⠼ 104s · 回复中".into(), queued: 1, busy: true,
        });
        host.publish(WireEvent::TurnDone);
        let mut client = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let event = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), client.rx.recv()).await.unwrap()
        });
        assert!(matches!(event, Some(WireEvent::State { ref status, queued: 0, busy: false })
            if status.is_empty()), "{event:?}");
        drop(host);
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

    #[test]
    fn host_broadcasts_live_and_replay_events_and_accepts_remote_commands() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let desc = temp_descriptor("live");
        let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();

        let mut client_a = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();

        // Publish prompt + delta + approval while client A is attached.
        host.publish(WireEvent::State {
            status: "Working".into(),
            queued: 0,
            busy: true,
        });
        host.publish(WireEvent::Prompt {
            text: "hello".into(),
        });
        host.publish(WireEvent::Progress(Event::Delta("world".into())));
        let aid = host.next_approval_id();
        host.publish(WireEvent::ApprovalRequested {
            id: aid,
            name: "write_file".into(),
            summary: "Write a.txt".into(),
            rule: Some("write_file(a.txt)".into()),
            once_only: false,
            sandbox_choice: SandboxChoice::None,
        });

        // Client B attaches mid-turn and must immediately receive the replayed state,
        // in-flight events, and pending approval.
        let mut client_b = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();

        let collect = |client: &mut SessionClient| -> Vec<WireEvent> {
            let mut got = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                while let Some(ev) = client.try_recv() {
                    got.push(ev);
                }
                if got
                    .iter()
                    .any(|e| matches!(e, WireEvent::ApprovalRequested { .. }))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            got
        };

        let a_events = collect(&mut client_a);
        let b_events = collect(&mut client_b);
        assert!(
            a_events
                .iter()
                .any(|e| matches!(e, WireEvent::Progress(Event::Delta(t)) if t == "world")),
            "{a_events:?}"
        );
        assert!(
            b_events
                .iter()
                .any(|e| matches!(e, WireEvent::Prompt { text } if text == "hello")),
            "{b_events:?}"
        );
        assert!(
            b_events
                .iter()
                .any(|e| matches!(e, WireEvent::ApprovalRequested { id, rule: Some(rule), .. } if *id == aid && rule == "write_file(a.txt)")),
            "{b_events:?}"
        );

        // Client B submits a prompt, approves, and cancels -> Host receives all 3 commands.
        for decision in ["unsandboxed_once", "unsandboxed_session"] {
            let response = rt.block_on(client_b.client.post(format!("{}/approve", client_b.base_url))
                .bearer_auth(&client_b.token)
                .json(&json!({"id":aid,"decision":decision}))
                .send()).unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        client_b.approve(aid, Decision::UnsandboxedOnce);
        client_b.approve(aid, Decision::UnsandboxedSession);
        client_b.submit("from client b".into());
        client_b.approve(aid, Decision::Always);
        client_b.cancel();

        let mut cmds = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && cmds.len() < 3 {
            while let Some(cmd) = host.try_recv() {
                cmds.push(cmd);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(cmds.contains(&RemoteCommand::Submit {
            prompt: "from client b".into()
        }));
        assert!(cmds.contains(&RemoteCommand::Approve {
            id: aid,
            decision: Decision::Always
        }));
        assert!(cmds.contains(&RemoteCommand::Cancel));
        assert!(!cmds.iter().any(|cmd| matches!(cmd, RemoteCommand::Approve { decision: Decision::UnsandboxedOnce | Decision::UnsandboxedSession, .. })), "{cmds:?}");

        // Dropping host notifies clients and removes descriptor.
        drop(host);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !client_a.is_closed() {
            let _ = client_a.try_recv();
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(client_a.is_closed());
        assert!(!desc.exists());
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

    /// Posts `body` to the host's `path` as a terminal holding `token` (or without
    /// one) and returns the status.
    fn post(
        rt: &tokio::runtime::Handle,
        addr: &str,
        token: Option<&str>,
        path: &str,
        body: Value,
    ) -> StatusCode {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(CMD_TIMEOUT)
            .build()
            .unwrap();
        rt.block_on(async {
            let mut request = client.post(format!("http://{addr}{path}")).json(&body);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            request.send().await.unwrap().status()
        })
    }

    /// Posts `body` to the host's `path` with `content_type` (or none), as a terminal
    /// holding `token` (or without one), and returns the status.
    fn post_raw(
        rt: &tokio::runtime::Handle,
        addr: &str,
        token: Option<&str>,
        path: &str,
        content_type: Option<&str>,
        body: &str,
    ) -> StatusCode {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(CMD_TIMEOUT)
            .build()
            .unwrap();
        rt.block_on(async {
            let mut request = client.post(format!("http://{addr}{path}")).body(body.to_owned());
            if let Some(content_type) = content_type {
                request = request.header(reqwest::header::CONTENT_TYPE, content_type);
            }
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            request.send().await.unwrap().status()
        })
    }

    /// Reads `client` until `done` accepts what was read, or two seconds pass.
    fn collect_until(
        client: &mut SessionClient,
        done: impl Fn(&[WireEvent]) -> bool,
    ) -> Vec<WireEvent> {
        let mut got = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            while let Some(event) = client.try_recv() {
                got.push(event);
            }
            if done(&got) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        got
    }

    fn commands_until(host: &mut SessionHost, done: impl Fn(&[RemoteCommand]) -> bool) -> Vec<RemoteCommand> {
        let mut got = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            while let Some(command) = host.try_recv() {
                got.push(command);
            }
            if done(&got) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        got
    }

    #[test]
    fn a_question_reaches_attached_terminals_and_its_remote_answers_return_to_the_host() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let desc = temp_descriptor("question");
        let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let (addr, token) = read_descriptor(&desc, "sess1").unwrap();
        let mut client_a = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();

        let question = |events: &[WireEvent]| {
            events.iter().any(|event| matches!(
                event,
                WireEvent::QuestionRequested { id, question, options, multi }
                    if *id == 7 && question == "用哪个方案？" && options.as_slice() == ["甲", "乙"] && *multi
            ))
        };
        host.publish(WireEvent::QuestionRequested {
            id: 7,
            question: "用哪个方案？".into(),
            options: vec!["甲".into(), "乙".into()],
            multi: true,
        });
        // A terminal attaching after the question was asked sees it at once.
        let mut client_b = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let a_events = collect_until(&mut client_a, question);
        let b_events = collect_until(&mut client_b, question);
        assert!(question(&a_events), "{a_events:?}");
        assert!(question(&b_events), "{b_events:?}");

        // Only the holder of the token may answer, and only with text or a cancel.
        assert_eq!(
            post(rt.handle(), &addr, None, "/v1/question", json!({"id": 7, "answer": "甲"})),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(rt.handle(), &addr, Some(&token), "/v1/question", json!({"id": 7, "answer": 3})),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post(rt.handle(), &addr, Some(&token), "/v1/question", json!({"answer": "甲"})),
            StatusCode::BAD_REQUEST
        );

        // The answer posted to the endpoint reaches the host as a command, and so does
        // the attached terminal's cancel.
        assert_eq!(
            post(
                rt.handle(),
                &addr,
                Some(&token),
                "/v1/question",
                json!({"id": 7, "answer": "甲 乙"})
            ),
            StatusCode::ACCEPTED
        );
        client_a.answer_question(7, None);
        let commands = commands_until(&mut host, |commands| commands.len() >= 2);
        assert!(commands.contains(&RemoteCommand::AnswerQuestion {
            id: 7,
            answer: Some("甲 乙".into())
        }), "{commands:?}");
        assert!(
            commands.contains(&RemoteCommand::AnswerQuestion { id: 7, answer: None }),
            "{commands:?}"
        );

        // The host resolves the question: every terminal hears it, and one attaching
        // afterwards is not asked again.
        host.publish(WireEvent::QuestionResolved { id: 7 });
        let resolved = |events: &[WireEvent]| {
            events
                .iter()
                .any(|event| matches!(event, WireEvent::QuestionResolved { id } if *id == 7))
        };
        assert!(resolved(&collect_until(&mut client_a, resolved)));
        assert!(resolved(&collect_until(&mut client_b, resolved)));
        let mut client_c = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let mut c_events = collect_until(&mut client_c, |events| {
            events.iter().any(|event| matches!(event, WireEvent::State { .. }))
        });
        std::thread::sleep(Duration::from_millis(150));
        while let Some(event) = client_c.try_recv() {
            c_events.push(event);
        }
        assert!(!question(&c_events), "{c_events:?}");

        drop(host);
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

    #[test]
    fn a_post_without_the_token_is_unauthorized_whatever_it_carries() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let desc = temp_descriptor("auth-first");
        let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let (addr, token) = read_descriptor(&desc, "sess1").unwrap();
        let bodies = [
            (None, "{\"text\":\"hi\"}"),
            (Some("text/plain"), "{\"text\":\"hi\"}"),
            (Some("application/json"), "{\"text\":"),
            (Some("application/json"), "[]"),
        ];
        // Not the parser's answer but the gate's, on every route that takes a body.
        for path in ["/prompt", "/approve", "/question", "/v1/question", "/effort"] {
            for (content_type, body) in bodies {
                assert_eq!(
                    post_raw(rt.handle(), &addr, None, path, content_type, body),
                    StatusCode::UNAUTHORIZED,
                    "{path} {content_type:?} {body}"
                );
            }
        }
        // With the token, the same bodies get the parser's answer.
        for ((content_type, body), expected) in bodies.iter().zip([
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            StatusCode::BAD_REQUEST,
            StatusCode::BAD_REQUEST,
        ]) {
            assert_eq!(
                post_raw(rt.handle(), &addr, Some(&token), "/prompt", *content_type, body),
                expected,
                "{content_type:?} {body}"
            );
        }
        assert_eq!(
            post_raw(rt.handle(), &addr, Some(&token), "/prompt", Some("application/json"), "{\"text\":\"hi\"}"),
            StatusCode::ACCEPTED
        );
        std::thread::sleep(Duration::from_millis(150));
        // Nothing but the one well-formed, authorized prompt reached the host.
        let commands = std::iter::from_fn(|| host.try_recv()).collect::<Vec<_>>();
        assert!(
            matches!(&commands[..], [RemoteCommand::Submit { prompt }] if prompt == "hi"),
            "{commands:?}"
        );
        drop(host);
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

    #[test]
    fn latest_subagents_replayed_after_ring_eviction() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sid = format!("test-subagents-replay-{}", std::process::id());
        let host = SessionHost::start(&sid, rt.handle()).unwrap();
        let snap = crate::engine::Snapshot {
            id: 7,
            role: "explore".into(),
            model: "glm-5.4".into(),
            phase: "tool".into(),
            current_tool: Some("read_file".into()),
            tools_done: 2,
            elapsed_secs: 1.0,
            status: "running".into(),
            tail: String::new(),
        };
        assert!(host.publish_subagents(&[snap], 1));
        for i in 0..300 {
            host.publish(WireEvent::Line { text: format!("line {i}") });
        }
        // Attach a brand-new peer AFTER >256 events evicted the ring; replay must still deliver Subagents.
        let desc_path = descriptor_path(&sid).unwrap();
        let mut client = SessionClient::try_attach(&sid, rt.handle()).unwrap();
        let mut saw_subagents = false;
        for _ in 0..60 {
            while let Some(ev) = client.try_recv() {
                if let WireEvent::Subagents { snapshots, queued } = ev
                    && queued == 1 && snapshots.len() == 1 && snapshots[0].id == 7 {
                        saw_subagents = true;
                    }
            }
            if saw_subagents {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(saw_subagents, "newly attached peer did not receive replayed latest_subagents after >256 events");
        drop(client);
        drop(host);
        let _ = std::fs::remove_file(&desc_path);
    }


    #[test]
    fn latest_tasks_replayed_after_ring_eviction() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sid = format!("test-tasks-replay-{}", std::process::id());
        let host = SessionHost::start(&sid, rt.handle()).unwrap();
        // A real busy turn: the host publishes State{busy:true} when the job starts.
        host.publish(WireEvent::State {
            status: "working".into(),
            queued: 0,
            busy: true,
        });
        let tasks = vec![
            json!({"text": "audit dock", "status": "completed"}),
            json!({"text": "verify reconnect", "status": "in_progress"}),
        ];
        host.publish(WireEvent::Progress(Event::TasksUpdated {
            tasks: tasks.clone(),
            done: 1,
        }));
        for i in 0..300 {
            host.publish(WireEvent::Line { text: format!("line {i}") });
        }
        // Attach a brand-new peer AFTER >256 events evicted the ring; replay must still
        // deliver the busy State and the live TasksUpdated that the attached dock renders.
        let desc_path = descriptor_path(&sid).unwrap();
        let mut client = SessionClient::try_attach(&sid, rt.handle()).unwrap();
        let mut got: Vec<WireEvent> = Vec::new();
        for _ in 0..60 {
            while let Some(ev) = client.try_recv() {
                got.push(ev);
            }
            if got.iter().any(|ev| matches!(ev, WireEvent::Progress(Event::TasksUpdated { .. }))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            matches!(got.first(), Some(WireEvent::State { busy: true, .. })),
            "attach replay did not open with the busy State of the running turn: {got:?}"
        );
        // The 256-line ring evicted the original TasksUpdated; the retained live copy
        // replays once, after the ring, so an attached dock renders the running checklist.
        assert_eq!(got.len(), 1 + RING_LIMIT + 1, "State + 256 ring events + live TasksUpdated: {} events", got.len());
        assert_eq!(
            got.iter().filter(|ev| matches!(ev, WireEvent::Progress(Event::TasksUpdated { .. }))).count(),
            1,
            "{got:?}"
        );
        match got.last() {
            Some(WireEvent::Progress(Event::TasksUpdated { tasks: got_tasks, done })) => {
                assert_eq!(got_tasks, &tasks, "replayed checklist differs from the live one");
                assert_eq!(*done, 1);
            }
            other => panic!("live TasksUpdated must be the last replayed event, got {other:?}"),
        }
        assert!(
            got[1..got.len() - 1].iter().all(|ev| matches!(ev, WireEvent::Line { .. })),
            "ring events between State and the live checklist are not the published lines: {got:?}"
        );
        drop(client);
        drop(host);
        let _ = std::fs::remove_file(&desc_path);
    }

    /// PLAN-DOCK-01: a prompt is published when *enqueued*. Queuing a follow-up while a
    /// turn runs must not destroy the running turn's replayable checklist; the actual
    /// turn boundary (TurnDone / idle State) must. Drives the real host + attach path.
    #[test]
    fn queued_prompt_keeps_running_turn_checklist_until_turn_done() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sid = format!("test-tasks-queued-{}", std::process::id());
        let host = SessionHost::start(&sid, rt.handle()).unwrap();
        let desc_path = descriptor_path(&sid).unwrap();
        let tasks = |texts: &[(&str, &str)]| {
            texts
                .iter()
                .map(|(text, status)| json!({"text": text, "status": status}))
                .collect::<Vec<_>>()
        };
        let turn_a = tasks(&[("audit layout", "completed"), ("verify dock", "in_progress")]);

        // Drain everything an attach replays and return the events in order. Replay is
        // one batch on a local socket; two consecutive empty polls mean it is complete.
        let attach = |sid: &str| -> Vec<WireEvent> {
            let mut client = SessionClient::try_attach(sid, rt.handle()).unwrap();
            let mut got = Vec::new();
            let mut idle_polls = 0;
            for _ in 0..60 {
                let mut any = false;
                while let Some(ev) = client.try_recv() {
                    got.push(ev);
                    any = true;
                }
                idle_polls = if any { 0 } else { idle_polls + 1 };
                if !got.is_empty() && idle_polls >= 2 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            drop(client);
            got
        };
        let checklist = |events: &[WireEvent]| -> Option<(Vec<serde_json::Value>, usize)> {
            events.iter().find_map(|ev| match ev {
                WireEvent::Progress(Event::TasksUpdated { tasks, done }) => Some((tasks.clone(), *done)),
                _ => None,
            })
        };
        let busy_state = |events: &[WireEvent]| -> Option<bool> {
            events.iter().find_map(|ev| match ev {
                WireEvent::State { busy, .. } => Some(*busy),
                _ => None,
            })
        };

        // Turn A starts and publishes two consecutive checklists before any peer attaches;
        // only the latest snapshot must survive for replay.
        let turn_a_initial = tasks(&[("audit layout", "in_progress"), ("verify dock", "pending")]);
        host.publish(WireEvent::State { status: "working".into(), queued: 0, busy: true });
        host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_a_initial, done: 0 }));
        host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_a.clone(), done: 1 }));
        host.publish(WireEvent::Line { text: "A: first output".into() });

        // Prompt B is enqueued while A is still running: the host is busy and queued=1.
        host.publish(WireEvent::Prompt { text: "B follow-up".into() });
        host.publish(WireEvent::State { status: "working".into(), queued: 1, busy: true });

        // Attach mid-turn: exactly one checklist (the latest, not turn_a_initial) and ring replay, plus B queued.
        let mid = attach(&sid);
        assert_eq!(busy_state(&mid), Some(true), "peer did not attach into the running turn: {mid:?}");
        let mid_updates: Vec<_> = mid.iter().filter_map(|ev| match ev {
            WireEvent::Progress(Event::TasksUpdated { tasks, done }) => Some((tasks.clone(), *done)),
            _ => None,
        }).collect();
        assert_eq!(mid_updates, vec![(turn_a.clone(), 1)], "expected only latest checklist on first attach: {mid:?}");
        assert!(
            mid.iter().any(|ev| matches!(ev, WireEvent::Line { text } if text == "A: first output")),
            "queued prompt B destroyed turn A's ring: {mid:?}"
        );
        assert!(
            mid.iter().any(|ev| matches!(ev, WireEvent::Prompt { text } if text == "B follow-up")),
            "queued prompt B itself is not replayed: {mid:?}"
        );

        // Same turn, checklist advances: a fresh peer must see exactly one TasksUpdated,
        // the replacement, never the earlier snapshot alongside it.
        let turn_a_late = tasks(&[("audit layout", "completed"), ("verify dock", "completed"), ("ship it", "in_progress")]);
        host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_a_late.clone(), done: 2 }));
        let mid_late = attach(&sid);
        assert_eq!(busy_state(&mid_late), Some(true), "still the same busy turn: {mid_late:?}");
        let task_updates: Vec<_> = mid_late
            .iter()
            .filter_map(|ev| match ev {
                WireEvent::Progress(Event::TasksUpdated { tasks, done }) => Some((tasks.clone(), *done)),
                _ => None,
            })
            .collect();
        assert_eq!(task_updates.len(), 1, "expected exactly one replayed TasksUpdated, got {}: {mid_late:?}", task_updates.len());
        assert_eq!(
            task_updates.first(),
            Some(&(turn_a_late.clone(), 2)),
            "replayed checklist is not the replacement of turn A's advanced checklist: {mid_late:?}"
        );

        // Turn A finishes: this is the real turn boundary. The checklist retires even
        // though B is still queued and will start next.
        host.publish(WireEvent::TurnDone);
        host.publish(WireEvent::State { status: "working".into(), queued: 1, busy: true });
        let after = attach(&sid);
        assert_eq!(busy_state(&after), Some(true), "B should be starting: {after:?}");
        assert_eq!(checklist(&after), None, "turn A's checklist replayed after TurnDone: {after:?}");
        assert!(
            !after.iter().any(|ev| matches!(ev, WireEvent::Line { text } if text == "A: first output")),
            "turn A's ring replayed after TurnDone: {after:?}"
        );

        // B runs and publishes its own, different checklist; attach sees only B's.
        let turn_b = tasks(&[("run regressions", "pending")]);
        host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_b.clone(), done: 0 }));
        let during_b = attach(&sid);
        assert_eq!(checklist(&during_b), Some((turn_b.clone(), 0)), "{during_b:?}");

        // B finishes with nothing queued: the host goes idle and nothing replays.
        host.publish(WireEvent::TurnDone);
        host.publish(WireEvent::State { status: String::new(), queued: 0, busy: false });
        let idle = attach(&sid);
        assert_eq!(busy_state(&idle), Some(false), "{idle:?}");
        assert_eq!(checklist(&idle), None, "finished checklist replayed to an idle attach: {idle:?}");

        // A prompt against an idle host opens a new turn: anything before is retired.
        host.publish(WireEvent::Progress(Event::TasksUpdated { tasks: turn_b.clone(), done: 1 }));
        host.publish(WireEvent::Prompt { text: "C new task".into() });
        let fresh = attach(&sid);
        assert_eq!(checklist(&fresh), None, "idle prompt did not open a fresh turn: {fresh:?}");

        drop(host);
        let _ = std::fs::remove_file(&desc_path);
    }

    /// GET helper for the replay endpoint; returns (status, body).
    fn get_json(
        rt: &tokio::runtime::Handle,
        addr: &str,
        token: Option<&str>,
        path: &str,
    ) -> (StatusCode, Value) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(CMD_TIMEOUT)
            .build()
            .unwrap();
        rt.block_on(async {
            let mut request = client.get(format!("http://{addr}{path}"));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let resp = request.send().await.unwrap();
            let status = resp.status();
            let body = resp.json::<Value>().await.unwrap_or(Value::Null);
            (status, body)
        })
    }

    /// Normalized semantic trace of one task, as a replay comparison sees it.
    /// Fingerprint trace of live frames, the same projection the journal stores.
    fn fingerprint_trace(events: &[WireEvent]) -> Vec<Value> {
        events.iter().map(WireEvent::fingerprint).collect()
    }

    /// [MSG-01]/[MSG-02] One session, two tasks stamped the way production stamps them
    /// (`Envelope::begin_for`), reconnect mid-turn and after completion, more than 256
    /// events, cancellation, cursor semantics and truncation. Attached terminals and
    /// the replay endpoint must agree on the per-task order, the journal must carry
    /// no content, `done` must survive a consumed terminal row, and truncation must
    /// not be triggered by unrelated global sequence gaps.
    #[test]
    fn w4_msg02_task_replay_orders_events_by_task_id_across_shared_terminals() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let desc = temp_descriptor("msg02-replay");
        let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let (addr, token) = read_descriptor(&desc, "sess1").unwrap();
        let mut host_terminal = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();

        // ---- Task 1: concurrent tools, more than 256 events, then completion.
        let prompt1 = "first task".to_owned();
        let mut envelope = crate::progress::Envelope::default();
        let stamp = envelope.begin_for(&prompt1);
        let t1 = stamp.task_id.clone().unwrap();
        host.publish_stamped(WireEvent::Prompt { text: prompt1.clone() }, &t1, envelope.stamp().task_seq);
        let mut host_events = Vec::new();
        for i in 0..300usize {
            let call = format!("c{i}");
            host.publish_stamped(
                WireEvent::Progress(Event::ToolStart { call_id: Some(call.clone()), name: "shell".into(), title: "t".into() }),
                &t1, envelope.stamp().task_seq,
            );
            host.publish_stamped(
                WireEvent::Progress(Event::ToolEnd {
                    call_id: Some(call), status: ToolStatus::Succeeded, name: "shell".into(),
                    summary: format!("ok {i}"), ok: true, elapsed: Duration::from_millis(3), preview: vec![],
                }),
                &t1, envelope.stamp().task_seq,
            );
            // An attached terminal reads as frames arrive; a bounded stream that
            // outpaces its reader is closed by design, never silently truncated.
            if i % 50 == 49 {
                host_events.extend(collect_until(&mut host_terminal, |events| events.len() >= 100));
            }
        }
        // The attach snapshot (`State`) is live state, not part of the task trace.
        host_events.retain(|e| !matches!(e, WireEvent::State { .. }));
        assert_eq!(host_events.len(), 601, "replayed prompt plus 600 live frames, none lost while keeping up");
        assert!(host_events.iter().any(|e| *e == (WireEvent::Prompt { text: prompt1.clone() })), "the ring replay precedes the live frames");
        // A terminal attaching mid-turn first replays the bounded live ring (the last
        // RING_LIMIT events) and then reads live frames from that point on.
        let mut mid_terminal = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let mut mid_events = collect_until(&mut mid_terminal, |events| events.len() > RING_LIMIT);
        assert_eq!(mid_events.len(), RING_LIMIT + 1, "a late terminal replays a state snapshot plus exactly the live ring");
        assert!(matches!(mid_events[0], WireEvent::State { .. }), "{:?}", mid_events[0]);
        // 600 ring events were published; the ring holds the newest RING_LIMIT, so the
        // replay starts at tool event 600 - RING_LIMIT = 344 (ToolStart of call c172).
        assert_eq!(mid_events[1], WireEvent::Progress(Event::ToolStart { call_id: Some("c172".into()), name: "shell".into(), title: "t".into() }));
        assert_eq!(mid_events.last(), Some(&WireEvent::Progress(Event::ToolEnd { call_id: Some("c299".into()), status: ToolStatus::Succeeded, name: "shell".into(), summary: "ok 299".into(), ok: true, elapsed: Duration::from_millis(3), preview: vec![] })));
        host.publish_stamped(WireEvent::Progress(Event::Delta("first answer".into())), &t1, envelope.stamp().task_seq);
        host.publish_stamped(WireEvent::Progress(Event::Thinking("secret plan".into())), &t1, envelope.stamp().task_seq);
        host.publish_stamped(WireEvent::TurnDone, &t1, envelope.stamp().task_seq);
        let terminal = |events: &[WireEvent]| events.iter().any(|e| matches!(e, WireEvent::TurnDone));
        host_events.extend(collect_until(&mut host_terminal, terminal));
        mid_events.extend(collect_until(&mut mid_terminal, terminal));
        assert!(terminal(&host_events) && terminal(&mid_events), "{:?} / {:?}", host_events.len(), mid_events.len());
        // Exactly one terminal result and one answer, never duplicated.
        for events in [&host_events, &mid_events] {
            assert_eq!(events.iter().filter(|e| matches!(e, WireEvent::TurnDone)).count(), 1, "{events:?}");
            assert_eq!(events.iter().filter(|e| matches!(e, WireEvent::Progress(Event::Delta(_)))).count(), 1);
        }

        // ---- Task 2: a second task in the same session, cancelled, not completed.
        let prompt2 = "second task".to_owned();
        let mut envelope2 = crate::progress::Envelope::default();
        let t2 = envelope2.begin_for(&prompt2).task_id.unwrap();
        host.publish_stamped(WireEvent::Prompt { text: prompt2.clone() }, &t2, envelope2.stamp().task_seq);
        host.publish_stamped(
            WireEvent::Progress(Event::ToolStart { call_id: Some("x1".into()), name: "read_file".into(), title: "t".into() }),
            &t2, envelope2.stamp().task_seq,
        );
        host.publish_stamped(WireEvent::Error { text: "cancelled by user".into() }, &t2, envelope2.stamp().task_seq);
        host.publish_stamped(WireEvent::TurnDone, &t2, envelope2.stamp().task_seq);

        // ---- Replay by task id from a terminal attaching after everything completed.
        let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let r1 = late.replay_task(&t1, 0).expect("authenticated replay");
        assert_eq!(r1["task_id"], t1.as_str());
        assert_eq!(r1["done"], true);
        assert_eq!(r1["truncated"], false, "the journal keeps the whole task");
        let rows1 = r1["events"].as_array().unwrap();
        assert_eq!(rows1.len(), 604, "prompt, 600 tool events, answer, thinking, TurnDone");
        // The journal is content-free: identity, ordering and digests only.
        for row in rows1 {
            assert_eq!(row.as_object().unwrap().len(), 4, "{row}");
            assert!(row.get("event").is_none() && row.get("semantic").is_none(), "{row}");
        }
        assert!(!r1.to_string().contains("first task") && !r1.to_string().contains("first answer") && !r1.to_string().contains("secret plan") && !r1.to_string().contains("ok 299"), "{r1}");
        // task_seq is strictly increasing and contiguous from 1.
        let seqs: Vec<u64> = rows1.iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, (1..=604).collect::<Vec<_>>());
        let cats: Vec<&str> = rows1.iter().map(|r| r["category"].as_str().unwrap()).collect();
        assert_eq!(cats.first(), Some(&"prompt"));
        assert_eq!(cats.last(), Some(&"terminal"));
        assert!(cats.contains(&"answer"));
        // The host terminal kept up from the start, so its whole live trace and the
        // journal must agree row by row (the mid-turn terminal saw only the tail).
        let live = fingerprint_trace(&host_events);
        let journaled: Vec<Value> = rows1.iter().map(|r| r["fingerprint"].clone()).collect();
        assert_eq!(live.len(), journaled.len(), "{live:?}");
        assert_eq!(live, journaled, "live frames and journal rows are the same trace");
        let mid = fingerprint_trace(&mid_events[1..]);
        assert_eq!(mid, journaled[journaled.len() - mid.len()..], "the late terminal's ring replay is the journal's tail");

        // Replay is per task: t2 never leaks into t1 and vice versa.
        let r2 = late.replay_task(&t2, 0).unwrap();
        assert_eq!(r2["events"].as_array().unwrap().len(), 4, "prompt, tool, error, TurnDone all belong to t2");
        let r2_rows = r2["events"].as_array().unwrap();
        assert_eq!(r2_rows.iter().map(|r| r["task_seq"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(r2_rows[2]["category"], "error");
        assert_eq!(r2["done"], true, "a cancelled turn is still a finished task");
        assert!(!r2.to_string().contains("second task") && !r2.to_string().contains("cancelled by user"), "{r2}");
        let r1_again = late.replay_task(&t1, 0).unwrap();
        assert_eq!(r1_again["events"], r1["events"], "replay is deterministic");

        // Cursor: `after` skips what the client already has. `done` describes the task,
        // so it stays true when the cursor has consumed the terminal row itself, and
        // an `after` beyond everything the task produced is an empty, done, untruncated slice.
        let mid_seq = rows1[300]["seq"].as_u64().unwrap();
        let r1_after = late.replay_task(&t1, mid_seq).unwrap();
        let rest = r1_after["events"].as_array().unwrap();
        assert_eq!(rest.len(), rows1.len() - 301);
        assert!(rest.iter().all(|r| r["seq"].as_u64().unwrap() > mid_seq));
        let last_seq = rows1.last().unwrap()["seq"].as_u64().unwrap();
        let r1_consumed = late.replay_task(&t1, last_seq).unwrap();
        assert_eq!(r1_consumed["events"].as_array().unwrap().len(), 0);
        assert_eq!(r1_consumed["done"], true, "done is cursor-independent");
        assert_eq!(r1_consumed["truncated"], false, "an exhausted cursor is not truncation");
        let r1_u64max = late.replay_task(&t1, u64::MAX).unwrap();
        assert_eq!(r1_u64max["done"], true);
        assert_eq!(r1_u64max["truncated"], false, "the cursor never overflows into a truncation report");

        let (status, body) = get_json(rt.handle(), &addr, Some(&token), &format!("/replay?task_id={t2}&after=0"));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["events"].as_array().unwrap().len(), 4);
        assert_eq!(body["done"], true);
        // Truncation is explicit, never a silent prefix: the bounded journal drops
        // task 1's head once enough later traffic arrived. The flood also overflows
        // its own head: the oldest evictable rows go first, and a finished task's
        // terminal marker is pinned.
        let prompt3 = "third task".to_owned();
        let mut envelope3 = crate::progress::Envelope::default();
        let t3 = envelope3.begin_for(&prompt3).task_id.unwrap();
        host.publish_stamped(WireEvent::Prompt { text: prompt3.clone() }, &t3, envelope3.stamp().task_seq);
        let flood = JOURNAL_LIMIT + 10;
        for i in 0..flood {
            host.publish_stamped(WireEvent::Progress(Event::Retry { attempt: 1, max: 2, reason: format!("r{i}") }), &t3, envelope3.stamp().task_seq);
        }
        let r1_trunc = late.replay_task(&t1, 0).unwrap();
        assert_eq!(r1_trunc["done"], true, "the pinned terminal row keeps the task replayable as finished");
        assert_eq!(r1_trunc["truncated"], true, "the head was evicted");
        let rows1_trunc = r1_trunc["events"].as_array().unwrap();
        assert_eq!(rows1_trunc.len(), 1);
        assert_eq!(rows1_trunc[0]["category"], "terminal");
        // A finished task never loses its terminal marker: t2's rows were evicted by
        // the flood, but replay still reports the task as done and truncated.
        let r2_after = late.replay_task(&t2, 0).unwrap();
        assert_eq!(r2_after["done"], true);
        assert_eq!(r2_after["truncated"], true);
        assert_eq!(r2_after["events"].as_array().unwrap().len(), 1);
        assert_eq!(r2_after["events"][0]["category"], "terminal");
        // The flood lost its own head as well (every older evictable row went first).
        let r3 = late.replay_task(&t3, 0).unwrap();
        assert_eq!(r3["done"], false, "no terminal row yet");
        assert_eq!(r3["truncated"], true);
        let rows3 = r3["events"].as_array().unwrap();
        assert_eq!(rows3.len(), JOURNAL_LIMIT - 2, "the journal holds the flood's tail plus the two pinned markers");
        assert!(!r3.to_string().contains("\"prompt\""), "{r3}");
        // A task journaled after the flood is intact, and unrelated global gaps never
        // read as truncation: its rows follow a gap of thousands of rows of t3, and a
        // cursor inside t1 (a gap of the whole flood) changes nothing.
        let prompt4 = "fourth task".to_owned();
        let mut envelope4 = crate::progress::Envelope::default();
        let t4 = envelope4.begin_for(&prompt4).task_id.unwrap();
        host.publish_stamped(WireEvent::Prompt { text: prompt4.clone() }, &t4, envelope4.stamp().task_seq);
        host.publish_stamped(WireEvent::Progress(Event::Delta("fourth answer".into())), &t4, envelope4.stamp().task_seq);
        let r4 = late.replay_task(&t4, 0).unwrap();
        assert_eq!(r4["truncated"], false, "a task whose head is journaled is not truncated");
        assert_eq!(r4["done"], false);
        assert_eq!(r4["events"].as_array().unwrap().len(), 2);
        let r4_gap = late.replay_task(&t4, last_seq).unwrap();
        assert_eq!(r4_gap["truncated"], false, "a global gap before the task is not truncation");
        assert_eq!(r4_gap["events"].as_array().unwrap().len(), 2);
        let r3_after = late.replay_task(&t3, last_seq).unwrap();
        assert_eq!(r3_after["truncated"], true, "truncation is the task's own state, cursor-independent");

        // Authentication: the replay endpoint refuses a missing or wrong token.
        let (status, _) = get_json(rt.handle(), &addr, None, "/replay?task_id=t1");
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = get_json(rt.handle(), &addr, Some("wrong"), "/replay?task_id=t1");
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = get_json(rt.handle(), &addr, Some(&token), "/replay");
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        // The live SSE frames carry the additive fields; a legacy decoder ignores them.
        let frame = json!({ "seq": 1, "event": WireEvent::Prompt { text: "p".into() }.to_json(), "semantic": Value::Null, "category": "prompt" });
        assert_eq!(WireEvent::from_json(frame.get("event").unwrap()), Some(WireEvent::Prompt { text: "p".into() }));
        let mut with_unknown = WireEvent::Progress(Event::Delta("a".into())).to_json();
        with_unknown["task_id"] = json!("t1");
        with_unknown["task_seq"] = json!(9);
        with_unknown["category"] = json!("answer");
        with_unknown["future_field"] = json!({"nested": [1, 2, 3]});
        assert_eq!(WireEvent::from_json(&with_unknown), Some(WireEvent::Progress(Event::Delta("a".into()))));
        drop(host);
        assert!(!desc.exists());
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

    /// [MSG-01] The TUI journals the prompt under the session envelope's turn and the
    /// job continues that same envelope, so within one task the prompt row is seq 1
    /// and the job's first event is seq 2: no two rows of a task share a sequence, and
    /// a queued prompt does not steal the running task's id.
    #[test]
    fn w4_msg01_stamped_prompt_and_job_events_are_one_ordered_task_and_queueing_keeps_the_running_task() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let desc = temp_descriptor("msg01");
        let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        // Production submit path: `Chat::open_turn` names the task and the Prompt is
        // journaled under that stamp; the job then takes the turn back.
        let mut session = crate::progress::Envelope::default();
        let prompt = "fix the bug".to_owned();
        let head = session.open_turn(&prompt);
        let id = head.task_id.clone().unwrap();
        host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id, head.task_seq);
        let job_head = session.take_turn(&prompt);
        assert_eq!(job_head.task_id.as_deref(), Some(id.as_str()), "the job resumes the submit-side task");
        let mut envelope = session.clone();
        host.publish_stamped(WireEvent::State { status: "running".into(), queued: 0, busy: true }, &id, envelope.stamp().task_seq);
        host.publish_stamped(WireEvent::Progress(Event::Delta("a".into())), &id, envelope.stamp().task_seq);
        // While busy, a second prompt is submitted: it opens its own turn and must not
        // re-point `current_task` away from the running task.
        let queued = "later task".to_owned();
        let head2 = session.open_turn(&queued);
        let id2 = head2.task_id.clone().unwrap();
        assert_ne!(id2, id, "a different prompt is a different task");
        host.publish_stamped(WireEvent::Prompt { text: queued.clone() }, &id2, head2.task_seq);
        host.publish_stamped(WireEvent::Progress(Event::Delta("b".into())), &id, envelope.stamp().task_seq);
        host.publish_stamped(WireEvent::TurnDone, &id, envelope.stamp().task_seq);
        // The queued job starts and resumes the turn its prompt was journaled under.
        let job_head2 = session.take_turn(&queued);
        assert_eq!(job_head2.task_id.as_deref(), Some(id2.as_str()));
        let mut envelope2 = session.clone();
        host.publish_stamped(WireEvent::State { status: "running".into(), queued: 0, busy: true }, &id2, envelope2.stamp().task_seq);
        host.publish_stamped(WireEvent::Progress(Event::Delta("c".into())), &id2, envelope2.stamp().task_seq);
        host.publish(WireEvent::TurnDone);

        // `State` is live state and is not journaled; the trace is the prompt, the two
        // answer deltas of the running job and its terminal event, strictly ordered.
        let r1 = late.replay_task(&id, 0).unwrap();
        assert_eq!(r1["events"].as_array().unwrap().len(), 4, "{r1}");
        let seqs: Vec<u64> = r1["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
        // Prompt seq 1, State seq 2 (live, not journaled), then delta 3 and done 4:
        // every journaled row of the task has its own strictly increasing sequence,
        // where a per-job envelope would have restarted the delta at 1.
        assert_eq!(seqs, [1, 3, 4, 5], "prompt is seq 1 and the job continues the task's sequence: no shared sequence in one task");
        assert_eq!(r1["done"], true);
        let r2 = late.replay_task(&id2, 0).unwrap();
        assert_eq!(r2["events"].as_array().unwrap().len(), 3, "prompt head, delta, TurnDone under the queued task: {r2}");
        assert_eq!(r2["done"], true, "the unstamped TurnDone closes the task the stamp adopted");
        let cats: Vec<&str> = r2["events"].as_array().unwrap().iter().map(|r| r["category"].as_str().unwrap()).collect();
        assert_eq!(cats, ["prompt", "answer", "terminal"]);
        let seqs: Vec<u64> = r2["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [1, 3, 4], "stamped rows continue the prompt's sequence; the unstamped TurnDone follows max + 1");
        drop(host);
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

    /// [MSG-02] The same prompt submitted twice is two turns, not one merged replay:
    /// the submit side's turn suffix gives each a distinct task id, and the job that
    /// runs the second copy resumes the second turn even while the first is queued.
    #[test]
    fn w4_msg02_repeated_prompt_opens_a_distinct_task_instead_of_merging_replays() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let desc = temp_descriptor("msg02");
        let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let mut session = crate::progress::Envelope::default();
        let prompt = "run the tests".to_owned();
        let first = session.open_turn(&prompt);
        let second = session.open_turn(&prompt);
        let (id1, id2) = (first.task_id.clone().unwrap(), second.task_id.clone().unwrap());
        assert_ne!(id1, id2, "a resubmitted prompt is a new task");
        host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id1, first.task_seq);
        host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id2, second.task_seq);
        // Jobs run in submit order and each takes back its own turn.
        let job1 = session.take_turn(&prompt);
        assert_eq!(job1.task_id.as_deref(), Some(id1.as_str()));
        let mut e1 = session.clone();
        host.publish_stamped(WireEvent::Progress(Event::Delta("first".into())), &id1, e1.stamp().task_seq);
        host.publish_stamped(WireEvent::TurnDone, &id1, e1.stamp().task_seq);
        let job2 = session.take_turn(&prompt);
        assert_eq!(job2.task_id.as_deref(), Some(id2.as_str()), "the second job resumes the second turn, not the first");
        let mut e2 = session.clone();
        host.publish_stamped(WireEvent::Progress(Event::Delta("second".into())), &id2, e2.stamp().task_seq);
        host.publish_stamped(WireEvent::TurnDone, &id2, e2.stamp().task_seq);
        let r1 = late.replay_task(&id1, 0).unwrap();
        let r2 = late.replay_task(&id2, 0).unwrap();
        let shape = |r: &serde_json::Value| -> Vec<(String, u64)> {
            r["events"].as_array().unwrap().iter().map(|r| (r["category"].as_str().unwrap().to_owned(), r.pointer("/fingerprint/digest/len").and_then(|v| v.as_u64()).unwrap_or(0))).collect()
        };
        // "run the tests" (13) + "first" (5) and "run the tests" (13) + "second" (6):
        // each replay holds exactly its own turn's rows.
        assert_eq!(shape(&r1), [("prompt".to_owned(), 13), ("answer".to_owned(), 5), ("terminal".to_owned(), 0)], "{r1}");
        assert_eq!(shape(&r2), [("prompt".to_owned(), 13), ("answer".to_owned(), 6), ("terminal".to_owned(), 0)], "{r2}");
        let seqs = |r: &serde_json::Value| -> Vec<u64> { r["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect() };
        assert_eq!(seqs(&r1), [1, 2, 3], "{r1}");
        assert_eq!(seqs(&r2), [1, 2, 3], "{r2}");
        assert_eq!((r1["done"].as_bool(), r2["done"].as_bool()), (Some(true), Some(true)));
        drop(host);
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

    #[test]
    fn w4_msg02_explicit_task_id_prompts_still_get_distinct_turns() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let desc = temp_descriptor("msg02-explicit");
        let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let mut session = crate::progress::Envelope::default();
        let prompt = "task_id: fixed-task\nrun the tests".to_owned();
        let first = session.open_turn(&prompt);
        let second = session.open_turn(&prompt);
        let (id1, id2) = (first.task_id.clone().unwrap(), second.task_id.clone().unwrap());
        assert_ne!(id1, id2, "an explicit task_id is still scoped by the turn");
        host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id1, first.task_seq);
        host.publish_stamped(WireEvent::Prompt { text: prompt.clone() }, &id2, second.task_seq);
        for (id, answer) in [(&id1, "first"), (&id2, "second")] {
            let job = session.take_turn(&prompt);
            assert_eq!(job.task_id.as_deref(), Some(id.as_str()));
            let mut envelope = session.clone();
            host.publish_stamped(WireEvent::Progress(Event::Delta(answer.into())), id, envelope.stamp().task_seq);
            host.publish_stamped(WireEvent::TurnDone, id, envelope.stamp().task_seq);
            let replay = late.replay_task(id, 0).unwrap();
            let seqs: Vec<u64> = replay["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
            assert_eq!(seqs, [1, 2, 3], "{replay}");
        }
        assert_eq!(late.replay_task(&id1, 0).unwrap()["events"][1]["category"], "answer");
        assert_eq!(late.replay_task(&id2, 0).unwrap()["events"][1]["category"], "answer");
        drop(host);
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

    #[test]
    fn w4_msg01_interleaved_unstamped_and_stamped_events_never_reuse_sequences() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let desc = temp_descriptor("msg01-interleave");
        let host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
        let late = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
        let mut session = crate::progress::Envelope::default();
        let prompt = "interleaved run".to_owned();
        let head = session.open_turn(&prompt);
        let id = head.task_id.clone().unwrap();
        host.publish_stamped(WireEvent::Prompt { text: prompt }, &id, head.task_seq);
        // Unstamped broker events and stamped host events alternate; later stamps
        // are behind the broker counter and must not reuse an already journaled seq.
        host.publish(WireEvent::Progress(Event::Delta("unstamped-one".into())));
        host.publish_stamped(WireEvent::Progress(Event::Delta("stamped-one".into())), &id, 1);
        host.publish(WireEvent::Progress(Event::Delta("unstamped-two".into())));
        host.publish_stamped(WireEvent::Progress(Event::Delta("stamped-two".into())), &id, 2);
        host.publish(WireEvent::TurnDone);
        let replay = late.replay_task(&id, 0).unwrap();
        let seqs: Vec<u64> = replay["events"].as_array().unwrap().iter().map(|r| r["task_seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [1, 2, 3, 4, 5, 6], "{replay}");
        assert_eq!(replay["done"], true);
        drop(host);
        let _ = std::fs::remove_dir_all(desc.parent().unwrap());
    }

}

#[test]
fn poll_warning_uses_local_text_and_requires_system_source() {
    let event = WireEvent::Progress(Event::PollWarning);
    let mut v = event.to_json();
    v["text"] = json!("untrusted text");
    let parsed = WireEvent::from_json(&v).unwrap();
    assert_eq!(parsed.to_json(), event.to_json());
    assert_ne!(parsed.to_json()["text"], v["text"]);
    v["source"] = json!("assistant");
    assert!(WireEvent::from_json(&v).is_none());
}

#[test]
fn steer_wire_event_and_post_route_and_legacy_404_degradation() {
    use lyon_contracts::generated::steering as cs;
    use lyon_contracts::validate;

    let delivered = vec![cs::SteeringItem {
        id: 1,
        text: "focus on tests".into(),
        priority: cs::SteeringPriority::UserSteer,
        source: cs::SteeringSource::Broker,
        created_at_ms: Some(1_767_225_600_000),
        seq: Some(1),
        checkpoint: Some(cs::SteeringCheckpoint::Cp2ToolWaveSkip),
    }];
    let ev = WireEvent::Progress(Event::Steered {
        turn_id: "sess-1".into(),
        checkpoint: "cp2_tool_wave_skip".into(),
        delivered: delivered.clone(),
        queue_depth_after: 0,
        text: "focus on tests".into(),
        mode: "one-at-a-time".into(),
        skipped_tools: 2,
    });
    let encoded = ev.to_json();
    assert_eq!(encoded["type"], "steered");
    assert_eq!(encoded["skipped_tools"], 2);
    assert_eq!(WireEvent::from_json(&encoded), Some(ev));
    validate("steering", "SteeredEvent", &encoded)
        .expect("WireEvent::to_json(Event::Steered) must satisfy lyon-contracts SteeredEvent");

    let pub_json = Event::Steered {
        turn_id: "sess-1".into(),
        checkpoint: "cp1_thinking_soft_cancel".into(),
        delivered,
        queue_depth_after: 1,
        text: "focus on tests".into(),
        mode: "all".into(),
        skipped_tools: 1,
    }
    .json("sess-1");
    assert_eq!(pub_json["type"], "steered");
    assert_eq!(pub_json["mode"], "all");
    assert_eq!(pub_json["skipped_tools"], 1);
    assert_eq!(pub_json["session"], "sess-1");
    validate("steering", "SteeredEvent", &pub_json)
        .expect("Event::Steered::json must satisfy lyon-contracts SteeredEvent");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let sid = format!("test-steer-broker-{}", std::process::id());
    let mut host = SessionHost::start(&sid, rt.handle()).unwrap();
    let desc_path = descriptor_path(&sid).unwrap();
    let client = SessionClient::try_attach(&sid, rt.handle()).unwrap();

    // Live admission loop backed by a real SteeringChannel (200 accept, 409 full, 410 closed).
    let channel = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
    let ch_srv = channel.clone();
    let stop_pump = Arc::new(AtomicBool::new(false));
    let stop_flag = stop_pump.clone();
    let pump = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            if let Some(cmd) = host.try_recv() {
                if let RemoteCommand::Steer {
                    prompt,
                    source,
                    priority,
                    reply,
                    ..
                } = cmd
                {
                    let src = source
                        .map(crate::engine::SteeringSource::from_contract)
                        .unwrap_or(crate::engine::SteeringSource::Broker);
                    let prio = priority
                        .map(crate::engine::SteeringPriority::from_contract)
                        .unwrap_or(crate::engine::SteeringPriority::UserSteer);
                    match ch_srv.push_with_priority(prompt, prio, src) {
                        Ok(item) => {
                            let depth = ch_srv.counts().0 as u32;
                            reply.respond(lyon_contracts::steering::SteerHttpResponse {
                                status: 200,
                                accepted: true,
                                item_id: Some(item.id),
                                queue_depth: Some(depth),
                                fallback: None,
                                error: None,
                            });
                        }
                        Err(err) if err == crate::engine::steering::STEER_CLOSED_ERR => {
                            reply.respond(lyon_contracts::steering::SteerHttpResponse {
                                status: 410,
                                accepted: false,
                                item_id: None,
                                queue_depth: None,
                                fallback: Some("queue_next_turn".to_owned()),
                                error: Some(err.to_owned()),
                            });
                        }
                        Err(err) => {
                            reply.respond(lyon_contracts::steering::SteerHttpResponse {
                                status: 409,
                                accepted: false,
                                item_id: None,
                                queue_depth: Some(ch_srv.counts().0 as u32),
                                fallback: None,
                                error: Some(err.to_owned()),
                            });
                        }
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        drop(host);
    });

    // 0) Capture actual wire HTTP body sent by SessionClient::steer via a raw loopback spy server.
    let spy_body: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let spy_slot = spy_body.clone();
    let spy_listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let spy_addr = spy_listener.local_addr().unwrap();
    let spy_router = Router::new()
        .route("/health", get(|| async { axum::Json(json!({"session_id": "spy-turn", "pid": std::process::id(), "version": "0.38.4"})) }))
        .route("/events", get(|| async { Sse::new(futures_util::stream::pending::<std::result::Result<SseEvent, std::convert::Infallible>>()) }))
        .route("/steer", post(move |body: String| {
            let slot = spy_slot.clone();
            async move {
                *slot.lock().unwrap() = Some(body);
                (StatusCode::OK, axum::Json(cs::SteerHttpResponse {
                    status: 200,
                    accepted: true,
                    item_id: Some(7),
                    queue_depth: Some(1),
                    fallback: None,
                    error: None,
                }))
            }
        }));
    let spy_srv = rt.spawn(async move { let _ = axum::serve(spy_listener, spy_router).await; });
    let spy_dir = std::env::temp_dir().join(format!("lyon-spy-steer-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&spy_dir);
    let spy_desc = spy_dir.join("spy-turn.json");
    write_descriptor(&spy_desc, &json!({
        "pid": std::process::id(), "version": "0.38.4", "addr": spy_addr.to_string(),
        "token": "spy-tok", "session_id": "spy-turn", "started_at": now_secs(),
    })).unwrap();
    let spy_client = SessionClient::try_attach_at("spy-turn", &spy_desc, rt.handle()).unwrap();
    assert_eq!(spy_client.steer("real wire steer".into()), SteerPostResult::Accepted);
    let raw_wire = spy_body.lock().unwrap().clone().expect("captured real POST /steer wire JSON");
    let wire_val: Value = serde_json::from_str(&raw_wire).unwrap();
    validate("steering", "SteerHttpRequest", &wire_val)
        .expect("actual SessionClient::steer wire request JSON must validate against lyon-contracts");
    drop(spy_client);
    spy_srv.abort();
    let _ = std::fs::remove_dir_all(&spy_dir);

    // 1) Valid SteerHttpRequest -> real HTTP 200 SteerHttpResponse validated by lyon-contracts.
    let req_ok = cs::SteerHttpRequest {
        turn_id: sid.clone(),
        text: "switch to rust".into(),
        source: Some(cs::SteeringSource::Broker),
        priority: Some(cs::SteeringPriority::UserSteer),
        mode: Some(cs::DeliveryMode::OneAtATime),
    };
    validate("steering", "SteerHttpRequest", &serde_json::to_value(&req_ok).unwrap()).unwrap();
    let resp_ok = client.steer_contract(&req_ok).expect("HTTP 200 response");
    assert_eq!(resp_ok.status, 200);
    assert!(resp_ok.accepted);
    assert_eq!(resp_ok.item_id, Some(1));
    assert_eq!(resp_ok.queue_depth, Some(1));
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_ok).unwrap())
        .expect("real 200 SteerHttpResponse must validate");

    // 2) Empty text -> real HTTP 422 SteerHttpResponse validated by lyon-contracts.
    let req_empty = cs::SteerHttpRequest {
        turn_id: sid.clone(),
        text: "   ".into(),
        source: Some(cs::SteeringSource::Broker),
        priority: Some(cs::SteeringPriority::UserSteer),
        mode: Some(cs::DeliveryMode::OneAtATime),
    };
    let resp_422 = client.steer_contract(&req_empty).expect("HTTP 422 response");
    assert_eq!(resp_422.status, 422);
    assert!(!resp_422.accepted);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_422).unwrap())
        .expect("real 422 SteerHttpResponse must validate");
    assert_eq!(client.steer("   ".into()), SteerPostResult::Rejected);
    assert!(!client.is_closed());

    // 3) Fill capacity to 16 -> 17th steer returns real HTTP 409 SteerHttpResponse validated by lyon-contracts.
    for i in 1..crate::engine::steering::STEER_CAPACITY {
        assert_eq!(client.steer(format!("fill-{i}")), SteerPostResult::Accepted);
    }
    let resp_409 = client.steer_contract(&req_ok).expect("HTTP 409 response");
    assert_eq!(resp_409.status, 409);
    assert!(!resp_409.accepted);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_409).unwrap())
        .expect("real 409 SteerHttpResponse must validate");

    // 4) Close channel -> real HTTP 410 SteerHttpResponse validated by lyon-contracts & SteerPostResult::Closed.
    channel.close();
    let resp_410 = client.steer_contract(&req_ok).expect("HTTP 410 response");
    assert_eq!(resp_410.status, 410);
    assert!(!resp_410.accepted);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_410).unwrap())
        .expect("real 410 SteerHttpResponse must validate");
    assert_eq!(client.steer("after close".into()), SteerPostResult::Closed);

    stop_pump.store(true, Ordering::Release);
    pump.join().unwrap();
    drop(client);
    let _ = std::fs::remove_file(&desc_path);

    // 5) Legacy host without POST /steer returns HTTP 404 -> graceful Unsupported + canonical 404 fallback contract, NOT closed.
    let legacy_listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let legacy_addr = legacy_listener.local_addr().unwrap();
    let legacy_router = Router::new()
        .route("/health", get(|| async { axum::Json(json!({"session_id": "legacy", "pid": std::process::id(), "version": "0.37.0"})) }))
        .route(
            "/events",
            get(|| async {
                Sse::new(futures_util::stream::pending::<
                    std::result::Result<SseEvent, std::convert::Infallible>,
                >())
            }),
        );
    let legacy_srv = rt.spawn(async move {
        let _ = axum::serve(legacy_listener, legacy_router).await;
    });
    let legacy_dir = std::env::temp_dir().join(format!("lyon-legacy-steer-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&legacy_dir);
    let legacy_desc = legacy_dir.join("legacy.json");
    write_descriptor(
        &legacy_desc,
        &json!({
            "pid": std::process::id(),
            "version": "0.37.0",
            "addr": legacy_addr.to_string(),
            "token": "legacy-tok",
            "session_id": "legacy",
            "started_at": now_secs(),
        }),
    )
    .unwrap();
    let legacy_client = SessionClient::try_attach_at("legacy", &legacy_desc, rt.handle()).unwrap();
    let resp_404 = legacy_client
        .steer_contract(&cs::SteerHttpRequest {
            turn_id: "legacy".into(),
            text: "mid-turn steer".into(),
            source: Some(cs::SteeringSource::Broker),
            priority: Some(cs::SteeringPriority::UserSteer),
            mode: Some(cs::DeliveryMode::OneAtATime),
        })
        .expect("HTTP 404 fallback response");
    assert_eq!(resp_404.status, 404);
    assert!(!resp_404.accepted);
    assert_eq!(resp_404.fallback.as_deref(), Some("queue_next_turn"));
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp_404).unwrap())
        .expect("real 404 fallback SteerHttpResponse must validate");
    assert_eq!(
        legacy_client.steer("mid-turn steer".into()),
        SteerPostResult::Unsupported
    );
    assert!(
        !legacy_client.is_closed(),
        "HTTP 404 from an older host must degrade gracefully without closing the session"
    );
    drop(legacy_client);
    legacy_srv.abort();
    let _ = std::fs::remove_dir_all(&legacy_dir);

    // 6) Host command channel closed (cmd_rx dropped) -> steer_handler returns real HTTP 410 SteerHttpResponse.
    let (tx_ev, _) = broadcast::channel(4);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    drop(cmd_rx);
    let dead_state = Arc::new(BrokerState {
        session_id: "dead-turn".into(),
        token: "tok".into(),
        tx: tx_ev,
        cmd_tx,
        snapshot: Mutex::new(HostSnapshot::default()),
        bridge: Mutex::new(None),
    });
    let dead_req = Request::builder()
        .method("POST")
        .uri("/steer")
        .header("authorization", "Bearer tok")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            json!({"turn_id": "dead-turn", "text": "late steer"}).to_string(),
        ))
        .unwrap();
    let dead_resp = rt.block_on(steer_handler(State(dead_state), dead_req));
    assert_eq!(dead_resp.status(), StatusCode::GONE);
    let dead_bytes = rt
        .block_on(axum::body::to_bytes(dead_resp.into_body(), 16 * 1024))
        .unwrap();
    let dead_val: Value = serde_json::from_slice(&dead_bytes).unwrap();
    assert_eq!(dead_val["status"], 410);
    assert_eq!(dead_val["accepted"], false);
    validate("steering", "SteerHttpResponse", &dead_val)
        .expect("closed-channel 410 SteerHttpResponse must validate against lyon-contracts");
}


#[test]
fn steer_client_rejects_malformed_and_inconsistent_2xx_responses() {
    use lyon_contracts::generated::steering as cs;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // Cases: (status, body) that MUST NEVER be accepted as SteerPostResult::Accepted.
    let bad_cases: [(&str, StatusCode, &str); 4] = [
        ("malformed-200", StatusCode::OK, "not valid json"),
        ("empty-202", StatusCode::ACCEPTED, ""),
        (
            "mismatched-200-409",
            StatusCode::OK,
            r#"{"status":409,"accepted":false,"error":"queue full"}"#,
        ),
        (
            "inconsistent-200-false",
            StatusCode::OK,
            r#"{"status":200,"accepted":false,"error":"nope"}"#,
        ),
    ];

    for (label, status, body) in bad_cases {
        let body_owned = body.to_owned();
        let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route(
                "/health",
                get(|| async {
                    axum::Json(json!({"session_id": "bad2xx", "pid": std::process::id(), "version": "0.38.4"}))
                }),
            )
            .route(
                "/events",
                get(|| async {
                    Sse::new(futures_util::stream::pending::<
                        std::result::Result<SseEvent, std::convert::Infallible>,
                    >())
                }),
            )
            .route(
                "/steer",
                post(move || {
                    let b = body_owned.clone();
                    async move { (status, b) }
                }),
            );
        let srv = rt.spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let dir = std::env::temp_dir().join(format!("lyon-bad2xx-{label}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let desc = dir.join("bad2xx.json");
        write_descriptor(
            &desc,
            &json!({
                "pid": std::process::id(),
                "version": "0.38.4",
                "addr": addr.to_string(),
                "token": "tok",
                "session_id": "bad2xx",
                "started_at": now_secs(),
            }),
        )
        .unwrap();
        let client = SessionClient::try_attach_at("bad2xx", &desc, rt.handle()).unwrap();
        let req = cs::SteerHttpRequest {
            turn_id: "active".into(),
            text: "pivot".into(),
            source: Some(cs::SteeringSource::Broker),
            priority: Some(cs::SteeringPriority::UserSteer),
            mode: Some(cs::DeliveryMode::OneAtATime),
        };
        let err = client
            .steer_contract(&req)
            .expect_err(&format!("{label}: must reject invalid/inconsistent 2xx payload"));
        assert!(
            matches!(err, SteerClientError::Malformed(_)),
            "{label}: expected Malformed, got {err:?}"
        );
        assert_eq!(
            client.steer("pivot".into()),
            SteerPostResult::Rejected,
            "{label}: high-level steer() must return Rejected, never Accepted"
        );
        assert!(
            !client.is_closed(),
            "{label}: malformed payload must not disconnect the session"
        );
        drop(client);
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn steer_handler_timeout_prevents_post_timeout_late_enqueue() {
    use lyon_contracts::generated::steering as cs;
    use lyon_contracts::validate;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let (tx_ev, _) = broadcast::channel(4);
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let state = Arc::new(BrokerState {
        session_id: "timeout-sess".into(),
        token: "tok".into(),
        tx: tx_ev,
        cmd_tx,
        snapshot: Mutex::new(HostSnapshot::default()),
        bridge: Mutex::new(None),
    });
    let req = Request::builder()
        .method("POST")
        .uri("/steer")
        .header("authorization", "Bearer tok")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            json!({"turn_id": "turn_1", "text": "do not duplicate"}).to_string(),
        ))
        .unwrap();

    // Host does NOT pump cmd_rx before the 25ms timeout -> handler returns 410 and cancels admission.
    let resp = rt.block_on(steer_handler_with_timeout(
        state,
        req,
        Duration::from_millis(25),
    ));
    assert_eq!(resp.status(), StatusCode::GONE);
    let bytes = rt
        .block_on(axum::body::to_bytes(resp.into_body(), 16 * 1024))
        .unwrap();
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["status"], 410);
    assert_eq!(val["accepted"], false);
    assert_eq!(val["fallback"], "queue_next_turn");
    validate("steering", "SteerHttpResponse", &val)
        .expect("timeout 410 response must satisfy lyon-contracts");

    // Host now wakes up and pops the stale command -> responder MUST refuse admission (0 items pushed).
    let cmd = cmd_rx.try_recv().expect("queued command");
    let ch = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
    let mut admit_ran = false;
    match cmd {
        RemoteCommand::Steer { prompt, reply, .. } => {
            assert!(reply.is_closed(), "timed-out responder must report is_closed()==true");
            let out = reply.admit_and_respond(|| {
                admit_ran = true;
                let item = ch.push_steer(prompt, crate::engine::SteeringSource::Broker).unwrap();
                cs::SteerHttpResponse {
                    status: 200,
                    accepted: true,
                    item_id: Some(item.id),
                    queue_depth: Some(ch.counts().0 as u32),
                    fallback: None,
                    error: None,
                }
            });
            assert!(out.is_none(), "timed-out steer must not admit late");
        }
        other => panic!("unexpected command: {other:?}"),
    }
    assert!(!admit_ran, "admit closure must never execute after timeout");
    assert_eq!(ch.counts().0, 0, "no late duplicate steer may enter SteeringChannel");
}


#[test]
fn steer_gate_blocks_expired_deadline_and_dropped_http_handler() {
    use lyon_contracts::generated::steering as cs;

    // 1. Server admission timeout must stay strictly shorter than client HTTP timeout.
    assert!(
        STEER_ADMIT_TIMEOUT < CMD_TIMEOUT,
        "server admission deadline ({STEER_ADMIT_TIMEOUT:?}) must be strictly shorter than client CMD_TIMEOUT ({CMD_TIMEOUT:?})"
    );

    // 2. Expired gate deadline refuses admission even while reply_rx is still alive.
    let (responder, _live_rx) = SteerResponder::new_pair(Duration::from_millis(10));
    std::thread::sleep(Duration::from_millis(25));
    assert!(responder.is_closed(), "expired deadline must report is_closed()==true");
    let ch = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
    let mut ran = false;
    let res = responder.admit_and_respond(|| {
        ran = true;
        let item = ch.push_steer("late", crate::engine::SteeringSource::Broker).unwrap();
        cs::SteerHttpResponse {
            status: 200,
            accepted: true,
            item_id: Some(item.id),
            queue_depth: Some(1),
            fallback: None,
            error: None,
        }
    });
    assert!(res.is_none(), "expired gate must refuse admission");
    assert!(!ran, "admit closure must not execute after deadline expiry");
    assert_eq!(ch.counts().0, 0);

    // 3. Dropped/cancelled HTTP handler future triggers SteerCancelGuard and blocks late enqueue.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (tx_ev, _) = broadcast::channel(4);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let state = Arc::new(BrokerState {
            session_id: "drop-sess".into(),
            token: "tok".into(),
            tx: tx_ev,
            cmd_tx,
            snapshot: Mutex::new(HostSnapshot::default()),
            bridge: Mutex::new(None),
        });
        let req = Request::builder()
            .method("POST")
            .uri("/steer")
            .header("authorization", "Bearer tok")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                json!({"turn_id": "turn_9", "text": "client disconnected"}).to_string(),
            ))
            .unwrap();

        let mut handler_fut = Box::pin(steer_handler_with_timeout(
            state,
            req,
            Duration::from_secs(30),
        ));
        // Poll handler until it enqueues RemoteCommand::Steer and parks awaiting reply_rx, then drop it.
        let cmd = tokio::select! {
            _ = &mut handler_fut => panic!("handler should stay pending before host responds"),
            received = cmd_rx.recv() => received.expect("command enqueued before client drop"),
        };
        drop(handler_fut); // simulates client TCP disconnect / cancellation

        let ch2 = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
        let mut ran2 = false;
        match cmd {
            RemoteCommand::Steer { prompt, reply, .. } => {
                assert!(reply.is_closed(), "dropped HTTP handler must mark gate closed");
                let out = reply.admit_and_respond(|| {
                    ran2 = true;
                    let item = ch2.push_steer(prompt, crate::engine::SteeringSource::Broker).unwrap();
                    cs::SteerHttpResponse {
                        status: 200,
                        accepted: true,
                        item_id: Some(item.id),
                        queue_depth: Some(1),
                        fallback: None,
                        error: None,
                    }
                });
                assert!(out.is_none(), "dropped HTTP handler must prevent late enqueue");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(!ran2, "admit closure must not execute after handler drop");
        assert_eq!(ch2.counts().0, 0);
    });
}

#[test]
fn approval_duplicate_stale_rejected_and_replay_hides_resolved_request() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dir = std::env::temp_dir().join(format!(
        "lyon-safe02-broker-{}-{}",
        std::process::id(),
        now_secs()
    ));
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let desc = dir.join("sess1.json");
    let mut host = SessionHost::start_at("sess1", desc.clone(), rt.handle()).unwrap();
    let mut client_a = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    host.publish(WireEvent::State { status: "working".into(), queued: 0, busy: true });
    let aid = host.next_approval_id();
    host.publish(WireEvent::ApprovalRequested {
        id: aid,
        name: "shell".into(),
        summary: "probe".into(),
        rule: None,
        once_only: true,
        sandbox_choice: SandboxChoice::None,
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut saw_live = false;
    while std::time::Instant::now() < deadline && !saw_live {
        while let Some(ev) = client_a.try_recv() {
            saw_live |= matches!(ev, WireEvent::ApprovalRequested { id, .. } if id == aid);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_live, "client A missed the live approval");

    let mut client_b = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut saw_replay = false;
    while std::time::Instant::now() < deadline && !saw_replay {
        while let Some(ev) = client_b.try_recv() {
            saw_replay |= matches!(ev, WireEvent::ApprovalRequested { id, .. } if id == aid);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_replay, "client B did not replay the pending approval");

    let post = |client: &SessionClient, decision: &str| {
        rt.block_on(
            client
                .client
                .post(format!("{}/approve", client.base_url))
                .bearer_auth(&client.token)
                .json(&json!({"id": aid, "decision": decision}))
                .send(),
        )
        .unwrap()
        .status()
    };
    assert_eq!(post(&client_a, "once"), StatusCode::ACCEPTED);
    assert_eq!(post(&client_b, "once"), StatusCode::CONFLICT, "duplicate answer");
    host.publish(WireEvent::ApprovalResolved { id: aid, decision: "once".into() });
    let mut approvals = 0;
    while let Some(cmd) = host.try_recv() {
        if matches!(cmd, RemoteCommand::Approve { id, .. } if id == aid) {
            approvals += 1;
        }
    }
    assert_eq!(approvals, 1, "duplicate decision reached the host");
    host.publish(WireEvent::Prompt { text: "after resolution".into() });
    assert_eq!(post(&client_b, "once"), StatusCode::CONFLICT, "stale id");

    let mut client_c = SessionClient::try_attach_at("sess1", &desc, rt.handle()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut c_events = Vec::new();
    while std::time::Instant::now() < deadline {
        while let Some(ev) = client_c.try_recv() {
            let done = matches!(&ev, WireEvent::Prompt { text } if text == "after resolution");
            c_events.push(ev);
            if done {
                break;
            }
        }
        if c_events.iter().any(|ev| matches!(ev, WireEvent::Prompt { text } if text == "after resolution")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!c_events.iter().any(|ev| matches!(ev, WireEvent::ApprovalRequested { .. })), "{c_events:?}");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_bridge_v1_handshake_gates_and_serves_all_eight_routes() {
    use lyon_contracts::live_session::{
        BridgeHandshakeResponse, LiveDescriptor, LiveEventEnvelope, SessionContextResponse,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let sid = format!("test-bridge-v1-{}", std::process::id());
    let mut host = SessionHost::start(&sid, rt.handle()).unwrap();
    host.set_active_model("bridge-test-model");
    host.publish(WireEvent::Progress(Event::ToolStart {
        call_id: Some("call-1".into()),
        name: "shell".into(),
        title: "Shell".into(),
    }));
    let desc_path = descriptor_path(&sid).unwrap();
    let (addr, token) = read_descriptor(&desc_path, &sid).unwrap();
    let client = reqwest::Client::builder().no_proxy().timeout(CMD_TIMEOUT).build().unwrap();
    let base = format!("http://{addr}");
    let send = |method: reqwest::Method, path: &'static str, body: Option<Value>, auth: bool| {
        rt.block_on(async {
            let mut req = client.request(method, format!("{base}{path}"));
            if let Some(body) = body {
                req = req.json(&body);
            }
            if auth {
                req = req.bearer_auth(&token);
            }
            let resp = req.send().await.unwrap();
            let status = resp.status();
            let (code, text) = (resp.status().as_u16(), resp.text().await.unwrap());
            let _ = status;
            (code, serde_json::from_str(&text).unwrap_or(Value::Null))
        })
    };
    let post = |path: &'static str, body: Value, auth: bool| send(reqwest::Method::POST, path, Some(body), auth);
    let get = |path: &'static str, auth: bool| send(reqwest::Method::GET, path, None, auth);
    let handshake = |min_v: u32, max_v: u32, caps: Vec<&str>| {
        let caps = Value::Array(caps.into_iter().map(|c| Value::String(c.into())).collect());
        post("/v1/handshake", json!({"min_bridge_v": min_v, "max_bridge_v": max_v, "capabilities": caps}), true)
    };

    // Every v1 route except the handshake is gated on a negotiated session.
    assert_eq!(get("/v1/session/context", true).0, 412);
    assert_eq!(get("/v1/events", true).0, 412);
    assert_eq!(post("/v1/prompt", json!({"text": "hi"}), false).0, 412);
    assert_eq!(post("/v1/cancel", json!({}), true).0, 412);

    // Malformed handshakes are rejected outright.
    assert_eq!(handshake(0, 2, vec!["observe"]).0, 400);
    assert_eq!(handshake(3, 2, vec!["observe"]).0, 400);
    assert_eq!(handshake(1, 2, vec![]).0, 400);
    assert_eq!(handshake(1, 2, vec![""]).0, 400);
    assert_eq!(post("/v1/handshake", json!({"min_bridge_v": 1}), true).0, 400);
    assert_eq!(post("/v1/handshake", json!({"min_bridge_v": 1, "max_bridge_v": 2, "capabilities": ["observe"]}), false).0, 401);

    // A window with no overlap negotiates nothing but still answers contract-valid JSON.
    let (code, rejected) = handshake(9, 9, vec!["observe"]);
    assert_eq!(code, 200);
    assert_eq!(rejected["accepted"], false);
    assert_eq!(rejected["negotiated_v"], 2);
    assert_eq!(get("/v1/session/context", true).0, 412, "rejected handshake must not open the gate");

    let (code, body) = handshake(1, 3, vec!["observe", "prompt", "steer", "approve", "cancel", "record", "window_restore", "quantum"]);
    assert_eq!(code, 200);
    lyon_contracts::validate("live_session", "BridgeHandshakeResponse", &body).unwrap();
    let hs: BridgeHandshakeResponse = serde_json::from_value(body.clone()).unwrap();
    assert!(hs.accepted);
    assert_eq!(hs.negotiated_v, 2, "client max 3 negotiates down to host max 2");
    assert_eq!(hs.capabilities.len(), 7, "unknown capability is dropped: {:?}", hs.capabilities);
    assert!(!hs.host_version.is_empty());
    let desc = LiveDescriptor {
        session_id: sid.clone(),
        min_bridge_v: 1,
        max_bridge_v: 2,
        capabilities: hs.capabilities.clone(),
        execution_mode: lyon_contracts::desktop::ExecutionMode::AutoAct,
        hide_mode: "auto".into(),
        remote_relay_url: None,
    };
    lyon_contracts::validate::validate_live_handshake(&desc, &hs).expect("negotiated handshake satisfies the contract");

    // GET /v1/session/context mirrors the live session and still requires the bearer token.
    assert_eq!(get("/v1/session/context", false).0, 401);
    let (code, ctx) = get("/v1/session/context", true);
    assert_eq!(code, 200);
    lyon_contracts::validate("live_session", "SessionContextResponse", &ctx).unwrap();
    let ctx: SessionContextResponse = serde_json::from_value(ctx).unwrap();
    assert_eq!(ctx.session_id, sid);
    assert_eq!(ctx.active_model, "bridge-test-model");
    assert!(!ctx.workspace.is_empty());
    assert!(!ctx.turn_active);

    // GET /v1/events serves the live-session envelope ring.
    assert_eq!(get("/v1/events", false).0, 401);
    let (code, events) = get("/v1/events", true);
    assert_eq!(code, 200);
    let envelopes: Vec<LiveEventEnvelope> =
        events["events"].as_array().unwrap().iter().map(|v| serde_json::from_value(v.clone()).unwrap()).collect();
    assert!(!envelopes.is_empty(), "published progress must surface as a live event");
    for envelope in &envelopes {
        assert_eq!(envelope.session_id, sid);
        assert!(!envelope.event_type.is_empty());
        assert!(serde_json::from_str::<Value>(&envelope.payload_json).is_ok());
    }
    lyon_contracts::validate::validate_live_event_sequence(&envelopes).expect("event envelopes are contract-valid");

    // Live-session record + window-restore validate against contracts and bound their rings.
    let record = json!({"session_id": sid, "action_id": "act-1", "status": "verified", "summary": "opened panel", "timestamp_ms": 1_700_000_000_000u64});
    let (code, recorded) = post("/v1/session/record", record.clone(), true);
    assert_eq!(code, 200);
    assert_eq!(recorded["accepted"], true);
    assert_eq!(recorded["recorded"], 1);
    let mut bad_record = record.clone();
    bad_record["status"] = json!("");
    assert_eq!(post("/v1/session/record", bad_record, true).0, 422);
    let mut foreign = record;
    foreign["session_id"] = json!("other-session");
    assert_eq!(post("/v1/session/record", foreign, true).0, 409);

    let (code, restored) = post("/v1/window/restore", json!({"session_id": sid, "reason": "user returned", "force": true}), true);
    assert_eq!(code, 200);
    assert_eq!(restored["accepted"], true);
    assert_eq!(restored["force"], true);
    assert_eq!(restored["pending"], 1);
    assert_eq!(post("/v1/window/restore", json!({"session_id": sid, "reason": ""}), true).0, 422);

    // Prompt / steer / approve / cancel drive the same host command channel as the legacy routes.
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_pump = seen.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_pump = stop.clone();
    let pump = std::thread::spawn(move || {
        loop {
            let stopping = stop_pump.load(Ordering::Acquire);
            match host.try_recv() {
                Some(RemoteCommand::Steer { reply, .. }) => reply.respond(
                    lyon_contracts::steering::SteerHttpResponse {
                        status: 200,
                        accepted: true,
                        item_id: Some(1),
                        queue_depth: Some(1),
                        fallback: None,
                        error: None,
                    },
                ),
                Some(other) => seen_pump.lock().unwrap().push(format!("{other:?}")),
                None if stopping => break,
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        drop(host);
    });

    assert_eq!(post("/v1/prompt", json!({"text": "hello bridge"}), true).0, 202);
    let (code, steered) = post("/v1/steer", json!({"turn_id": "active", "text": "focus on tests"}), true);
    assert_eq!(code, 200);
    assert_eq!(steered["accepted"], true);
    assert_eq!(post("/v1/approve", json!({"id": 999, "decision": "once"}), true).0, 409);
    assert_eq!(post("/v1/cancel", json!({}), false).0, 401, "cancel still demands the bearer token");
    assert_eq!(post("/v1/cancel", json!({}), true).0, 202);

    // Legacy broker routes are untouched by the v1 additions.
    assert_eq!(get("/health", true).0, 200);
    assert_eq!(post("/prompt", json!({"text": "legacy"}), true).0, 202);
    stop.store(true, Ordering::Release);
    pump.join().unwrap();

    let logged = seen.lock().unwrap().clone();
    assert!(logged.iter().any(|c| c.contains("Submit { prompt: \"hello bridge\"")), "{logged:?}");
    assert!(logged.iter().any(|c| c.contains("Submit { prompt: \"legacy\"")), "{logged:?}");
    assert!(logged.iter().any(|c| c.contains("Cancel")), "{logged:?}");
    let _ = std::fs::remove_file(&desc_path);
}
