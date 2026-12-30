use crate::Result;
use crate::tools::Tools;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::sync::LazyLock;
use tokio::sync::Semaphore;

const MAX_CHECKS: usize = 16;
const DIGEST_LIMIT: u64 = 64 * 1024 * 1024;
const TEXT_LIMIT: usize = 4 * 1024 * 1024;
const REGEX_LIMIT: usize = 1 << 20;
pub(crate) static SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(2));

const MISSING: &str = "missing";
const UNREADABLE: &str = "unreadable";
pub(crate) const DENIED: &str = "read denied: path outside workspace or unsafe link";

#[derive(Clone, Debug)]
pub(crate) enum Check {
    Sha256 {
        path: String,
        expected: String,
    },
    JsonField {
        path: String,
        pointer: String,
        exists: Option<bool>,
        equals: Option<Value>,
    },
    Regex {
        path: String,
        pattern: regex::Regex,
        expected: bool,
    },
    ExitCode {
        expected: i64,
    },
    ProcessRunning {
        name: String,
        expected: bool,
    },
    WindowTitle {
        pattern: regex::Regex,
        expected: bool,
    },
    FileExists {
        path: String,
        expected: bool,
    },
    FileSize {
        path: String,
        min_bytes: Option<u64>,
        max_bytes: Option<u64>,
    },
    NonEmpty {
        path: String,
    },
}

impl Check {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Sha256 { .. } => "sha256",
            Self::JsonField { .. } => "json_field",
            Self::Regex { .. } => "regex",
            Self::ExitCode { .. } => "exit_code",
            Self::ProcessRunning { .. } => "process_running",
            Self::WindowTitle { .. } => "window_title",
            Self::FileExists { .. } => "file_exists",
            Self::FileSize { .. } => "file_size",
            Self::NonEmpty { .. } => "non_empty",
        }
    }

    pub(crate) fn path(&self) -> Option<&str> {
        match self {
            Self::Sha256 { path, .. }
            | Self::JsonField { path, .. }
            | Self::Regex { path, .. }
            | Self::FileExists { path, .. }
            | Self::FileSize { path, .. }
            | Self::NonEmpty { path } => Some(path),
            Self::ExitCode { .. } | Self::ProcessRunning { .. } | Self::WindowTitle { .. } => None,
        }
    }
}

pub(crate) fn artifact(kind: &str) -> bool {
    matches!(
        kind,
        "file_exists" | "file_size" | "non_empty" | "sha256" | "regex" | "json_field"
    )
}

pub(crate) fn parse(value: &Value) -> Result<Vec<Check>> {
    let items = value
        .as_array()
        .ok_or("verify must be an array of checks")?;
    if items.is_empty() || items.len() > MAX_CHECKS {
        return Err(format!("verify must list between 1 and {MAX_CHECKS} checks").into());
    }
    items.iter().map(one).collect()
}

fn only(object: &serde_json::Map<String, Value>, kind: &str, fields: &[&str]) -> Result<()> {
    match object.keys().find(|key| !fields.contains(&key.as_str())) {
        Some(unknown) => Err(format!("{kind} check has an unknown field: {unknown}").into()),
        None => Ok(()),
    }
}

fn one(item: &Value) -> Result<Check> {
    let object = item.as_object().ok_or("each check must be an object")?;
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("each check needs a kind string")?;
    let text = |field: &str| -> Result<String> {
        object
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("{kind} check needs a non-empty {field} string").into())
    };
    let flag = |field: &str| -> Result<bool> {
        match object.get(field) {
            None => Ok(true),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err(format!("{kind} check field {field} must be a boolean").into()),
        }
    };
    Ok(match kind {
        "sha256" => {
            only(object, kind, &["kind", "path", "expected"])?;
            let expected = text("expected")?;
            if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("sha256 check expected must be 64 hex digits".into());
            }
            Check::Sha256 {
                path: text("path")?,
                expected: expected.to_ascii_lowercase(),
            }
        }
        "json_field" => {
            only(
                object,
                kind,
                &["kind", "path", "pointer", "exists", "equals"],
            )?;
            let pointer = object
                .get("pointer")
                .and_then(Value::as_str)
                .filter(|pointer| valid_pointer(pointer))
                .ok_or("json_field check needs an RFC 6901 pointer")?
                .to_owned();
            let exists = match object.get("exists") {
                None => None,
                Some(Value::Bool(value)) => Some(*value),
                Some(_) => {
                    return Err("json_field check field exists must be a boolean".into());
                }
            };
            let equals = object.get("equals").cloned();
            if exists.is_none() && equals.is_none() {
                return Err("json_field check needs exists or equals".into());
            }
            if exists == Some(false) && equals.is_some() {
                return Err(
                    "json_field check cannot demand a value for a field that must not exist".into(),
                );
            }
            Check::JsonField {
                path: text("path")?,
                pointer,
                exists,
                equals,
            }
        }
        "process_running" => {
            only(object, kind, &["kind", "name", "expected"])?;
            let name = text("name")?;
            if name.chars().count() > 128
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control)
            {
                return Err("invalid process name".into());
            }
            Check::ProcessRunning {
                name,
                expected: flag("expected")?,
            }
        }
        "regex" | "window_title" => {
            if kind == "window_title" {
                only(object, kind, &["kind", "pattern", "expected"])?;
            } else {
                only(object, kind, &["kind", "path", "pattern", "expected"])?;
            }
            let pattern = text("pattern")?;
            let pattern = regex::RegexBuilder::new(&pattern)
                .size_limit(REGEX_LIMIT)
                .build()
                .map_err(|_| "regex check pattern does not compile or is too large")?;
            let expected = flag("expected")?;
            if kind == "window_title" {
                Check::WindowTitle { pattern, expected }
            } else {
                Check::Regex {
                    path: text("path")?,
                    pattern,
                    expected,
                }
            }
        }
        "exit_code" => {
            only(object, kind, &["kind", "expected"])?;
            Check::ExitCode {
                expected: object
                    .get("expected")
                    .and_then(Value::as_i64)
                    .ok_or("exit_code check needs an integer expected")?,
            }
        }
        "file_exists" => {
            only(object, kind, &["kind", "path", "expected"])?;
            Check::FileExists {
                path: text("path")?,
                expected: flag("expected")?,
            }
        }
        "file_size" => {
            only(object, kind, &["kind", "path", "min_bytes", "max_bytes"])?;
            let bound = |field: &str| -> Result<Option<u64>> {
                match object.get(field) {
                    None => Ok(None),
                    Some(value) => value.as_u64().map(Some).ok_or_else(|| {
                        format!("file_size check field {field} must be a non-negative integer")
                            .into()
                    }),
                }
            };
            let min_bytes = bound("min_bytes")?;
            let max_bytes = bound("max_bytes")?;
            if min_bytes.is_none() && max_bytes.is_none() {
                return Err("file_size check needs min_bytes or max_bytes".into());
            }
            if min_bytes.zip(max_bytes).is_some_and(|(min, max)| min > max) {
                return Err("file_size check min_bytes exceeds max_bytes".into());
            }
            Check::FileSize {
                path: text("path")?,
                min_bytes,
                max_bytes,
            }
        }
        "non_empty" => {
            only(object, kind, &["kind", "path"])?;
            Check::NonEmpty {
                path: text("path")?,
            }
        }
        _ => return Err("unsupported check kind".into()),
    })
}

fn valid_pointer(pointer: &str) -> bool {
    if pointer.is_empty() {
        return true;
    }
    if !pointer.starts_with('/') {
        return false;
    }
    let mut rest = pointer;
    while let Some(at) = rest.find('~') {
        match rest[at + 1..].chars().next() {
            Some('0' | '1') => rest = &rest[at + 2..],
            _ => return false,
        }
    }
    true
}

pub(crate) fn schema() -> Value {
    let check = |kind: &str, mut properties: Value, required: &[&str]| {
        properties["kind"] = json!({"type":"string","enum":[kind]});
        let mut fields = vec!["kind"];
        if artifact(kind) {
            properties["path"] = json!({"type":"string","minLength":1});
            fields.push("path");
        }
        fields.extend_from_slice(required);
        json!({"type":"object","properties":properties,"required":fields,"additionalProperties":false})
    };
    let flag = json!({"type":"boolean","default":true});
    let bound = json!({"type":"integer","minimum":0});
    let mut size = check(
        "file_size",
        json!({"min_bytes":bound,"max_bytes":bound}),
        &[],
    );
    size["anyOf"] = json!([{"required":["min_bytes"]},{"required":["max_bytes"]}]);
    let mut field = check(
        "json_field",
        json!({"pointer":{"type":"string","description":"RFC 6901"},"exists":{"type":"boolean"},"equals":{"anyOf":[{"type":"string"},{"type":"number"},{"type":"boolean"},{"type":"null"}]}}),
        &["pointer"],
    );
    field["anyOf"] = json!([{"required":["exists"]},{"required":["equals"]}]);
    json!({"type":"array","minItems":1,"maxItems":MAX_CHECKS,"items":{"anyOf":[
        check("exit_code",json!({"expected":{"type":"integer"}}), &["expected"]),
        check("process_running",json!({"name":{"type":"string","minLength":1,"maxLength":128,"description":"Executable name only, without paths or control characters"},"expected":flag}), &["name"]),
        check("window_title",json!({"pattern":{"type":"string","minLength":1,"description":"Regex for visible top-level window titles. Fails if inspection is unavailable."},"expected":flag}), &["pattern"]),
        check("file_exists",json!({"expected":flag}), &[]),
        size, check("non_empty",json!({}), &[]),
        check("sha256",json!({"expected":{"type":"string","pattern":"^[0-9a-fA-F]{64}$"}}), &["expected"]),
        check("regex",json!({"pattern":{"type":"string","minLength":1},"expected":flag}), &["pattern"]),
        field
    ]}})
}

pub(crate) async fn evaluate(tools: &Tools, checks: &[Check], process: &Value) -> Result<Value> {
    let status = process["status"].as_str();
    if status == Some("running") {
        return Err("task still running; wait before verification".into());
    }
    let code = process["exit_code"].as_i64();
    let tools = tools.clone();
    let checks = checks.to_vec();
    let permit = SLOTS.acquire().await?;
    let verified = tokio::task::spawn_blocking(move || {
        let _slot = permit;
        run_all(&tools, &checks, code)
    })
    .await
    .map_err(|_| "assertion evaluation failed".to_string())?;
    let (results, business_verified) = verified?;
    Ok(json!({
        "process": {
            "status": status,
            "exit_code": code,
            "exited_ok": status == Some("exited") && code == Some(0),
        },
        "business_verified": business_verified,
        "passed": business_verified,
        "provenance_verified": false,
        "results": results,
    }))
}

fn preflight<'a>(tools: &Tools, checks: &'a [Check]) -> Result<HashMap<&'a str, Option<File>>> {
    let mut files = HashMap::new();
    for path in checks.iter().filter_map(Check::path) {
        if files.contains_key(path) {
            continue;
        }
        let file = match tools.open(path) {
            Ok(file) => file,
            Err(error)
                if crate::platform::refusal(error.as_ref())
                    == Some(crate::platform::Refusal::Missing) =>
            {
                None
            }
            Err(_) => return Err(DENIED.into()),
        };
        files.insert(path, file);
    }
    Ok(files)
}

fn run_all(tools: &Tools, checks: &[Check], code: Option<i64>) -> Result<(Vec<Value>, bool)> {
    let mut files = preflight(tools, checks)?;
    let mut results = Vec::with_capacity(checks.len());
    let mut verified = checks.iter().any(|check| artifact(check.kind()));
    for check in checks {
        let file = match check.path() {
            Some(path) => files.get_mut(path).ok_or(DENIED)?.as_mut(),
            None => None,
        };
        let (passed, detail) = run(file, check, code);
        verified &= passed;
        let mut result = json!({"kind": check.kind(), "passed": passed, "detail": detail});
        if let Some(path) = check.path() {
            result["path"] = json!(path);
        }
        results.push(result);
    }
    Ok((results, verified))
}

#[cfg(target_os = "linux")]
fn process_running(name: &str) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let uid = rustix::process::geteuid().as_raw();
    for entry in std::fs::read_dir("/proc").ok()? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.uid() != uid {
            continue;
        }
        let Ok(comm) = std::fs::read(path.join("comm")) else {
            continue;
        };
        // Linux comm is limited to 15 bytes, possibly ending inside UTF-8.
        // A shared prefix alone must never prove executable identity.
        let bytes = name.as_bytes();
        if comm.strip_suffix(b"\n") != Some(&bytes[..bytes.len().min(15)]) {
            continue;
        }
        if bytes.len() > 15 && !std::fs::read_link(path.join("exe")).is_ok_and(|exe| exe.file_name() == Some(std::ffi::OsStr::new(name))) {
            continue;
        }
        let Ok(stat) = std::fs::read(path.join("stat")) else {
            continue;
        };
        if let Some(end) = stat.iter().rposition(|b| *b == b')')
            && let Some(state) = stat.get(end + 2)
            && !matches!(state, b'Z' | b'X' | b'x')
        {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn process_running(_: &str) -> Option<bool> {
    None
}

#[cfg(not(windows))]
fn window_title(_: &regex::Regex) -> Option<bool> {
    None
}

#[cfg(windows)]
use win::{process_running, window_title};

#[cfg(windows)]
mod win {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        exe: [u16; 260],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> RawHandle;
        fn Process32FirstW(snapshot: RawHandle, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: RawHandle, entry: *mut ProcessEntry) -> i32;
    }

    pub(crate) fn process_running(name: &str) -> Option<bool> {
        const TH32CS_SNAPPROCESS: u32 = 2;
        let name = name.to_lowercase();
        // SAFETY: the successful snapshot is owned once; the initialized entry has the Win32 layout and size.
        unsafe {
            let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if raw == -1isize as RawHandle {
                return None;
            }
            let snapshot = OwnedHandle::from_raw_handle(raw);
            let mut entry: ProcessEntry = std::mem::zeroed();
            entry.size = size_of::<ProcessEntry>() as u32;
            let mut more = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
            while more != 0 {
                let end = entry.exe.iter().position(|&c| c == 0).unwrap_or(entry.exe.len());
                if String::from_utf16_lossy(&entry.exe[..end]).to_lowercase() == name {
                    return Some(true);
                }
                more = Process32NextW(snapshot.as_raw_handle(), &mut entry);
            }
            (std::io::Error::last_os_error().raw_os_error() == Some(18)).then_some(false)
        }
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            callback: unsafe extern "system" fn(RawHandle, isize) -> i32,
            data: isize,
        ) -> i32;
        fn IsWindowVisible(window: RawHandle) -> i32;
        fn GetWindowTextW(window: RawHandle, text: *mut u16, count: i32) -> i32;
    }

    struct Search<'a> {
        pattern: &'a regex::Regex,
        found: bool,
        text: Vec<u16>,
    }

    unsafe extern "system" fn visit(window: RawHandle, data: isize) -> i32 {
        // SAFETY: EnumWindows invokes this synchronously with the live Search pointer and a window handle.
        unsafe {
            if IsWindowVisible(window) == 0 {
                return 1;
            }
            let search = &mut *(data as *mut Search<'_>);
            let len = GetWindowTextW(window, search.text.as_mut_ptr(), search.text.len() as i32);
            if len <= 0 || len as usize >= search.text.len() - 1 {
                return 1;
            }
            if search
                .pattern
                .is_match(&String::from_utf16_lossy(&search.text[..len as usize]))
            {
                search.found = true;
                return 0;
            }
            1
        }
    }

    pub(crate) fn window_title(pattern: &regex::Regex) -> Option<bool> {
        let mut search = Search {
            pattern,
            found: false,
            text: vec![0; 32769],
        };
        // SAFETY: the callback borrows search exclusively for the duration of this call.
        let complete = unsafe { EnumWindows(visit, std::ptr::from_mut(&mut search) as isize) };
        (complete != 0 || search.found).then_some(search.found)
    }
}

fn process_result(running: Option<bool>, expected: bool) -> (bool, String) {
    match running {
        Some(running) => (
            running == expected,
            if running { "running" } else { "not_running" }.into(),
        ),
        None => (false, "process inspection unavailable".into()),
    }
}

fn run(file: Option<&mut File>, check: &Check, code: Option<i64>) -> (bool, String) {
    if let Check::ProcessRunning { name, expected } = check {
        return process_result(process_running(name), *expected);
    }
    if let Check::WindowTitle { pattern, expected } = check {
        return match window_title(pattern) {
            Some(found) => (
                found == *expected,
                if found { "matched" } else { "not_matched" }.into(),
            ),
            None => (false, "window inspection unavailable".into()),
        };
    }
    if let Check::ExitCode { expected } = check {
        return match code {
            None => (false, "no exit code".into()),
            Some(code) if code == *expected => (true, format!("exit code {code}")),
            Some(code) => (false, format!("exit code {code}, expected {expected}")),
        };
    }
    match file {
        None => (
            matches!(
                check,
                Check::FileExists {
                    expected: false,
                    ..
                }
            ),
            MISSING.into(),
        ),
        Some(file) => inspect(file, check).unwrap_or_else(|reason| (false, reason.into())),
    }
}

fn inspect(file: &mut File, check: &Check) -> std::result::Result<(bool, String), &'static str> {
    file.rewind().map_err(|_| UNREADABLE)?;
    let text = || {
        let (bytes, over) = crate::tools::read_up_to(file, TEXT_LIMIT).map_err(|_| UNREADABLE)?;
        if over {
            return Err("exceeds 4 MiB");
        }
        String::from_utf8(bytes).map_err(|_| "not UTF-8 text")
    };
    Ok(match check {
        Check::ExitCode { .. } | Check::ProcessRunning { .. } | Check::WindowTitle { .. } => {
            unreachable!()
        }
        Check::FileExists { expected, .. } => (*expected, "present".into()),
        Check::FileSize {
            min_bytes,
            max_bytes,
            ..
        } => {
            let bytes = file.metadata().map_err(|_| UNREADABLE)?.len();
            let within = min_bytes.is_none_or(|min| bytes >= min)
                && max_bytes.is_none_or(|max| bytes <= max);
            (within, format!("{bytes} bytes"))
        }
        Check::Sha256 { expected, .. } => {
            let mut digest = Sha256::new();
            if std::io::copy(&mut file.take(DIGEST_LIMIT + 1), &mut digest)
                .map_err(|_| UNREADABLE)?
                > DIGEST_LIMIT
            {
                return Err("exceeds 64 MiB");
            }
            let matched = format!("{:x}", digest.finalize()) == *expected;
            (
                matched,
                if matched {
                    "digest matched"
                } else {
                    "digest differed"
                }
                .into(),
            )
        }
        Check::Regex {
            pattern, expected, ..
        } => {
            let found = pattern.is_match(&text()?);
            (
                found == *expected,
                if found {
                    "pattern matched"
                } else {
                    "pattern absent"
                }
                .into(),
            )
        }
        Check::NonEmpty { .. } => {
            let found = !text()?.trim().is_empty();
            (
                found,
                if found {
                    "non-empty"
                } else {
                    "empty or whitespace only"
                }
                .into(),
            )
        }
        Check::JsonField {
            pointer,
            exists,
            equals,
            ..
        } => {
            let document: Value = serde_json::from_str(&text()?).map_err(|_| "invalid JSON")?;
            match document.pointer(pointer) {
                None => (*exists == Some(false), "field absent".into()),
                Some(found) if equals.as_ref().is_some_and(|want| found != want) => {
                    (false, "field differed".into())
                }
                Some(_) => (*exists != Some(false), "field present".into()),
            }
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "lyon-assertions-{}-{}",
                std::process::id(),
                crate::platform::serial()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn tools(&self) -> Tools {
            Tools::new(&self.0, false, false).unwrap()
        }

        fn write(&self, name: &str, bytes: impl AsRef<[u8]>) {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn exited(code: i64) -> Value {
        json!({"status": "exited", "exit_code": code})
    }

    #[test]
    fn signal_inputs_are_bounded_and_redacted() {
        for name in ["", "a/b", "a\\b", "a\0b", "a\nb", &"x".repeat(129)] {
            assert!(one(&json!({"kind":"process_running","name":name})).is_err());
        }
        for pattern in ["", "[", "(a{1000}){1000}"] {
            assert!(one(&json!({"kind":"window_title","pattern":pattern})).is_err());
        }
        let checks = json!([{"kind":"process_running","name":"CANARY-name"},
                            {"kind":"window_title","pattern":"CANARY-title"}]);
        let audit = super::super::delegation::verify_audit(None, "task-1", &checks, &json!({}));
        assert_eq!(
            audit["kinds"],
            json!({"process_running":1,"window_title":1})
        );
        assert!(!audit.to_string().contains("CANARY"));
    }

    #[test]
    fn unavailable_process_inspection_never_proves_presence_or_absence() {
        for expected in [true, false] {
            assert_eq!(
                process_result(None, expected),
                (false, "process inspection unavailable".into())
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_process_requires_artifact_and_every_signal_must_pass() -> Result<()> {
        let root = Root::new();
        root.write("report", "done");
        let name = std::fs::read_to_string("/proc/self/comm")?;
        let live = json!({"kind":"process_running","name":name.trim_end()});
        let absent = json!({"kind":"process_running","name":"CANARY-never-running-process","expected":false});
        let file = json!({"kind":"non_empty","path":"report"});
        for (input, pass) in [
            (json!([live]), false),
            (json!([live, absent, file]), true),
            (
                json!([file,{"kind":"process_running","name":name.trim_end(),"expected":false}]),
                false,
            ),
        ] {
            let v = evaluate(&root.tools(), &parse(&input)?, &exited(0)).await?;
            assert_eq!(v["results"][0]["passed"], true);
            assert_eq!(v["business_verified"], pass);
            assert_eq!(v["passed"], pass);
            assert!(!v.to_string().contains("CANARY"));
            assert!(!v.to_string().contains(name.trim_end()));
            assert!(!v.to_string().contains("pid"));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unavailable_window_inspection_never_proves_absence() -> Result<()> {
        let root = Root::new();
        for expected in [true, false] {
            let checks = parse(
                &json!([{"kind":"window_title","pattern":"CANARY-title","expected":expected}]),
            )?;
            let v = evaluate(&root.tools(), &checks, &exited(0)).await?;
            assert_eq!(
                v["results"][0],
                json!({"kind":"window_title","passed":false,"detail":"window inspection unavailable"})
            );
            assert_eq!(v["business_verified"], false);
            assert_eq!(v["passed"], false);
            assert!(!v.to_string().contains("CANARY"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn process_success_is_not_business_evidence() {
        let root = Root::new();
        let tools = root.tools();
        let checks = parse(&json!([{"kind":"exit_code","expected":0}])).unwrap();
        let result = evaluate(&tools, &checks, &exited(0)).await.unwrap();
        assert_eq!(result["process"]["exited_ok"], true);
        assert_eq!(result["results"][0]["passed"], true);
        assert_eq!(result["business_verified"], false);
        assert_eq!(result["passed"], false);
        assert_eq!(result["provenance_verified"], false);
        assert!(
            evaluate(&tools, &checks, &json!({"status":"running"}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn process_and_all_six_artifacts_are_checked_independently() {
        let root = Root::new();
        root.write("report", "private");
        root.write("blank", " \t\n");
        root.write("doc", r#"{"ok":true}"#);
        let tools = root.tools();
        for good in [true, false] {
            let checks=parse(&json!([
                {"kind":"exit_code","expected":0},
                {"kind":"file_exists","path":if good {"report"} else {"missing"}},
                {"kind":"file_size","path":"report","min_bytes":1,"max_bytes":if good {7} else {6}},
                {"kind":"non_empty","path":if good {"report"} else {"blank"}},
                {"kind":"sha256","path":"report","expected":if good {format!("{:X}",Sha256::digest(b"private"))} else {"0".repeat(64)}},
                {"kind":"regex","path":"report","pattern":"^private$","expected":good},
                {"kind":"json_field","path":"doc","pointer":"/ok","exists":true,"equals":good}
            ])).unwrap();
            for code in [0, 1] {
                let v = evaluate(&tools, &checks, &exited(code)).await.unwrap();
                assert_eq!(v["business_verified"], good && code == 0);
                assert_eq!(v["passed"], good && code == 0);
                assert_eq!(v["results"][0]["passed"], code == 0);
                assert!(
                    v["results"].as_array().unwrap()[1..]
                        .iter()
                        .all(|r| r["passed"] == good)
                );
                assert!(!v.to_string().contains("private"));
            }
        }
    }

    async fn verify(tools: &Tools, checks: Vec<Value>) -> crate::Result<Value> {
        let checks = parse(&json!(checks)).unwrap();
        evaluate(tools, &checks, &exited(0)).await
    }

    async fn assert_denied(tools: &Tools, checks: Vec<Value>, path: &str) {
        match verify(tools, checks).await {
            Err(error) => assert_eq!(error.to_string(), DENIED, "{path}"),
            Ok(report) => panic!("{path}: verification reported {report}"),
        }
    }

    #[tokio::test]
    async fn missing_paths_pass_but_refused_paths_abort_every_check() {
        let root = Root::new();
        root.write("report", "private");
        root.write("secret", "secret");
        root.write("dir/inner", "x");
        std::fs::hard_link(root.0.join("secret"), root.0.join("hard")).unwrap();
        let outside = Root::new();
        outside.write("secret", "secret");
        let (absolute, inside) = (outside.0.join("secret"), root.0.join("report"));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&absolute, root.0.join("link")).unwrap();
        let refused = [
            "../secret",
            absolute.to_str().unwrap(),
            inside.to_str().unwrap(),
            "hard",
            "hard/file",
            "dir",
            #[cfg(unix)]
            "link",
        ];
        let tools = root.tools();
        let legal = vec![
            json!({"kind":"file_exists","path":"missing","expected":false}),
            json!({"kind":"file_exists","path":"missing/dir/file","expected":false}),
            json!({"kind":"file_exists","path":"report","expected":true}),
            json!({"kind":"non_empty","path":"report"}),
            json!({"kind":"sha256","path":"report","expected":format!("{:X}",Sha256::digest(b"private"))}),
            json!({"kind":"regex","path":"report","pattern":"^private$","expected":true}),
        ];
        let v = verify(&tools, legal.clone()).await.unwrap();
        assert_eq!(v["passed"], true);
        assert_eq!(v["business_verified"], true);
        assert!(
            v["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["passed"] == true)
        );
        for path in refused {
            for alone in [
                json!({"kind":"file_exists","path":path,"expected":false}),
                json!({"kind":"non_empty","path":path}),
            ] {
                assert_denied(&tools, vec![alone], path).await;
            }
            let mut mixed = legal.clone();
            mixed.insert(
                mixed.len() / 2,
                json!({"kind":"file_exists","path":path,"expected":false}),
            );
            assert_denied(&tools, mixed, path).await;
        }
    }

    #[tokio::test]
    async fn oversized_files_fail_even_for_negative_matches() {
        let root = Root::new();
        for (name, len) in [("big", TEXT_LIMIT as u64), ("huge", DIGEST_LIMIT)] {
            std::fs::File::create(root.0.join(name))
                .unwrap()
                .set_len(len + 1)
                .unwrap();
        }
        let checks = parse(&json!([
            {"kind":"regex","path":"big","pattern":"absent","expected":false},
            {"kind":"non_empty","path":"big"},
            {"kind":"json_field","path":"big","pointer":"","exists":false},
            {"kind":"sha256","path":"huge","expected":"0".repeat(64)}
        ]))
        .unwrap();
        let v = evaluate(&root.tools(), &checks, &exited(0)).await.unwrap();
        assert!(
            v["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["passed"] == false && r["detail"].as_str().unwrap().contains("MiB"))
        );
    }

    #[tokio::test]
    async fn json_pointers_follow_rfc_6901() {
        let root = Root::new();
        root.write(
            "doc.json",
            r#"{"a/b": {"c~d": [1, {"": "empty key"}, null]}, "": "root", "n": 3}"#,
        );
        let tools = root.tools();
        let cases = [
            ("/a~1b/c~0d/0", json!(1), true),
            ("/a~1b/c~0d/1/", json!("empty key"), true),
            ("/a~1b/c~0d/1/~0", json!("empty key"), false),
            ("/a~1b/c~0d/2", json!(null), true),
            ("/a~1b/c~0d/01", json!(1), false),
            ("/a~1b/c~0d/-", json!(1), false),
            ("/a~1b/c~0d/3", json!(1), false),
            ("/", json!("root"), true),
            (
                "",
                json!({"a/b": {"c~d": [1, {"": "empty key"}, null]}, "": "root", "n": 3}),
                true,
            ),
            ("/n", json!(3), true),
            ("/n/x", json!(3), false),
            ("/a~1b/c~0d", json!([1, {"": "empty key"}, null]), true),
        ];
        for (pointer, want, expected) in cases {
            let checks = parse(
                &json!([{"kind":"json_field","path":"doc.json","pointer":pointer,"equals":want}]),
            )
            .unwrap();
            assert_eq!(
                evaluate(&tools, &checks, &exited(0)).await.unwrap()["passed"],
                expected,
                "{pointer}"
            );
        }
    }

    #[test]
    fn invalid_specs_are_rejected_before_evaluation() {
        let item = json!({"kind":"file_exists","path":"a"});
        assert!(parse(&json!(vec![item.clone(); 16])).is_ok());
        assert!(parse(&json!(vec![item; 17])).is_err());
        assert!(parse(&json!([])).is_err());
        for check in [
            json!({"kind":"unknown"}),
            json!({"kind":"exit_code","expected":"0"}),
            json!({"kind":"sha256","path":"a","expected":"g".repeat(64)}),
            json!({"kind":"file_size","path":"a","min_bytes":10,"max_bytes":9}),
            json!({"kind":"regex","path":"a","pattern":"["}),
            json!({"kind":"regex","path":"a","pattern":"a{10000000}"}),
            json!({"kind":"non_empty","path":"a","unexpected":true}),
            json!({"kind":"json_field","path":"a","pointer":"/a~2","exists":false}),
            json!({"kind":"json_field","path":"a","pointer":"/a","exists":false,"equals":null}),
        ] {
            assert!(parse(&json!([check])).is_err(), "{check}");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn process52_full_name() {
    use std::process::{Command, Stdio};
    let name = format!("lyon52-long-proc-{}", std::process::id());
    let exe = std::env::temp_dir().join(&name);
    std::fs::hard_link(std::env::current_exe().unwrap(), &exe).or_else(|_| {
        let mut f = std::fs::File::create_new(&exe)?;
        std::io::copy(&mut std::fs::File::open(std::env::current_exe()?)?, &mut f)?;
        std::fs::set_permissions(&exe, std::fs::metadata(std::env::current_exe()?)?.permissions())
    }).unwrap();
    let mut child = Command::new(&exe).args(["--exact", "engine::assertions::process52_wait"]).env("LYON52_WAIT", "1").stdin(Stdio::piped()).spawn().unwrap();
    let hit = process_running(&name);
    let miss = process_running(&format!("{name}-other"));
    drop(child.stdin.take());
    let ok = child.wait().unwrap().success();
    std::fs::remove_file(exe).unwrap();
    assert!(ok && hit == Some(true) && miss == Some(false));
    assert_eq!(process_running(&name), Some(false));
}
#[cfg(all(test, target_os = "linux"))]
#[test]
fn process52_wait() {
    if std::env::var_os("LYON52_WAIT").is_some() {
        std::io::stdin().read_line(&mut String::new()).unwrap();
    }
}
