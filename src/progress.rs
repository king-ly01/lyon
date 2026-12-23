use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Sender;

const FOLD: &str = "\n… (思考已折叠)";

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

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    TasksUpdated { tasks: Vec<Value>, done: usize },
    Delta(String),
    Thinking(String),
    Thought(Duration),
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
}

impl Event {
    pub fn json(&self, session: &str) -> Value {
        let mut value = match self {
            Self::TasksUpdated { tasks, done } => json!({"type":"tasks_updated","tasks":tasks,"done":done,"total":tasks.len()}),
            Self::Delta(text) => json!({"type":"delta","text":text}),
            Self::Thinking(text) => json!({"type":"thinking","text":text}),
            Self::Thought(elapsed) => {
                json!({"type":"thinking","elapsed_ms":elapsed.as_millis(),"text":""})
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
        };
        value["session"] = json!(session);
        value["ts_ms"] = json!(crate::log::now_ms());
        value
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
    match key.filter(|key| !key.is_empty()) {
        Some(key) => text.replace(key, "[redacted]"),
        None => text.to_owned(),
    }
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
        if sensitive(&self.text[start..].replace('\n', ""), key) {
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
        if self.seen || elapsed >= Duration::from_millis(300) {
            tx.send(Event::Thought(elapsed)).await?;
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
