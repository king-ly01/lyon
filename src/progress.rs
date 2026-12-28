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
    ((cjk * 2 + 2) / 3 + (ascii + 3) / 4).max(1)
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

impl Event {
    pub fn json(&self, session: &str) -> Value {
        let mut value = match self {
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
        };
        value["session"] = json!(session);
        value["ts_ms"] = json!(crate::log::now_ms());
        value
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
}
