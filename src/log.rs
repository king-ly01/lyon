//! Lightweight structured JSONL diagnostic logger with automatic size rotation.
use crate::platform;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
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
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() >= MAX_BYTES
    {
        let rotated = path.with_extension("jsonl.1");
        let _ = fs::rename(&path, rotated);
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut file) = opts.open(&path) {
        let _ = writeln!(file, "{serialized}");
    }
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
