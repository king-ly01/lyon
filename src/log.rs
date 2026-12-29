//! Lightweight structured JSONL diagnostic logger with automatic size rotation.
use crate::platform;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 10 * 1024 * 1024;
static LOCK: Mutex<()> = Mutex::new(());

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn enabled(level: &str) -> bool {
    let raw = std::env::var("LYON_LOG").unwrap_or_else(|_| "info".into());
    let rank = |s: &str| match s.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "0" => 0,
        "error" => 1,
        "warn" | "warning" => 2,
        "info" => 3,
        "debug" | "trace" => 4,
        _ => 3,
    };
    let max_rank = rank(&raw);
    max_rank > 0 && rank(level) <= max_rank
}

pub fn log_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LYON_LOG_FILE") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    platform::data_root()
        .ok()
        .map(|d| d.join("logs").join("lyon.jsonl"))
}

pub fn record(level: &str, event: &str, fields: Value) {
    if !enabled(level) {
        return;
    }
    let Some(path) = log_path() else {
        return;
    };
    let mut fields = fields;
    sanitize(&mut fields);
    let line = json!({
        "ts_ms": now_ms(),
        "level": level,
        "pid": std::process::id(),
        "event": event,
        "fields": fields,
    });
    let Ok(serialized) = serde_json::to_string(&line) else {
        return;
    };
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = append(&path, &serialized);
}

/// Only structured operational metadata approved for diagnostics is persisted.
/// Arbitrary paths, prompts, documents and conversation text are dropped even
/// when they contain no credential-shaped substring.
const APPROVED_LOG_KEYS: &[&str] = &[
    "session", "model", "elapsed_ms", "error", "from", "to", "seconds",
    "attempt", "operation", "decision", "local_only", "peer",
    "stage", "outcome", "source", "requested_escalation", "policy",
    "unsandboxed_once", "unsandboxed_session", "network", "tool", "call", "time_ms",
    "usage", "task_id", "status", "origin", "version", "reason_count", "input_tokens",
    "output_tokens", "cache_read_tokens", "cache_write_tokens", "total_tokens",
    "cost_usd", "duration_ms", "reason_code", "approval", "sandbox", "backend",
];

fn sanitize_string(text: &str) -> String {
    let mut clean = crate::store::redact_output(text);
    if let Ok(home) = std::env::var("HOME") {
        if home.len() > 1 {
            clean = clean.replace(&home, "<home>");
        }
    }
    clean.chars().filter(|c| !c.is_control()).take(240).collect()
}

fn metadata_token(text: &str) -> Option<String> {
    let clean = sanitize_string(text);
    (!clean.is_empty()
        && clean.len() <= 96
        && clean.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/' | b'@')
        }))
    .then_some(clean)
}

fn error_code(text: &str) -> Option<String> {
    let clean = sanitize_string(text);
    let safe = (1..=64).contains(&clean.len())
        && clean.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && clean.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b':')
        });
    safe.then_some(clean)
}

fn sanitize(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items.iter_mut() {
                sanitize(item);
            }
            items.retain(|item| !item.is_string() && !item.is_null());
        }
        Value::Object(map) => {
            map.retain(|k, _| {
                let lower = k.to_ascii_lowercase();
                APPROVED_LOG_KEYS.iter().any(|allowed| *allowed == lower)
            });
            for (k, v) in map.iter_mut() {
                if v.is_string() {
                    let clean = if k.eq_ignore_ascii_case("error") {
                        error_code(v.as_str().unwrap_or_default())
                    } else if k.eq_ignore_ascii_case("session") {
                        metadata_token(v.as_str().unwrap_or_default()).filter(|token| {
                            token.len() <= 64
                                && token.bytes().all(|b| {
                                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                                })
                        })
                    } else {
                        metadata_token(v.as_str().unwrap_or_default())
                    };
                    *v = clean.map_or(Value::Null, Value::String);
                } else {
                    sanitize(v);
                }
            }
            map.retain(|_, v| !v.is_null());
        }
        Value::String(text) => *text = sanitize_string(text),
        _ => (),
    }
}

fn append(path: &std::path::Path, line: &str) -> crate::Result<()> {
    let path = std::path::absolute(path)?;
    let (root, mut parts) = platform::root_and_parts(&path)?;
    let name = parts.pop().ok_or("missing log filename")?;
    let dir = platform::descend(root, &parts, true)?;
    let open = || -> crate::Result<File> {
        #[cfg(unix)]
        {
            use rustix::fs::{openat, Mode, OFlags};
            let flags = OFlags::CREATE | OFlags::APPEND | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
            Ok(File::from(openat(dir.file(), name.as_str(), flags, Mode::RUSR | Mode::WUSR)?))
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            Ok(std::fs::OpenOptions::new().append(true).create(true).custom_flags(0x00200000).open(&path)?)
        }
    };
    let mut file = open()?;
    platform::same_private_file(&dir, &name, &file)?;
    if file.metadata()?.len() >= MAX_BYTES {
        drop(file);
        let rotated = format!("{name}.1");
        #[cfg(unix)]
        rustix::fs::renameat(dir.file(),name.as_str(),dir.file(),rotated.as_str())?;
        #[cfg(windows)]
        std::fs::rename(&path, path.with_file_name(rotated))?;
        file = open()?;
        platform::same_private_file(&dir, &name, &file)?;
    }
    writeln!(file, "{line}")?;
    Ok(())
}

pub fn info(event: &str, fields: Value) {
    record("info", event, fields);
}

#[allow(dead_code)]
pub fn warn(event: &str, fields: Value) {
    record("warn", event, fields);
}

pub fn error(event: &str, fields: Value) {
    record("error", event, fields);
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_fields_only_keep_approved_redacted_metadata() {
        let mut fields = json!({
            "session": "sess-123",
            "error": "cannot read /home/alice/secret.txt with token=canary-secret",
            "path": "/home/alice/private-document.md",
            "body": "DOCUMENT_BODY_MARKER",
            "document": "DOCUMENT_BODY_MARKER",
            "authorization": "canary-secret",
            "detail": ["password=canary-secret"],
            "elapsed_ms": 42,
            "reasons": ["wake", "bearer canary-secret"],
            "usage": {"input_tokens": 3, "body": "DOCUMENT_BODY_MARKER"}
        });
        sanitize(&mut fields);
        let raw = fields.to_string();
        assert!(raw.contains("sess-123"));
        assert!(raw.contains(r#""elapsed_ms":42"#));
        assert!(!raw.contains("canary-secret"));
        assert!(!raw.contains("DOCUMENT_BODY_MARKER"));
        assert!(!raw.contains("private-document"));
        assert!(fields.get("path").is_none());
        assert!(fields.get("body").is_none());
        assert!(fields.get("authorization").is_none());
        assert!(fields.get("reasons").is_none());
        assert!(fields.get("error").is_none(), "prose error bodies are dropped, not persisted");
        assert!(fields["usage"].get("body").is_none());
        let mut extra = json!({
            "session": "DOCUMENT_BODY_MARKER",
            "reason": "DOCUMENT_BODY_MARKER",
            "cwd": "/home/alice/private-document.md",
            "model": "provider/model-x",
            "reason_count": 2,
        });
        sanitize(&mut extra);
        let raw = extra.to_string();
        assert!(!raw.contains("DOCUMENT_BODY_MARKER"));
        assert!(!raw.contains("private-document"));
        assert_eq!(extra["model"], "provider/model-x");
        assert_eq!(extra["reason_count"], 2);
    }
}
