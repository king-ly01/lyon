//! Mid-turn steering channel, delivery policy, message builders, and loop-steer tracking.
//!
//! Supports injecting high-priority user steering instructions into an active turn at safe
//! checkpoints (model wait/thinking before visible body output, between tool waves/batches,
//! and pre-finish) without killing running tool subprocesses.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value, json};
use tokio::sync::Notify;

use super::turn_feedback::FailureStreak;
use super::{STALL_HINT, STALL_STOP};

/// Maximum queued in-turn steering items before backpressure rejects further pushes.
pub const STEER_CAPACITY: usize = 16;

/// Error returned when attempting to push a mid-turn steer after the turn has closed
/// its final checkpoint. Callers should fall back to queueing an independent next turn.
pub const STEER_CLOSED_ERR: &str = "steering channel closed";

/// How pending steering items are drained when a checkpoint fires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeliveryMode {
    /// Deliver one highest-priority (FIFO within priority) steering item per checkpoint.
    #[default]
    OneAtATime,
    /// Drain and coalesce all pending steering items in priority-then-FIFO order.
    All,
}

impl DeliveryMode {
    /// Reads `LYON_STEER_MODE` from the environment, defaulting to `OneAtATime`.
    pub fn from_env() -> Self {
        std::env::var("LYON_STEER_MODE")
            .ok()
            .and_then(|val| Self::parse(&val))
            .unwrap_or(Self::OneAtATime)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "one" | "one-at-a-time" | "one_at_a_time" | "single" => Some(Self::OneAtATime),
            "all" | "batch" => Some(Self::All),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OneAtATime => "one",
            Self::All => "all",
        }
    }
}

/// Priority ordering for steering items:
/// `UserSteer > ApprovalOrQuestion > LoopSteer > FollowUp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SteeringPriority {
    FollowUp = 1,
    LoopSteer = 2,
    ApprovalOrQuestion = 3,
    UserSteer = 4,
}

/// Origin of a steering item for auditing and UI display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteeringSource {
    Terminal,
    Voice,
    Broker,
    Subagent,
    System,
}

impl SteeringSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Voice => "voice",
            Self::Broker => "broker",
            Self::Subagent => "subagent",
            Self::System => "system",
        }
    }
}

/// A single queued steering instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteeringItem {
    pub id: u64,
    pub text: String,
    pub priority: SteeringPriority,
    pub source: SteeringSource,
    pub created_at: Instant,
}

#[derive(Debug)]
struct SteeringInner {
    mode: DeliveryMode,
    next_id: u64,
    closed: bool,
    items: Vec<SteeringItem>,
}

impl SteeringInner {
    fn new(mode: DeliveryMode) -> Self {
        Self {
            mode,
            next_id: 1,
            closed: false,
            items: Vec::new(),
        }
    }

    fn sort_items(items: &mut [SteeringItem]) {
        items.sort_by_key(|item| (Reverse(item.priority), item.id));
    }
}

/// Thread-safe, cloneable per-turn steering channel shared between the UI/broker/voice
/// producers and the running `Engine::run_messages` loop.
#[derive(Clone, Debug)]
pub struct SteeringChannel {
    inner: Arc<Mutex<SteeringInner>>,
    notify: Arc<Notify>,
}

impl Default for SteeringChannel {
    fn default() -> Self {
        Self::new(DeliveryMode::default())
    }
}

impl SteeringChannel {
    pub fn new(mode: DeliveryMode) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SteeringInner::new(mode))),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn from_env() -> Self {
        Self::new(DeliveryMode::from_env())
    }

    /// Creates a fresh empty channel inheriting this channel's current `DeliveryMode`.
    pub fn new_inheriting(&self) -> Self {
        Self::new(self.mode())
    }

    /// Pushes a highest-priority user steering instruction.
    pub fn push_steer(
        &self,
        text: impl Into<String>,
        source: SteeringSource,
    ) -> std::result::Result<SteeringItem, &'static str> {
        self.push_with_priority(text, SteeringPriority::UserSteer, source)
    }

    /// Pushes an item with an explicit priority level, enforcing `STEER_CAPACITY`.
    pub fn push_with_priority(
        &self,
        text: impl Into<String>,
        priority: SteeringPriority,
        source: SteeringSource,
    ) -> std::result::Result<SteeringItem, &'static str> {
        let text = text.into();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("steering message is empty");
        }
        let item = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.closed {
                return Err(STEER_CLOSED_ERR);
            }
            if guard.items.len() >= STEER_CAPACITY {
                return Err("steering queue is full (capacity 16)");
            }
            let id = guard.next_id;
            guard.next_id = guard.next_id.saturating_add(1);
            let item = SteeringItem {
                id,
                text: trimmed.to_owned(),
                priority,
                source,
                created_at: Instant::now(),
            };
            guard.items.push(item.clone());
            SteeringInner::sort_items(&mut guard.items);
            item
        };
        if priority > SteeringPriority::FollowUp {
            self.notify.notify_waiters();
        }
        Ok(item)
    }

    /// Returns `true` once the owning turn has closed mid-turn steering admission.
    pub fn is_closed(&self) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed
    }

    /// Re-inserts previously claimed items preserving their original priority and ID order
    /// (used when a CP1 soft-cancel loses the CAS race against visible body streaming).
    pub fn requeue_front(&self, items: Vec<SteeringItem>) {
        if items.is_empty() {
            return;
        }
        let has_active = items.iter().any(|item| item.priority > SteeringPriority::FollowUp);
        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.items.extend(items);
            SteeringInner::sort_items(&mut guard.items);
        }
        if has_active {
            self.notify.notify_waiters();
        }
    }

    /// Atomically checks for pending mid-turn steering items under the channel lock:
    /// - If any steer item (`priority > FollowUp`) is pending, drains per `DeliveryMode`
    ///   and returns `Some(items)` WITHOUT closing admission.
    /// - If none are pending, marks the channel `closed = true` and returns `None`, so any
    ///   subsequent `push_steer` receives `Err(STEER_CLOSED_ERR)` instead of being dropped.
    pub fn try_close_or_drain(&self) -> Option<Vec<SteeringItem>> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        SteeringInner::sort_items(&mut guard.items);
        let has_active = guard
            .items
            .iter()
            .any(|item| item.priority > SteeringPriority::FollowUp);
        if !has_active {
            guard.closed = true;
            return None;
        }
        let drained = match guard.mode {
            DeliveryMode::OneAtATime => {
                if let Some(pos) = guard
                    .items
                    .iter()
                    .position(|item| item.priority > SteeringPriority::FollowUp)
                {
                    vec![guard.items.remove(pos)]
                } else {
                    Vec::new()
                }
            }
            DeliveryMode::All => {
                let mut out = Vec::new();
                let mut keep = Vec::with_capacity(guard.items.len());
                for item in guard.items.drain(..) {
                    if item.priority > SteeringPriority::FollowUp {
                        out.push(item);
                    } else {
                        keep.push(item);
                    }
                }
                guard.items = keep;
                out
            }
        };
        if drained.is_empty() {
            guard.closed = true;
            None
        } else {
            Some(drained)
        }
    }

    /// Closes admission so no new mid-turn steers are accepted after the turn exits.
    pub fn close(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed = true;
    }

    /// Re-inserts unconsumed items and closes admission atomically so the caller can recover
    /// them via `close_and_drain_remaining()`.
    pub fn requeue_and_close(&self, items: Vec<SteeringItem>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.items.extend(items);
        SteeringInner::sort_items(&mut guard.items);
        guard.closed = true;
    }

    /// Atomically closes admission and drains all remaining unconsumed steer items in
    /// priority-then-FIFO order so callers can promote them to follow-up turns on exit.
    pub fn close_and_drain_remaining(&self) -> Vec<SteeringItem> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed = true;
        SteeringInner::sort_items(&mut guard.items);
        let mut drained = Vec::new();
        let mut keep = Vec::with_capacity(guard.items.len());
        for item in guard.items.drain(..) {
            if item.priority > SteeringPriority::FollowUp {
                drained.push(item);
            } else {
                keep.push(item);
            }
        }
        guard.items = keep;
        drained
    }

    /// Returns `true` if any active mid-turn steering item (`priority > FollowUp`) is pending.
    pub fn has_steer(&self) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .items
            .iter()
            .any(|item| item.priority > SteeringPriority::FollowUp)
    }

    /// Drains pending mid-turn steering items according to `DeliveryMode` and priority order.
    pub fn drain_steer(&self) -> Vec<SteeringItem> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        SteeringInner::sort_items(&mut guard.items);
        let mode = guard.mode;
        match mode {
            DeliveryMode::OneAtATime => {
                if let Some(pos) = guard
                    .items
                    .iter()
                    .position(|item| item.priority > SteeringPriority::FollowUp)
                {
                    vec![guard.items.remove(pos)]
                } else {
                    Vec::new()
                }
            }
            DeliveryMode::All => {
                let mut drained = Vec::new();
                let mut remaining = Vec::with_capacity(guard.items.len());
                for item in guard.items.drain(..) {
                    if item.priority > SteeringPriority::FollowUp {
                        drained.push(item);
                    } else {
                        remaining.push(item);
                    }
                }
                guard.items = remaining;
                drained
            }
        }
    }

    /// Returns `(pending_steer_count, pending_followup_count)`.
    pub fn counts(&self) -> (usize, usize) {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let steer = guard
            .items
            .iter()
            .filter(|item| item.priority > SteeringPriority::FollowUp)
            .count();
        let followup = guard.items.len().saturating_sub(steer);
        (steer, followup)
    }

    /// Returns a priority-ordered snapshot of all queued items.
    pub fn snapshot(&self) -> Vec<SteeringItem> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        SteeringInner::sort_items(&mut guard.items);
        guard.items.clone()
    }

    /// Clears all pending mid-turn steering items (`priority > FollowUp`) and returns how many
    /// were removed.
    pub fn clear_steer(&self) -> usize {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = guard.items.len();
        guard
            .items
            .retain(|item| item.priority <= SteeringPriority::FollowUp);
        before.saturating_sub(guard.items.len())
    }

    /// Future resolved whenever a new mid-turn steering item arrives.
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub fn set_mode(&self, mode: DeliveryMode) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.mode = mode;
    }

    pub fn mode(&self) -> DeliveryMode {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.mode
    }
}

/// Builds a provider-compliant skipped tool result paired strictly to `tool_call_id`.
/// Intentionally omits `"lyon_failed": true` so skipped tools are never treated as failures.
pub fn skipped_tool_result(tool_call_id: &str) -> Value {
    json!({
        "role": "tool",
        "tool_call_id": tool_call_id,
        "content": "[skipped] Skipped due to user steering message; not executed and not a tool failure. Follow the user's latest steering instruction."
    })
}

/// Builds the steering user message persisted in conversation history.
/// Carries `"lyon_steering": "steer"` local display metadata (stripped before provider send).
pub fn steering_user_message(items: &[SteeringItem]) -> Value {
    let content = steering_summary_text(items);
    json!({
        "role": "user",
        "content": content,
        "lyon_steering": "steer",
    })
}

/// Joins one or more steering items into the message text sent to the model and UI event.
pub fn steering_summary_text(items: &[SteeringItem]) -> String {
    items
        .iter()
        .map(|item| item.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Result of evaluating a completed tool batch for repeat/error/stall loops.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BatchLoopOutcome {
    pub stall_stop: bool,
    pub stall_hint: bool,
    pub abort_loop: bool,
    pub abort_repeat: usize,
    pub max_failed_repeat: usize,
    pub consecutive_errors: usize,
    pub stall_count: usize,
    pub relaxed_hint_remaining: Option<usize>,
    pub repeat_hint: bool,
}

/// Encapsulates repeat-failure, stall-window, consecutive-error, and self-heal failure-streak
/// tracking for a single turn so user steering can cleanly reset all loop-guard state.
#[derive(Default)]
pub struct LoopSteerTracker {
    call_repeats: HashMap<(String, String), usize>,
    stall_window: VecDeque<u64>,
    stall_count: usize,
    consecutive_errors: usize,
    failures: FailureStreak,
}

impl LoopSteerTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets all loop/stall/failure counters when a user steering instruction redirects the turn.
    pub fn reset_on_user_steer(&mut self) {
        self.call_repeats.clear();
        self.stall_window.clear();
        self.stall_count = 0;
        self.consecutive_errors = 0;
        self.failures = FailureStreak::default();
    }

    /// Observes a single non-skipped tool result for identical consecutive failure streak hints.
    pub fn observe_failure_streak(&mut self, name: &str, args: &str, ok: bool, raw: &str) -> bool {
        self.failures.observe(name, args, ok, raw)
    }

    #[cfg(test)]
    pub fn consecutive_errors(&self) -> usize {
        self.consecutive_errors
    }

    #[cfg(test)]
    pub fn stall_count(&self) -> usize {
        self.stall_count
    }

    /// Evaluates one completed tool batch and updates repeat, error-streak, and stall-window state.
    /// Tool calls marked in `batch_skipped` (skipped by user steer) are never counted as failures.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn evaluate_batch(
        &mut self,
        batch_signatures: &[(String, String)],
        batch_ok: &[bool],
        batch_refused: &[bool],
        batch_skipped: &[bool],
        preset: &[Option<String>],
        batch_print: &[Option<u64>],
        batch_wrote: bool,
        relaxed: bool,
    ) -> BatchLoopOutcome {
        let mut batch_counted: HashSet<(String, String)> = HashSet::new();
        let mut max_failed_repeat = 0usize;
        let mut steered_or_skipped = 0usize;
        let any_skipped = batch_skipped.iter().any(|&s| s);

        for (index, (sig, &ok)) in batch_signatures.iter().zip(batch_ok.iter()).enumerate() {
            if batch_skipped.get(index).copied().unwrap_or(false) {
                steered_or_skipped += 1;
                continue;
            }
            if !ok {
                if batch_refused.get(index).copied().unwrap_or(false)
                    || preset.get(index).is_some_and(Option::is_some)
                {
                    steered_or_skipped += 1;
                } else {
                    // Identical failed calls in one batch count once: five copies of the
                    // same failure in one step are one repeat, not five.
                    let count = self.call_repeats.entry(sig.clone()).or_insert(0);
                    if !batch_counted.contains(sig) {
                        *count += 1;
                        batch_counted.insert(sig.clone());
                    }
                    max_failed_repeat = max_failed_repeat.max(*count);
                }
            } else {
                self.call_repeats.remove(sig);
            }
        }

        let all_errors = batch_ok.len() > steered_or_skipped
            && batch_ok
                .iter()
                .enumerate()
                .all(|(i, &ok)| !ok || batch_skipped.get(i).copied().unwrap_or(false));
        if all_errors {
            self.consecutive_errors += 1;
        } else {
            self.consecutive_errors = 0;
        }

        if batch_wrote {
            // Re-running the same failing test after an edit is iteration, not a loop.
            self.call_repeats.clear();
            max_failed_repeat = 0;
        }

        // Success-side stall: the same calls returning the same results, batch after batch.
        // A batch truncated by user steer is never a poll stall.
        let print = (!any_skipped
            && !batch_wrote
            && !batch_print.is_empty()
            && batch_print.iter().all(Option::is_some))
        .then(|| {
            let mut prints: Vec<u64> = batch_print.iter().flatten().copied().collect();
            prints.sort_unstable();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&prints, &mut hasher);
            std::hash::Hasher::finish(&hasher)
        });
        match print {
            Some(print) if self.stall_window.contains(&print) => self.stall_count += 1,
            Some(print) => {
                self.stall_count = 1;
                if self.stall_window.len() == 8 {
                    self.stall_window.pop_front();
                }
                self.stall_window.push_back(print);
            }
            None => {
                self.stall_count = 0;
                if batch_wrote {
                    self.stall_window.clear();
                }
            }
        }

        let (abort_repeat, abort_errors): (usize, usize) = if relaxed { (10, 16) } else { (5, 8) };
        let relaxed_hint_remaining =
            if relaxed && (max_failed_repeat == 6 || self.consecutive_errors == 10) {
                Some(abort_repeat.saturating_sub(max_failed_repeat))
            } else {
                None
            };

        BatchLoopOutcome {
            stall_stop: self.stall_count >= STALL_STOP,
            stall_hint: self.stall_count == STALL_HINT,
            abort_loop: max_failed_repeat >= abort_repeat
                || self.consecutive_errors >= abort_errors,
            abort_repeat,
            max_failed_repeat,
            consecutive_errors: self.consecutive_errors,
            stall_count: self.stall_count,
            relaxed_hint_remaining,
            repeat_hint: max_failed_repeat == 3 || self.consecutive_errors == 4,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_order_and_one_at_a_time_vs_all() {
        let ch = SteeringChannel::new(DeliveryMode::OneAtATime);
        ch.push_with_priority("follow", SteeringPriority::FollowUp, SteeringSource::Terminal)
            .unwrap();
        ch.push_with_priority("loop", SteeringPriority::LoopSteer, SteeringSource::System)
            .unwrap();
        ch.push_with_priority(
            "approval",
            SteeringPriority::ApprovalOrQuestion,
            SteeringSource::System,
        )
        .unwrap();
        ch.push_steer("user-1", SteeringSource::Terminal).unwrap();
        ch.push_steer("user-2", SteeringSource::Voice).unwrap();

        assert_eq!(ch.counts(), (4, 1));
        assert!(ch.has_steer());

        // OneAtATime drains highest priority first, FIFO within equal priority.
        let first = ch.drain_steer();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].text, "user-1");
        assert_eq!(first[0].priority, SteeringPriority::UserSteer);

        let second = ch.drain_steer();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].text, "user-2");

        // Switch to All mode: drains remaining steer items in priority order, leaves FollowUp.
        ch.set_mode(DeliveryMode::All);
        let rest = ch.drain_steer();
        assert_eq!(
            rest.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(),
            vec!["approval", "loop"]
        );
        assert!(!ch.has_steer());
        assert_eq!(ch.counts(), (0, 1));
    }

    #[test]
    fn capacity_cap_rejects_17th_item_and_clear_steer_works() {
        let ch = SteeringChannel::new(DeliveryMode::OneAtATime);
        for i in 0..STEER_CAPACITY {
            ch.push_steer(format!("steer-{i}"), SteeringSource::Terminal)
                .unwrap();
        }
        assert!(ch.push_steer("overflow", SteeringSource::Terminal).is_err());
        assert!(ch.push_steer("   ", SteeringSource::Terminal).is_err());
        assert_eq!(ch.snapshot().len(), STEER_CAPACITY);
        assert_eq!(ch.clear_steer(), STEER_CAPACITY);
        assert!(!ch.has_steer());
        assert_eq!(ch.counts(), (0, 0));
    }

    #[test]
    fn message_builders_preserve_pairing_and_metadata() {
        let skipped = skipped_tool_result("call_42");
        assert_eq!(skipped["role"], "tool");
        assert_eq!(skipped["tool_call_id"], "call_42");
        assert!(skipped.get("lyon_failed").is_none());
        assert!(skipped["content"].as_str().unwrap().contains("Skipped"));

        let ch = SteeringChannel::new(DeliveryMode::All);
        ch.push_steer("first direction", SteeringSource::Terminal).unwrap();
        ch.push_steer("second detail", SteeringSource::Broker).unwrap();
        let items = ch.drain_steer();
        let msg = steering_user_message(&items);
        assert_eq!(msg["role"], "user");
        assert_eq!(msg["lyon_steering"], "steer");
        assert_eq!(msg["content"], "first direction\n\nsecond detail");
    }

    #[test]
    fn loop_steer_tracker_ignores_skipped_tools_and_resets_on_user_steer() {
        let mut tracker = LoopSteerTracker::new();
        let sig = vec![("shell".to_owned(), "{\"command\":\"false\"}".to_owned())];
        let preset = vec![None];
        let prints = vec![None];

        // 4 consecutive failures build up repeat & error counters.
        for _ in 0..4 {
            let out = tracker.evaluate_batch(&sig, &[false], &[false], &[false], &preset, &prints, false, false);
            assert!(!out.abort_loop);
        }
        assert_eq!(tracker.consecutive_errors(), 4);
        assert!(!tracker.observe_failure_streak("shell", "{}", false, "err"));
        assert!(tracker.observe_failure_streak("shell", "{}", false, "err"));

        // A skipped batch does not abort and resets consecutive_errors.
        let skipped_out = tracker.evaluate_batch(&sig, &[false], &[true], &[true], &preset, &prints, false, false);
        assert!(!skipped_out.abort_loop);
        assert_eq!(skipped_out.consecutive_errors, 0);

        // User steer resets all counters & failure streak cleanly.
        tracker.reset_on_user_steer();
        assert_eq!(tracker.consecutive_errors(), 0);
        assert_eq!(tracker.stall_count(), 0);
        let after_reset = tracker.evaluate_batch(&sig, &[false], &[false], &[false], &preset, &prints, false, false);
        assert_eq!(after_reset.max_failed_repeat, 1);
        assert_eq!(after_reset.consecutive_errors, 1);
        assert!(!after_reset.abort_loop);
    }

    #[test]
    fn delivery_mode_parse_variants() {
        assert_eq!(DeliveryMode::parse("one"), Some(DeliveryMode::OneAtATime));
        assert_eq!(DeliveryMode::parse("ONE-AT-A-TIME"), Some(DeliveryMode::OneAtATime));
        assert_eq!(DeliveryMode::parse("all"), Some(DeliveryMode::All));
        assert_eq!(DeliveryMode::parse("invalid"), None);
    }

    #[test]
    fn atomic_close_or_drain_and_requeue_front() {
        let ch = SteeringChannel::new(DeliveryMode::OneAtATime);
        assert!(!ch.is_closed());
        let first = ch.push_steer("first", SteeringSource::Terminal).unwrap();
        let _second = ch.push_steer("second", SteeringSource::Terminal).unwrap();

        // While items remain, try_close_or_drain drains WITHOUT closing.
        let drained = ch.try_close_or_drain().expect("must drain first item");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].id, first.id);
        assert!(!ch.is_closed());

        // Requeue front restores original priority/id ordering ahead of later items.
        ch.requeue_front(drained);
        let again = ch.drain_steer();
        assert_eq!(again[0].text, "first");
        let second = ch.try_close_or_drain().expect("must drain second item");
        assert_eq!(second[0].text, "second");
        assert!(!ch.is_closed());

        // Once empty, try_close_or_drain atomically closes admission.
        assert!(ch.try_close_or_drain().is_none());
        assert!(ch.is_closed());
        assert_eq!(
            ch.push_steer("late steer", SteeringSource::Terminal),
            Err(STEER_CLOSED_ERR)
        );

        // close_and_drain_remaining recovers any unconsumed items on forced exit.
        let ch2 = SteeringChannel::new(DeliveryMode::OneAtATime);
        ch2.push_steer("a", SteeringSource::Terminal).unwrap();
        ch2.push_steer("b", SteeringSource::Voice).unwrap();
        let leftover = ch2.close_and_drain_remaining();
        assert!(ch2.is_closed());
        assert_eq!(
            leftover.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(ch2.push_steer("c", SteeringSource::Terminal), Err(STEER_CLOSED_ERR));
    }

    #[test]
    fn p0_contracts_live_steering_types_validate_against_lyon_contracts() {
        use lyon_contracts::generated::steering as cs;
        use lyon_contracts::validate;

        let map_mode = |m: DeliveryMode| match m {
            DeliveryMode::OneAtATime => cs::DeliveryMode::OneAtATime,
            DeliveryMode::All => cs::DeliveryMode::All,
        };
        let map_priority = |p: SteeringPriority| match p {
            SteeringPriority::FollowUp => cs::SteeringPriority::FollowUp,
            SteeringPriority::LoopSteer => cs::SteeringPriority::LoopSteer,
            SteeringPriority::ApprovalOrQuestion => cs::SteeringPriority::ApprovalOrQuestion,
            SteeringPriority::UserSteer => cs::SteeringPriority::UserSteer,
        };
        let map_source = |s: SteeringSource| match s {
            SteeringSource::Terminal => cs::SteeringSource::Terminal,
            SteeringSource::Voice => cs::SteeringSource::Voice,
            SteeringSource::Broker => cs::SteeringSource::Broker,
            SteeringSource::Subagent => cs::SteeringSource::Subagent,
            SteeringSource::System => cs::SteeringSource::System,
        };

        // 1. Live SteeringChannel priority + FIFO ordering validates as SteeredEvent.
        let ch = SteeringChannel::new(DeliveryMode::All);
        ch.push_with_priority("loop hint", SteeringPriority::LoopSteer, SteeringSource::System).unwrap();
        ch.push_steer("user first", SteeringSource::Terminal).unwrap();
        ch.push_steer("user second", SteeringSource::Voice).unwrap();
        ch.push_with_priority("approval", SteeringPriority::ApprovalOrQuestion, SteeringSource::Broker).unwrap();
        let drained = ch.drain_steer();
        assert_eq!(drained.len(), 4);

        let delivered: Vec<cs::SteeringItem> = drained
            .iter()
            .enumerate()
            .map(|(idx, it)| cs::SteeringItem {
                id: it.id,
                text: it.text.clone(),
                priority: map_priority(it.priority),
                source: map_source(it.source),
                created_at_ms: Some(crate::log::now_ms()),
                seq: Some((idx + 1) as u64),
                checkpoint: Some(cs::SteeringCheckpoint::Cp2ToolWaveSkip),
            })
            .collect();

        for item in &delivered {
            let v = serde_json::to_value(item).unwrap();
            validate("steering", "SteeringItem", &v).expect("live SteeringItem must satisfy lyon-contracts");
        }

        let event = cs::SteeredEvent {
            turn_id: "turn_p0_rust".to_owned(),
            checkpoint: cs::SteeringCheckpoint::Cp2ToolWaveSkip,
            delivered,
            mode: Some(map_mode(ch.mode())),
            queue_depth_after: Some(ch.counts().0 as u32),
        };
        let ev_val = serde_json::to_value(&event).unwrap();
        validate("steering", "SteeredEvent", &ev_val).expect("live SteeredEvent must satisfy lyon-contracts");

        // 2. Live skipped_tool_result satisfies SkippedToolResult contract ([skipped] + tool_call_id).
        let raw_skipped = skipped_tool_result("call_p0_42");
        let contract_skipped = cs::SkippedToolResult {
            tool_call_id: raw_skipped["tool_call_id"].as_str().unwrap().to_owned(),
            content: raw_skipped["content"].as_str().unwrap().to_owned(),
            name: Some("shell".to_owned()),
            reason: Some("user steer at cp2".to_owned()),
        };
        let skipped_val = serde_json::to_value(&contract_skipped).unwrap();
        validate("steering", "SkippedToolResult", &skipped_val)
            .expect("live skipped_tool_result must satisfy lyon-contracts");

        // 3. Live steering_user_message satisfies SteeringUserMessage contract.
        let raw_msg = steering_user_message(&drained);
        assert_eq!(raw_msg["lyon_steering"], "steer");
        let contract_msg = cs::SteeringUserMessage {
            text: raw_msg["content"].as_str().unwrap().to_owned(),
            lyon_steering: raw_msg.get("lyon_steering").is_some(),
            stripped_before_model: true,
            source: Some(cs::SteeringSource::Terminal),
            priority: Some(cs::SteeringPriority::UserSteer),
        };
        let msg_val = serde_json::to_value(&contract_msg).unwrap();
        validate("steering", "SteeringUserMessage", &msg_val)
            .expect("live steering_user_message must satisfy lyon-contracts");

        // 4. Broker /steer HTTP request + 200 accepted + 404 legacy fallback responses validate.
        let req_val = serde_json::to_value(cs::SteerHttpRequest {
            turn_id: "turn_p0_rust".to_owned(),
            text: "pivot to unit tests".to_owned(),
            source: Some(cs::SteeringSource::Broker),
            priority: Some(cs::SteeringPriority::UserSteer),
            mode: Some(cs::DeliveryMode::OneAtATime),
        }).unwrap();
        validate("steering", "SteerHttpRequest", &req_val).expect("SteerHttpRequest valid");

        let ok_resp = serde_json::to_value(cs::SteerHttpResponse {
            status: 200,
            accepted: true,
            item_id: Some(1),
            queue_depth: Some(1),
            fallback: None,
            error: None,
        }).unwrap();
        validate("steering", "SteerHttpResponse", &ok_resp).expect("200 SteerHttpResponse valid");

        let legacy_404 = serde_json::to_value(cs::SteerHttpResponse {
            status: 404,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: Some("queue_next_turn".to_owned()),
            error: Some("legacy host does not support POST /steer".to_owned()),
        }).unwrap();
        validate("steering", "SteerHttpResponse", &legacy_404).expect("404 legacy fallback valid");
    }

    #[test]
    fn p0_contracts_golden_steering_fixtures_pass_and_reject() {
        use lyon_contracts::{validate_envelope, ContractEnvelope};
        use std::path::Path;

        let golden_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../apex-shared/lyon-contracts/golden");
        assert!(golden_root.is_dir(), "missing shared golden dir: {}", golden_root.display());

        let mut valid_count = 0usize;
        for entry in std::fs::read_dir(golden_root.join("valid")).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy();
            if !name.starts_with("steering_") || !name.ends_with(".json") {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap();
            let env: ContractEnvelope = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("valid fixture {}: {e}", path.display()));
            validate_envelope(&env)
                .unwrap_or_else(|e| panic!("valid fixture {} failed: {e}", path.display()));
            valid_count += 1;
        }
        assert!(valid_count >= 6, "expected >=6 valid steering golden fixtures, got {valid_count}");

        let mut invalid_count = 0usize;
        for entry in std::fs::read_dir(golden_root.join("invalid")).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy();
            if !name.starts_with("steering_") || !name.ends_with(".json") {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap();
            if let Ok(env) = serde_json::from_str::<ContractEnvelope>(&raw) {
                assert!(
                    validate_envelope(&env).is_err(),
                    "invalid fixture {} unexpectedly validated",
                    path.display()
                );
            }
            invalid_count += 1;
        }
        assert!(invalid_count >= 5, "expected >=5 invalid steering golden fixtures, got {invalid_count}");
    }
}
