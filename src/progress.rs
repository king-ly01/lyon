use serde_json::{Value, json};
use std::ops::Deref;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Sender;

const FOLD: &str = "\n… (思考已折叠)";

pub(crate) fn estimate_thought_tokens(text: &str) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let mut cjk = 0usize;
    let mut ascii = 0usize;
    for ch in trimmed.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            cjk += 1;
        }
    }
    estimate_token_counts(ascii, cjk)
}

fn estimate_token_counts(ascii: usize, cjk: usize) -> usize {
    if ascii + cjk == 0 {
        return 0;
    }
    ((cjk * 2).div_ceil(3) + ascii.div_ceil(4)).max(1)
}

#[derive(Default)]
struct TokenEstimate {
    ascii: usize,
    cjk: usize,
    pending_ascii: usize,
    pending_cjk: usize,
    started: bool,
}

impl TokenEstimate {
    fn feed(&mut self, ch: char) {
        if !(printable(ch) || ch == '\n') {
            return;
        }
        if ch.is_whitespace() {
            if self.started {
                if ch.is_ascii() {
                    self.pending_ascii += 1;
                } else {
                    self.pending_cjk += 1;
                }
            }
            return;
        }
        self.started = true;
        self.ascii += self.pending_ascii;
        self.cjk += self.pending_cjk;
        self.pending_ascii = 0;
        self.pending_cjk = 0;
        if ch.is_ascii() {
            self.ascii += 1;
        } else {
            self.cjk += 1;
        }
    }

    fn tokens(&self) -> usize {
        estimate_token_counts(self.ascii, self.cjk)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Succeeded,
    Partial,
    Failed,
    Blocked,
    Unknown,
}

impl ToolStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThoughtEvent {
    pub(crate) elapsed: Duration,
    pub(crate) tokens: usize,
}

impl ThoughtEvent {
    pub(crate) fn new(elapsed: Duration, tokens: usize) -> Self {
        Self { elapsed, tokens }
    }
}

impl Deref for ThoughtEvent {
    type Target = Duration;

    fn deref(&self) -> &Duration {
        &self.elapsed
    }
}

impl From<Duration> for ThoughtEvent {
    fn from(elapsed: Duration) -> Self {
        Self::new(elapsed, 0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    TasksUpdated { tasks: Vec<Value>, done: usize },
    Checking,
    PollWarning,
    Delta(String),
    Thinking(String),
    Thought(ThoughtEvent),
    Retry {
        attempt: usize,
        max: usize,
        reason: String,
    },
    ToolStart {
        call_id: Option<String>,
        name: String,
        title: String,
    },
    ToolEnd {
        call_id: Option<String>,
        status: ToolStatus,
        name: String,
        summary: String,
        ok: bool,
        elapsed: Duration,
        preview: Vec<String>,
    },
    Usage {
        usage: crate::model::Usage,
        prefix_hash: String,
    },
    Steered {
        turn_id: String,
        checkpoint: String,
        delivered: Vec<lyon_contracts::steering::SteeringItem>,
        queue_depth_after: usize,
        text: String,
        mode: String,
        skipped_tools: usize,
    },
}

pub(crate) fn poll_label() -> String {
    use crate::engine::{STALL_HINT, STALL_STOP};
    match crate::i18n::current() {
        crate::i18n::Lang::ZhCn => format!("连续 {STALL_HINT} 批没有新结果，达到 {STALL_STOP} 批将停止轮询。"),
        crate::i18n::Lang::ZhTw => format!("連續 {STALL_HINT} 批沒有新結果，達到 {STALL_STOP} 批將停止輪詢。"),
        _ => format!("No new results for {STALL_HINT} batches. Polling stops at {STALL_STOP}."),
    }
}

pub(crate) fn checking_label() -> &'static str {
    match crate::i18n::current() {
        crate::i18n::Lang::ZhCn => "正在核对任务要求，等待模型响应。",
        crate::i18n::Lang::ZhTw => "正在核對任務要求，等待模型回應。",
        _ => "Checking task requirements; waiting for the model.",
    }
}

/// Semantic category of an event: lets a consumer separate the final answer, tool
/// traffic, verification and pure progress chatter without parsing text.
impl Event {
    pub(crate) fn category(&self) -> &'static str {
        match self {
            Self::Delta(_) | Self::Thinking(_) | Self::Thought(_) => "text",
            Self::ToolStart { .. } | Self::ToolEnd { .. } => "tool",
            Self::Checking | Self::PollWarning | Self::TasksUpdated { .. } => "verification",
            Self::Retry { .. } | Self::Usage { .. } | Self::Steered { .. } => "meta",
        }
    }
}

/// Per-turn identity and ordering stamp shared by every transport. `task_seq` is
/// allocated by [`Envelope`] in publication order, so two consumers replaying the same
/// `task_id` compare equal traces regardless of whether they read loopback SSE, a PTY
/// or piped stream-json. Unknown fields are additive: an old client ignores them.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Stamp {
    pub task_id: Option<String>,
    pub task_seq: u64,
}

/// Allocates the per-turn `task_seq` for one session. Turn boundaries reset the
/// sequence; the task id itself is unique per turn so replay keys stay stable.
/// One envelope serves a whole interactive session: the submit side opens the turn
/// (prompt row, seq 1) and the job continues it (first event, seq 2), so no two
/// rows of a task share a sequence.
#[derive(Clone, Debug, Default)]
pub(crate) struct Envelope {
    task_id: Option<String>,
    seq: u64,
    counter: u64,
    /// Turns the submit side opened whose job has not started yet, in submit order.
    pending: std::collections::VecDeque<(String, Stamp)>,
}

/// Stable replay key of a turn, derived from the prompt alone so that every
/// transport (PTY host, attached terminal, piped stream-json) and the broker's
/// journal agree without passing identity around: the prompt's own `task_id:`
/// field when present, else a hash of the normalized prompt text, always scoped
/// by the caller's turn discriminator (`None` for the first turn of a process)
/// so identical prompts submitted twice stay distinct tasks even with an explicit
/// `task_id:`.
pub(crate) fn task_key(prompt: &str, turn: Option<u64>) -> String {
    use std::hash::{Hash, Hasher};
    if let Some(id) = prompt.lines().find_map(|l| l.strip_prefix("task_id:")) {
        let id = id.trim();
        return match turn {
            Some(turn) => format!("{id}-{turn}"),
            None => id.to_owned(),
        };
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    prompt.trim().hash(&mut h);
    match turn {
        Some(n) => format!("{:016x}-{n}", h.finish()),
        None => format!("{:016x}", h.finish()),
    }
}

impl Envelope {
    /// Starts a new turn. `task_id` defaults to a process-unique id when the caller
    /// has none, so headless and interactive runs both carry a stable replay key.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn begin(&mut self, task_id: Option<String>) -> Stamp {
        self.counter += 1;
        self.task_id = Some(task_id.unwrap_or_else(|| format!("t{}-{}", std::process::id(), self.counter)));
        self.seq = 0;
        Stamp { task_id: self.task_id.clone(), task_seq: 0 }
    }

    /// Starts a new turn whose task id is [`task_key`] of `prompt`, unless the
    /// prompt names one explicitly. The same prompt text on every transport
    /// therefore produces the same replay key.
    ///
    /// The first turn of an envelope takes the bare key (`turn = None`): an
    /// unstamped `Prompt` published at submit time is journaled under exactly that
    /// key, so the prompt row and the job's stamped rows form one task. Later turns
    /// of the same envelope keep a per-turn suffix so repeated prompts stay distinct.
    pub(crate) fn begin_for(&mut self, prompt: &str) -> Stamp {
        self.counter += 1;
        let turn = (self.counter > 1).then_some(self.counter);
        self.task_id = Some(task_key(prompt, turn));
        self.seq = 0;
        Stamp { task_id: self.task_id.clone(), task_seq: 0 }
    }

    pub(crate) fn stamp(&mut self) -> Stamp {
        self.seq += 1;
        Stamp { task_id: self.task_id.clone(), task_seq: self.seq }
    }

    /// The submit side opens the turn for a prompt about to be queued. The returned
    /// stamp is the prompt row itself (`task_seq` 1): the caller journals the prompt
    /// under it, and the job that later runs the prompt takes the turn back with
    /// [`Self::take_turn`] so its first event is seq 2 of the same task, never a
    /// second seq 1.
    pub(crate) fn open_turn(&mut self, prompt: &str) -> Stamp {
        let stamp = self.begin_for(prompt);
        let head = Stamp { task_id: stamp.task_id, task_seq: 1 };
        self.pending.push_back((prompt.trim().to_owned(), head.clone()));
        head
    }

    /// Resumes the turn the submit side opened for `prompt`: the oldest pending
    /// stamp for that prompt, so two queued copies of one prompt run as the two
    /// distinct tasks they were journaled as. A job whose prompt was never
    /// submitted through the envelope (a restored queue, a side question) opens a
    /// fresh turn as `begin_for` would. The envelope is positioned on the prompt
    /// row: its next `stamp` is seq 2.
    pub(crate) fn take_turn(&mut self, prompt: &str) -> Stamp {
        let wanted = prompt.trim();
        let (stamp, resume) = match self.pending.iter().position(|(text, _)| text == wanted) {
            Some(at) => {
                let (_, head) = self.pending.remove(at).unwrap();
                (head.clone(), head.task_seq)
            }
            None => {
                let fresh = self.begin_for(prompt);
                (fresh.clone(), 1)
            }
        };
        self.task_id = stamp.task_id.clone();
        self.seq = resume;
        stamp
    }
}

/// Transcript announcements are emitted only when a meaningful fact changes, while
/// the visible timer keeps advancing on its own. `StatusGate` holds the last announced
/// fingerprint and the time of the last announcement; a changed fact becomes pending
/// immediately and is released once the quiet interval elapsed, while phase changes,
/// blockers and completion are released at once.
///
/// Elapsed time and spinner text are never part of the fingerprint, so a long silent
/// task does not repaint the transcript, yet a new fact at second 61 is announced.
#[derive(Debug)]
pub(crate) struct StatusGate {
    interval: Duration,
    last: Option<Instant>,
    announced: Option<u64>,
    pending: Option<String>,
    seq: u64,
}

/// Separates a status line into its semantic fact and its decoration. Spinner frames
/// and elapsed-time counters (`12s`, `350ms`) move with the clock alone and are
/// dropped; every other number is part of the fact, so a changed queue length, file
/// count or attempt number is announced instead of collapsing into `#`.
pub(crate) fn fact_of(status: &str) -> String {
    status
        .lines()
        .map(fact_of_line)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// One status line with its decoration removed: spinner frames and elapsed-time
/// counters (`12s`, `350ms`) are dropped, whitespace is collapsed and separators
/// left dangling at either end are trimmed, so two labels that differ only in
/// decoration produce byte-identical facts.
fn fact_of_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i < chars.len() && chars[i] == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let number: String = chars[start..i].iter().collect();
            // `12s` / `350ms` is the elapsed counter, not a fact.
            let (unit, len) = if chars[i..].starts_with(&['m', 's']) {
                ("ms", 2)
            } else if chars.get(i) == Some(&'s') {
                ("s", 1)
            } else {
                ("", 0)
            };
            if unit.is_empty() {
                out.push_str(&number);
            } else {
                i += len;
            }
        } else if is_spinner(c) {
            // Braille / block spinner frames carry no fact.
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    // `elapsed` is the label of the stripped counter, not a fact either.
    let mut tokens: Vec<&str> = out.split_whitespace().filter(|t| *t != "elapsed").collect();
    while matches!(tokens.first(), Some(t) if *t == "·" || *t == "•") {
        tokens.remove(0);
    }
    while matches!(tokens.last(), Some(t) if *t == "·" || *t == "•") {
        tokens.pop();
    }
    tokens.join(" ")
}

fn is_spinner(c: char) -> bool {
    matches!(c, '\u{2800}'..='\u{28FF}' | '▖'..='▝' | '◐' | '◓' | '◑' | '◒')
}

impl StatusGate {
    pub(crate) fn new(interval: Duration) -> Self {
        Self { interval, last: None, announced: None, pending: None, seq: 0 }
    }

    fn fingerprint(fact: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        fact.hash(&mut h);
        h.finish()
    }

    /// A status update arrived. `force` marks a phase change, an actionable blocker
    /// or completion, which is published immediately regardless of the quiet interval.
    pub(crate) fn observe(&mut self, now: Instant, status: &str, force: bool) -> Option<String> {
        let fact = fact_of(status);
        if fact.is_empty() {
            return None;
        }
        let fp = Self::fingerprint(&fact);
        self.seq += 1;
        if self.announced == Some(fp) && !force {
            // The screen already shows the current fact: whatever was held for an
            // earlier, since-replaced status is stale and must not surface later.
            self.pending = None;
            return None;
        }
        if force || self.last.is_none_or(|t| now.saturating_duration_since(t) >= self.interval) {
            self.last = Some(now);
            self.announced = Some(fp);
            self.pending = None;
            return Some(fact);
        }
        self.pending = Some(fact);
        None
    }

    /// Timer tick: releases a changed fact that has been waiting past the interval.
    /// Returns the fact to announce, if any. Never announces an unchanged status.
    pub(crate) fn tick(&mut self, now: Instant) -> Option<String> {
        let due = self.last.is_none_or(|t| now.saturating_duration_since(t) >= self.interval);
        if !due {
            return None;
        }
        let fact = self.pending.take()?;
        self.last = Some(now);
        self.announced = Some(Self::fingerprint(&fact));
        Some(fact)
    }

    /// One pass of the owner's event loop while a job runs: the status on screen is
    /// observed, then a pending fact whose interval has elapsed is released. This is
    /// the only path from status text to the transcript, so the visible state never
    /// lags the current fact by more than the interval plus one loop pass: a fact
    /// that arrived inside the quiet window is held by `observe` and let out by
    /// `tick` on a later pass even if nothing else changes.
    pub(crate) fn poll(&mut self, now: Instant, status: &str, force: bool) -> Option<String> {
        self.observe(now, status, force).or_else(|| self.tick(now))
    }

    /// A new turn: nothing announced yet, pending facts are dropped.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn reset(&mut self) {
        self.last = None;
        self.announced = None;
        self.pending = None;
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn last_announced(&self) -> Option<Instant> {
        self.last
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn announcements(&self) -> u64 {
        self.seq
    }
}

impl Event {
    pub fn json(&self, session: &str) -> Value {
        let mut value = self.payload();
        value["session"] = json!(session);
        value["ts_ms"] = json!(crate::log::now_ms());
        value
    }

    /// Same envelope plus the per-turn identity and ordering fields (`task_id`,
    /// `task_seq`, `category`). Old clients that do not know them keep decoding.
    pub(crate) fn stamped_json(&self, session: &str, stamp: &Stamp) -> Value {
        let mut value = self.json(session);
        if let Some(id) = &stamp.task_id {
            value["task_id"] = json!(id);
        }
        value["task_seq"] = json!(stamp.task_seq);
        value["category"] = json!(self.category());
        value
    }

    fn payload(&self) -> Value {
        
        match self {
            Self::TasksUpdated { tasks, done } => json!({"type":"tasks_updated","tasks":tasks,"done":done,"total":tasks.len()}),
            Self::PollWarning => json!({"type":"progress","phase":"poll_warning","source":"system","text":poll_label()}),
            Self::Checking => json!({"type":"progress","phase":"checking","source":"system","text":checking_label()}),
            Self::Delta(text) => json!({"type":"delta","text":text}),
            Self::Thinking(text) => json!({"type":"thinking","text":text}),
            Self::Thought(thought) => {
                json!({"type":"thinking","elapsed_ms":thought.elapsed.as_millis(),"text":""})
            }
            Self::Retry {
                attempt,
                max,
                reason,
            } => json!({"type":"retry","attempt":attempt,"max":max,"reason":reason}),
            Self::ToolStart { call_id, name, title } => {
                json!({"type":"tool_start","call_id":call_id,"name":name,"title":title})
            }
            Self::ToolEnd {
                call_id,
                status,
                name,
                summary,
                ok,
                elapsed,
                preview,
            } => json!({
                "type":"tool_end", "call_id":call_id, "status":status.as_str(),
                "name":name, "summary":summary, "ok":ok,
                "elapsed_ms":elapsed.as_millis(), "preview":preview
            }),
            Self::Usage { usage, prefix_hash } => json!({"type":"usage","usage":usage.to_json(),"prefix_hash":prefix_hash}),
            Self::Steered {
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
        }
    }

    /// Projects `Event::Steered` into its canonical `lyon-contracts` `SteeredEvent` JSON payload.
    pub fn contract_steered_json(&self) -> Option<Value> {
        match self {
            Self::Steered {
                turn_id,
                checkpoint,
                delivered,
                queue_depth_after,
                mode,
                ..
            } => {
                let contract_mode = match mode.as_str() {
                    "all" => lyon_contracts::steering::DeliveryMode::All,
                    _ => lyon_contracts::steering::DeliveryMode::OneAtATime,
                };
                let contract_cp = match checkpoint.as_str() {
                    "cp2_tool_wave_skip" => lyon_contracts::steering::SteeringCheckpoint::Cp2ToolWaveSkip,
                    "cp3_pre_finish" => lyon_contracts::steering::SteeringCheckpoint::Cp3PreFinish,
                    _ => lyon_contracts::steering::SteeringCheckpoint::Cp1ThinkingSoftCancel,
                };
                let ev = lyon_contracts::steering::SteeredEvent {
                    turn_id: turn_id.clone(),
                    checkpoint: contract_cp,
                    delivered: delivered.clone(),
                    mode: Some(contract_mode),
                    queue_depth_after: Some(*queue_depth_after as u32),
                };
                serde_json::to_value(&ev).ok()
            }
            _ => None,
        }
    }
}

fn printable(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

fn sensitive(text: &str, key: Option<&str>) -> bool {
    if credential_bearing(text, key) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    [
        "authorization",
        "bearer ",
        "password",
        "passwd",
        "token=",
        "token:",
        "token\"",
        "token ",
        "secret",
        "api_key",
        "apikey",
        "api-key",
        "api key",
        "access_key",
        "key=",
        "cookie",
        "private key",
        "sk-proj-",
        "ghp_",
        "github_pat_",
        "akia",
        "eyjhb",
        "xoxb-",
        "credential=",
        "credential:",
        "credential\"",
        "--key ",
        "密钥",
        "密码",
    ]
    .iter()
    .any(|s| lower.contains(s))
        || lower
            .match_indices("sk-")
            .any(|(i, _)| i == 0 || !lower.as_bytes()[i - 1].is_ascii_alphanumeric())
}

// Only relax well-known neutral phrases in prose, never permission rules or titles.
fn sensitive_prose(text: &str, key: Option<&str>) -> bool {
    static LABELS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:token (?:count|budget|usage)|password reset instructions|cookie policy|authorization flow)\b|密码修改页面").unwrap()
    });
    if !sensitive(text, key) && !crate::context::secret(text) { return false; }
    if credential_bearing(text, key) { return true; }
    let clean = LABELS.replace_all(text, "");
    sensitive(&clean, key) || crate::context::secret(&clean) || clean.contains(['=', ':', '：'])
}

pub(crate) fn prose_line(text: &str, key: Option<&str>) -> String {
    let line = clean_printable(text);
    if sensitive_prose(&line, key) { return String::new(); }
    line.chars().take(240).collect()
}

/// A character of a token: letters, digits and `-_.+`.
fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-_.+".contains(c)
}

/// Whether one token has the shape of a vendor key, a JWT or an opaque secret: long enough
/// to be one and not a run of the same character.
pub(crate) fn credential_token(token: &str) -> bool {
    token.len() >= 10
        && token.as_bytes().windows(2).any(|w| w[0] != w[1])
        && crate::mcp::credential(token)
}

/// Whether text carries a secret by shape: the model key itself, a credential-shaped token,
/// a URL with userinfo, or an authorization header. Unlike [`sensitive`] it ignores plain
/// keywords, so it suits text whose wording is not ours, such as provider diagnostics.
pub(crate) fn credential_bearing(text: &str, key: Option<&str>) -> bool {
    if key.is_some_and(|k| !k.is_empty() && text.contains(k)) {
        return true;
    }
    if text.split(|c| !token_char(c)).any(credential_token) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    // Whatever the length of the credential after the scheme.
    if lower.contains("authorization:") || lower.contains("bearer ") {
        return true;
    }
    lower.split_whitespace().any(|word| {
        word.split_once("://").is_some_and(|(_, s)| {
            s.split(['/', '?', '#'])
                .next()
                .is_some_and(|host| host.contains('@'))
        })
    })
}

/// The text with every occurrence of the key replaced by `[redacted]`.
pub(crate) fn redact(text: &str, key: Option<&str>) -> String {
    let Some(key) = key.filter(|k| !k.is_empty()) else { return text.to_owned() };
    let secrets = crate::model::wire::Secrets::new(Some(key));
    redact_known(text, &secrets)
}

pub(crate) fn redact_known(text: &str, secrets: &crate::model::wire::Secrets) -> String {
    let safe = secrets.redact(text);
    if !secrets.is_empty() && safe.chars().any(char::is_control)
        && secrets.contains(&safe.chars().filter(|c| !c.is_control()).collect::<String>())
    {
        return "[redacted]".to_owned();
    }
    safe
}

/// The text with every credential-shaped token (vendor key, JWT, opaque secret) replaced by
/// `[redacted]`; for text from outside such as a fetched page, where a credential is a leak
/// rather than the wording.
pub(crate) fn redact_shapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(token_char) {
        let end = rest[start..]
            .find(|c| !token_char(c))
            .map_or(rest.len(), |at| start + at);
        out.push_str(&rest[..start]);
        let token = &rest[start..end];
        if credential_token(token) {
            out.push_str("[redacted]");
        } else {
            out.push_str(token);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn clean_printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\t' {
            out.push_str("  ");
        } else if printable(c) {
            out.push(c);
        }
    }
    out
}

pub fn safe_line(text: &str, key: Option<&str>) -> String {
    let line = clean_printable(text);
    if sensitive(&line, key) {
        return String::new();
    }
    line.chars().take(240).collect()
}

/// Same secret filtering as [`safe_line`] with a generous 2048-char ceiling so
/// terminal-rendered tool commands and error previews stay complete and reflow
/// natively when the user zooms or resizes the terminal.
pub fn safe_display_line(text: &str, key: Option<&str>) -> String {
    let line = clean_printable(text);
    if sensitive(&line, key) {
        return String::new();
    }
    line.chars().take(2048).collect()
}

/// `text` without the characters [`safe_line`] drops and with the key redacted — nothing
/// else: a question is the model's own wording, shown to the user to answer and returned to
/// the model as the answer, so it stays as written (a commit id or any other token remains
/// readable, unlike text fetched from outside) and nothing is cut.
pub fn safe_text(text: &str, key: Option<&str>) -> String {
    let line = clean_printable(text);
    redact(&line, key)
}

pub struct Thought {
    requested: Instant,
    visible: bool,
    seen: bool,
    text: String,
    sent: usize,
    lines: usize,
    estimate: TokenEstimate,
}

impl Thought {
    pub fn new(visible: bool, requested: Instant) -> Self {
        Self {
            requested,
            visible,
            seen: false,
            text: String::new(),
            sent: 0,
            lines: 1,
            estimate: TokenEstimate::default(),
        }
    }

    pub async fn push(
        &mut self,
        part: &str,
        key: Option<&str>,
        tx: &Sender<Event>,
    ) -> crate::Result<()> {
        self.seen = true;
        if !self.visible {
            for c in part.chars() {
                self.estimate.feed(c);
            }
            return Ok(());
        }
        let mut folded = false;
        for c in part.chars().filter(|&c| printable(c) || c == '\n') {
            if self.text.len() + c.len_utf8() > 8192 - FOLD.len() || (c == '\n' && self.lines == 95)
            {
                folded = true;
                break;
            }
            self.lines += usize::from(c == '\n');
            self.text.push(c);
        }
        let overlap = key.map_or(256, |key| (key.len() + 96).max(256));
        let start = self
            .text
            .floor_char_boundary(self.sent.saturating_sub(overlap));
        if sensitive_prose(&self.text[start..].replace('\n', ""), key) {
            self.visible = false;
            tx.send(Event::Thinking("[redacted]".into())).await?;
            return Ok(());
        }
        let pending = &self.text[self.sent..];
        let mut len = key.map_or(pending.len(), |k| crate::model::safe_prefix(pending, k));
        if let Some((prefix, authority)) = self.text.rsplit_once("://")
            && !authority.contains(['/', '?', '#', ' '])
        {
            len = len.min((prefix.len() + 3).saturating_sub(self.sent));
        }
        if len > 0 {
            tx.send(Event::Thinking(pending[..len].to_owned())).await?;
            self.sent += len;
        }
        if folded {
            self.visible = false;
            tx.send(Event::Thinking(FOLD.into())).await?;
        }
        Ok(())
    }

    pub async fn finish(self, tx: &Sender<Event>) -> crate::Result<()> {
        let elapsed = self.requested.elapsed();
        if self.visible && self.sent < self.text.len() {
            tx.send(Event::Thinking(self.text[self.sent..].to_owned()))
                .await?;
        }
        let tokens = if self.visible { 0 } else { self.estimate.tokens() };
        if self.seen || elapsed >= Duration::from_millis(300) {
            tx.send(Event::Thought(ThoughtEvent::new(elapsed, tokens)))
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_event_serialises_without_extra_fields() {
        let mut val = Event::Retry {
            attempt: 1,
            max: 2,
            reason: "r".into(),
        }
        .json("s");
        assert!(val.as_object_mut().unwrap().remove("ts_ms").and_then(|v| v.as_u64()).is_some());
        assert_eq!(
            val,
            json!({"type":"retry","attempt":1,"max":2,"reason":"r","session":"s"})
        );
    }

    #[test]
    fn overlapping_encoded_and_split_keys_are_removed56() {
        for pair in [["fixture-A", "A-secret-tail"], ["A-secret-tail", "fixture-A"]] {
            let mut secrets = crate::model::wire::Secrets::new(Some(pair[0]));
            secrets.add(pair[1]);
            assert_eq!(redact_known("前fixture-A-secret-tail后", &secrets), "前[redacted]后");
        }
        assert_eq!(redact("okay", None), "okay");
        assert_eq!(redact("xABCABCABCy", Some("ABCABC")), "x[redacted]y");
        assert_eq!(redact("a%2Fb and a%2fb", Some("a/b")), "[redacted] and [redacted]");
        assert_eq!(redact("test\nSecret", Some("testSecret")), "[redacted]");
        assert_eq!(redact(r#"safe a\"z"#, Some("a\"z")), "safe [redacted]");
    }

    #[test]
    fn credential_shapes_are_redacted_and_headers_bear_credentials() {
        assert_eq!(
            redact_shapes(
                "key sk-abcdefghij0123456789, JWT eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.eyJzaWduIn0; \
                 words internationalization AES-256-CBC"
            ),
            "key [redacted], JWT [redacted]; words internationalization AES-256-CBC"
        );
        assert_eq!(redact_shapes("a b c"), "a b c");
        assert!(credential_bearing(
            "Authorization: Bearer abc123 rejected",
            None
        ));
        assert!(credential_bearing("request had bearer x in it", None));
        assert!(credential_bearing("echo secret", Some("secret")));
        assert!(!credential_bearing("max tokens exceeded", None));
        assert!(!credential_bearing("key [redacted] rejected", None));
    }

    #[tokio::test]
    async fn hidden_thought_sends_only_the_estimate() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut thought = Thought::new(false, Instant::now() - Duration::from_millis(320));
        thought.push("look into it", None, &tx).await.unwrap();
        assert!(rx.try_recv().is_err(), "hidden text must not be sent");
        thought.finish(&tx).await.unwrap();
        let Event::Thought(thought) = rx.try_recv().unwrap() else {
            panic!("hidden text must not be sent");
        };
        assert_eq!(thought.tokens, 3);
        assert!(thought.elapsed >= Duration::from_millis(300));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn thought_event_wire_keeps_legacy_shape_without_tokens_or_text() {
        let mut val = Event::Thought(ThoughtEvent::new(Duration::from_millis(320), 3)).json("s");
        assert!(val.as_object_mut().unwrap().remove("ts_ms").and_then(|v| v.as_u64()).is_some());
        assert_eq!(
            val,
            json!({"type":"thinking","elapsed_ms":320,"text":"","session":"s"})
        );
    }

    #[tokio::test]
    async fn folds_once_at_utf8_or_line_limit() {
        for part in ["中".repeat(3000), "x\n".repeat(110)] {
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let mut thought = Thought::new(true, Instant::now());
            thought.push(&part, None, &tx).await.unwrap();
            thought.push("later", None, &tx).await.unwrap();
            thought.finish(&tx).await.unwrap();
            let Event::Thinking(text) = rx.try_recv().unwrap() else {
                panic!()
            };
            assert!(part.starts_with(&text) && !text.is_empty());
            assert_eq!(rx.try_recv().unwrap(), Event::Thinking(FOLD.into()));
            let displayed = format!("{text}{FOLD}");
            assert!(displayed.len() <= 8192 && displayed.lines().count() <= 96);
            assert!(displayed.len() >= 8189 || displayed.lines().count() == 96);
            assert!(matches!(rx.try_recv(), Ok(Event::Thought(_))));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn protects_preview_before_shortening() {
        for line in [
            "prefix abc\x1bdef",
            "Bearer abc",
            "https://a:b@localhost/path",
            "API_KEY=abc",
            "ghp_fake",
            "sk-sample",
            "password: abc",
        ] {
            assert!(safe_line(line, Some("abcdef")).is_empty());
        }
        assert_eq!(safe_line("ok\x1b[2J\n\r\u{009b}", None), "ok[2J");
        assert_eq!(safe_line(&"文".repeat(300), None).chars().count(), 240);
    }

    #[tokio::test]
    async fn url_password_is_held_until_authority_is_known() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut thought = Thought::new(true, Instant::now());
        for part in ["visit https:/", "/alice:example-pass", "@example.test/"] {
            thought.push(part, None, &tx).await.unwrap();
        }
        thought.finish(&tx).await.unwrap();
        let mut displayed = String::new();
        while let Ok(Event::Thinking(text)) = rx.try_recv() {
            displayed.push_str(&text);
        }
        assert_eq!(displayed, "visit https://[redacted]");
    }

    #[tokio::test]
    async fn credential_split_by_control_characters_is_not_printed() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut thought = Thought::new(true, Instant::now());
        for part in ["checking abc", "\u{1b}\r", "def", "more"] {
            thought.push(part, Some("abcdef"), &tx).await.unwrap();
        }
        thought.finish(&tx).await.unwrap();
        let mut displayed = String::new();
        while let Ok(Event::Thinking(text)) = rx.try_recv() {
            displayed.push_str(&text);
        }
        assert_eq!(displayed, "checking [redacted]");
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn w4_msg02_envelope_orders_events_within_one_task_and_across_turns() {
        let mut envelope = Envelope::default();
        let first = envelope.begin(None);
        let id = first.task_id.clone().unwrap();
        assert!(!id.is_empty());
        let s1 = envelope.stamp();
        let s2 = envelope.stamp();
        assert_eq!((s1.task_seq, s2.task_seq), (1, 2));
        assert_eq!(s1.task_id.as_deref(), Some(id.as_str()));
        let second = envelope.begin(None);
        assert_ne!(second.task_id.as_deref(), Some(id.as_str()), "a new turn gets a new task id");
        assert_eq!(envelope.stamp().task_seq, 1, "task_seq restarts per turn");
        let event = Event::ToolStart { call_id: Some("c1".into()), name: "shell".into(), title: "t".into() };
        let mut legacy = event.json("sess");
        legacy.as_object_mut().unwrap().remove("ts_ms");
        assert_eq!(legacy["type"], "tool_start");
        assert!(legacy.get("task_id").is_none(), "legacy payload keeps its shape");
        let stamped = event.stamped_json("sess", &s2);
        assert_eq!(stamped["task_id"], id.as_str());
        assert_eq!(stamped["task_seq"], 2);
        assert_eq!(stamped["category"], "tool");
        assert_eq!(stamped["call_id"], "c1");
        // An old decoder that ignores unknown fields still sees every legacy key.
        for key in legacy.as_object().unwrap().keys() {
            assert!(stamped.get(key).is_some(), "missing {key}");
        }
        assert_eq!(Event::Delta("x".into()).category(), "text");
        assert_eq!(Event::Checking.category(), "verification");
        assert_eq!(Event::Retry { attempt: 1, max: 2, reason: String::new() }.category(), "meta");
    }

    #[test]
    fn w4_msg06_status_gate_announces_only_new_facts_on_the_full_timeline() {
        let mut gate = StatusGate::new(Duration::from_secs(60));
        let t0 = Instant::now();
        // 0s: first status is a new fact, announced at once.
        assert_eq!(gate.observe(t0, "Working · read a.rs", false).as_deref(), Some("Working · read a.rs"));
        // 30s, 59s: unchanged status stays silent; the timer keeps running elsewhere.
        assert_eq!(gate.observe(at(t0, 30), "Working · read a.rs", false), None);
        assert_eq!(gate.observe(at(t0, 59), "Working · read a.rs", false), None);
        assert_eq!(gate.tick(at(t0, 59)), None);
        // 60s: still the same fact: nothing to say even though the interval elapsed.
        assert_eq!(gate.observe(at(t0, 60), "Working · read a.rs", false), None);
        assert_eq!(gate.tick(at(t0, 60)), None);
        // 61s: a new fact arrives. It is pending until eligible (last announce was t0, so eligible now).
        assert_eq!(gate.observe(at(t0, 61), "Working · wrote b.rs", false).as_deref(), Some("Working · wrote b.rs"));
        // 119s: another new fact within the interval is retained, not dropped.
        assert_eq!(gate.observe(at(t0, 119), "Working · running tests", false), None);
        assert_eq!(gate.tick(at(t0, 119)), None, "not yet eligible");
        // 120s: the interval since the 61s announcement has not elapsed; 180s: it has.
        assert_eq!(gate.tick(at(t0, 120)), None);
        assert_eq!(gate.tick(at(t0, 180)).as_deref(), Some("Working · running tests"));
        // Repeated facts never repaint; elapsed-only text is the same fact.
        assert_eq!(gate.observe(at(t0, 181), "Working · running tests", false), None);
        assert_eq!(gate.observe(at(t0, 182), "Working · running tests · 123s elapsed", false), None);
        // Phase changes, blockers and completion publish immediately.
        assert_eq!(gate.observe(at(t0, 183), "Waiting for approval", true).as_deref(), Some("Waiting for approval"));
        assert_eq!(gate.observe(at(t0, 184), "Finished after 9s", true).as_deref(), Some("Finished after"));
        // Cancellation and a new turn reset everything.
        gate.reset();
        assert_eq!(gate.observe(at(t0, 185), "Working · running tests", false).as_deref(), Some("Working · running tests"));
        assert_eq!(gate.last_announced(), Some(at(t0, 185)));
        assert!(gate.announcements() >= 7);
    }

    #[test]
    fn w4_msg06_fact_of_strips_elapsed_time_and_spinner_frames() {
        assert_eq!(fact_of("Working · 12s elapsed"), "Working");
        assert_eq!(fact_of("Working · 59s elapsed"), fact_of("Working · 60s elapsed"));
        assert_eq!(fact_of("⠋ 12s · shell · 排队 0"), "shell · 排队 0");
        assert_eq!(fact_of("⠙ 13s · shell · 排队 0"), "shell · 排队 0");
        assert_eq!(fact_of("Working · 1.5s elapsed"), "Working");
        assert_eq!(fact_of("tool 350ms · done"), "tool · done");
        assert_ne!(fact_of("⠋ 12s · shell"), fact_of("⠙ 12s · read_file"));
        // Numbers that are not elapsed time are facts of their own.
        assert_ne!(fact_of("⠋ 12s · 排队 0"), fact_of("⠙ 12s · 排队 1"));
        assert_eq!(fact_of("read 3 files · 2 tests"), "read 3 files · 2 tests");
        assert_eq!(fact_of("重试中 (2/5)"), "重试中 (2/5)");
        assert_ne!(fact_of("重试中 (2/5)"), fact_of("重试中 (3/5)"));
        assert_eq!(fact_of("step 4 of 12 · 30s"), "step 4 of 12");
        // The live timer appended by the status line never changes the fact.
        assert_eq!(fact_of("⠹ 35s · 调用工具: shell · 排队 0 · 35s elapsed"), fact_of("⠸ 100s · 调用工具: shell · 排队 0"));
        assert_eq!(fact_of(""), "");
        assert_eq!(fact_of("  \n "), "");
        assert_eq!(fact_of("·  ·  "), "");
    }

    /// The production loop passes the status label and the clock to `poll` on every
    /// iteration; this drives the same entry point over a timeline and measures how
    /// long the transcript can lag behind the fact on screen.
    #[test]
    fn w4_msg06_poll_bounds_the_visible_state_gap_to_one_interval_per_pass() {
        const INTERVAL: Duration = Duration::from_secs(60);
        const PASS: Duration = Duration::from_secs(1);
        let mut gate = StatusGate::new(INTERVAL);
        let t0 = Instant::now();
        // A fact appears at this offset (seconds) and stays until the next entry.
        let timeline: [(u64, &str); 10] = [
            (0, "⠋ 0s · 调用工具: read a.rs · 排队 0"),
            (20, "⠙ 20s · 调用工具: read b.rs · 排队 0"),
            (35, "⠹ 35s · 调用工具: shell: cargo test · 排队 0"),
            (100, "⠸ 100s · 调用工具: shell: cargo test · 排队 1"),
            (130, "⠼ 130s · 回复中 · 排队 1"),
            (400, "⠴ 400s · 思考中 · 排队 0"),
            (401, "⠦ 401s · 调用工具: shell: sleep · 排队 0"),
            (402, "⠧ 402s · 调用工具: shell: sleep · 排队 1"),
            (403, "⠇ 403s · 调用工具: shell: sleep · 排队 2"),
            (560, "⠏ 560s · 等待模型响应 · 排队 0"),
        ];
        let fact_at = |i: usize| fact_of(timeline[i].1);
        let facts: Vec<String> = (0..timeline.len()).map(fact_at).collect();
        let current = |secs: u64| timeline.iter().rposition(|(at, _)| *at <= secs).unwrap();
        let mut shown: Option<usize> = None;
        let mut released: Vec<Option<u64>> = vec![None; timeline.len()];
        let mut worst_gap = Duration::ZERO;
        for secs in 0..=720u64 {
            let now = t0 + Duration::from_secs(secs);
            let i = current(secs);
            // The label carries the live timer, as the status line does.
            let label = format!("{} · {}s elapsed", timeline[i].1, secs);
            if let Some(fact) = gate.poll(now, &label, false) {
                let j = facts.iter().position(|f| *f == fact).expect("announced a fact that is not on the timeline");
                assert!(j >= i, "announced an older fact {fact:?} while {i} is current");
                shown = Some(j);
                if released[j].is_none() {
                    released[j] = Some(secs);
                    worst_gap = worst_gap.max(Duration::from_secs(secs - timeline[j].0));
                }
            }
            // The invariant: once the current fact has been on screen for longer
            // than the interval, the transcript must already show it.
            if secs - timeline[i].0 > INTERVAL.as_secs() + PASS.as_secs() {
                assert_eq!(shown, Some(i), "at {secs}s the transcript does not show the fact visible since {}s", timeline[i].0);
            }
        }
        assert!(worst_gap <= INTERVAL + PASS, "a fact waited {worst_gap:?}");
        // The releases themselves: the first fact at once; a fact inside the quiet
        // window waits for the interval since the last announcement, then one pass.
        assert_eq!(released[0], Some(0));
        // 20s was superseded at 35s while still pending; the fact on screen at the
        // first eligible pass (60s) is 35s's, announced then with a 25s gap.
        assert_eq!((released[1], released[2]), (None, Some(60)));
        // 100s waited for the interval since the 60s announcement.
        assert_eq!(released[3], Some(120));
        assert_eq!(released[4], Some(180));
        assert_eq!(released[5], Some(400), "after a long silence a new fact is announced at once");
        assert_eq!((released[6], released[7]), (None, None));
        assert_eq!(released[8], Some(460));
        assert_eq!(released[9], Some(560));
        // Forced releases (blocker, completion) never wait.
        assert_eq!(gate.poll(at(t0, 561), "⠋ 561s · 等待审批", true).as_deref(), Some("等待审批"));
        assert_eq!(gate.poll(at(t0, 562), "⠋ 562s · 已完成 · 排队 0", true).as_deref(), Some("已完成 · 排队 0"));
    }
}
