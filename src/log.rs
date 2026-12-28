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

fn sanitize(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(sanitize),
        Value::Object(map) => for (k, v) in map {
            let lower = k.to_ascii_lowercase();
            if ["token", "password", "passwd", "authorization", "credential", "secret", "cookie", "api_key", "api-key", "apikey"].iter().any(|key|lower.contains(key)) && !v.is_number() {
                *v = json!("[redacted]");
            } else { sanitize(v); }
        },
        Value::String(text) => *text = crate::store::redact_output(text),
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
            Ok(File::from(openat(dir.file(), name, flags, Mode::RUSR | Mode::WUSR)?))
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            Ok(std::fs::OpenOptions::new().append(true).create(true).custom_flags(0x00200000).open(&path)?)
        }
    };
    let mut file = open()?;
    platform::same_private_file(&dir, name, &file)?;
    if file.metadata()?.len() >= MAX_BYTES {
        drop(file);
        let rotated = format!("{name}.1");
        #[cfg(unix)]
        rustix::fs::renameat(dir.file(),name,dir.file(),rotated.as_str())?;
        #[cfg(windows)]
        std::fs::rename(&path, path.with_file_name(rotated))?;
        file = open()?;
        platform::same_private_file(&dir, name, &file)?;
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
