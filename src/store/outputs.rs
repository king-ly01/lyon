//! Tool results too large for a turn: the redacted copy kept below the store directory,
//! the summary the model sees in its place and the pages it reads back.
//!
//! A result fits a turn while it is at most [`KEEP_BYTES`] and [`KEEP_LINES`]; anything
//! larger is written, with credentials blanked, to `tool-outputs/<session>/out-N.log`
//! below the store directory, and the model gets its first and last lines, the distinct
//! lines between them that name a failure, and one JSON line saying where the rest is.

use super::Store;
use crate::{
    Result,
    platform::{Dir, Refusal, refusal},
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    io::{BufRead, BufReader, Write},
    sync::LazyLock,
};

/// A result up to this many bytes and lines goes into the turn as it is.
pub(crate) const KEEP_BYTES: usize = 24 * 1024;
pub(crate) const KEEP_LINES: usize = 400;
/// What one spill file holds; the rest of the output is cut with a marker.
const SPILL_BYTES: usize = 4 * 1024 * 1024;
/// Leading and trailing lines of a summary, and the distinct matching lines between.
const EDGE_LINES: u64 = 40;
const ANCHOR_LINES: usize = 24;
/// A summary line is cut to this many bytes, so even 4 MiB lines make a small summary.
const SUMMARY_LINE_BYTES: usize = 200;
/// One page of `read_tool_output`: at most this many lines and this many bytes.
pub(crate) const PAGE_LINES: u64 = 200;
pub(crate) const PAGE_DEFAULT: u64 = 80;
pub(crate) const PAGE_BYTES: usize = 16 * 1024;
/// Kept free for the bracketed last line of a page: every number in it is bounded
/// (a spill holds at most 4 MiB lines, a byte offset is below a page, a requested limit
/// is at most 20 digits), so the page with its footer never exceeds [`PAGE_BYTES`].
const FOOTER_BYTES: usize = 256;
/// The least part of a line worth starting a page entry with.
const LINE_FLOOR: usize = 64;
const ROOT: &str = "tool-outputs";
const TOOL: &str = "read_tool_output";
const REDACTED: &str = "[REDACTED]";

/// The lines of a summary worth reading first: the ones that name a failure.
static ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(error|fail(?:ed|ure)?|panic|traceback|assertion|exception|fatal)\b")
        .unwrap()
});

/// A private key block: its body up to the `END` line, or to the end of the output
/// when the block was cut off.
static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----(?:(?<body>[\s\S]*?)-----END [A-Z ]*PRIVATE KEY(?: BLOCK)?-----|(?<rest>[\s\S]*))",
    )
    .unwrap()
});

/// A secret by its shape and what replaces it; `$1` keeps the words around it.
static SECRETS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        // Credentials behind an `Authorization` header, however they are spelled.
        (
            r#"(?i)(\bauthorization["']?[ \t]*[:=][ \t]*["']?(?:bearer|basic|token)[ \t]+)[A-Za-z0-9\-._~+/=]+"#,
            "${1}[REDACTED]",
        ),
        // A bearer token anywhere, as on a curl command line.
        (
            r"(?i)(\bbearer[ \t]+)[A-Za-z0-9\-._~+/]+=*",
            "${1}[REDACTED]",
        ),
        // The keys of the well-known services, by prefix.
        (
            r"\b(sk-|github_pat_|gh[pousr]_|glpat-|shpat_|nvapi-|xox[abprs]-)[A-Za-z0-9_\-]{20,}",
            "${1}[REDACTED]",
        ),
        (r"\bhf_[A-Za-z0-9]{30,}", "hf_[REDACTED]"),
        (r"\bdop_v1_[a-f0-9]{40}\b", "dop_v1_[REDACTED]"),
        (r"\b([sr]k_(?:live|test)_)[0-9A-Za-z]{16,}", "${1}[REDACTED]"),
        (r"\bAIza[0-9A-Za-z_\-]{35}\b", "[REDACTED]"),
        (r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", "[REDACTED]"),
        (r"\bya29\.[A-Za-z0-9_\-]{16,}", "ya29.[REDACTED]"),
        // A signed token, in three base64url parts.
        (
            r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
            "[REDACTED]",
        ),
        // A password inside a URL.
        (
            r"(?i)\b([a-z][a-z0-9+.\-]*://[^/\s:@]+:)[^/\s@]+(@)",
            "${1}[REDACTED]$2",
        ),
    ]
    .into_iter()
    .map(|(pattern, replacement)| (Regex::new(pattern).unwrap(), replacement))
    .collect()
});

/// A value named as a credential, and what follows its `:` or `=`: `OPENAI_API_KEY=`,
/// `"password":` and the like. A quoted value goes whole, spaces and all, up to its closing
/// quote on the same line, or to the end of the line when it is never closed; a bracketed
/// one, an already blanked `[REDACTED]` for one, up to its bracket; a bare one up to its
/// first space or delimiter.
static NAMED_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?im)((?:^|[^A-Za-z0-9])(?:api[_-]?key|key|access[_-]?key|secret[_-]?key|private[_-]?key|client[_-]?secret|access[_-]?token|refresh[_-]?token|auth[_-]?token|auth[_-]?key|token|secret|password|passwd|authorization)\b["']?[ \t]*[:=][ \t]*)(?:"[^"\n]*"|'[^'\n]*'|\[[^\]\n]*\]|["'][^\n]*|[^\s"',;}\]]+)"#,
    )
    .unwrap()
});

/// `text` with credentials blanked: bearer and basic credentials, the keys of the
/// well-known services by their prefixes, values named `api_key`, `token`, `password`
/// and the like, passwords inside URLs and the body of a private key block. Only the
/// secret goes; the line count and every other byte stay as they were.
pub(crate) fn redact_output(text: &str) -> String {
    let mut text = PRIVATE_KEY.replace_all(text, blank_key).into_owned();
    for (pattern, replacement) in SECRETS.iter() {
        if pattern.is_match(&text) {
            text = pattern.replace_all(&text, *replacement).into_owned();
        }
    }
    // Last, so that what the patterns above took whole, the token after `Authorization:
    // Bearer` for one, is not cut down to its first word with the rest left in place.
    if NAMED_SECRET.is_match(&text) {
        text = NAMED_SECRET.replace_all(&text, blank_named).into_owned();
    }
    text
}

/// A named credential with its value blanked; a value that was quoted keeps its quotes.
fn blank_named(caps: &regex::Captures<'_>) -> String {
    let whole = caps.get(0).unwrap();
    let text = whole.as_str();
    let value = &text[caps.get(1).unwrap().len()..];
    // `Authorization: Bearer` names a scheme, not a credential: the token after it was
    // taken whole by an earlier pattern, and the scheme stays to say what went there.
    if ["bearer", "basic", "token"].iter().any(|scheme| value.eq_ignore_ascii_case(scheme)) {
        return text.to_owned();
    }
    let quote = value.chars().next().filter(|c| *c == '"' || *c == '\'');
    match quote.filter(|c| value.len() > 1 && value.ends_with(*c)) {
        Some(quote) => format!("{}{quote}{REDACTED}{quote}", &text[..whole.len() - value.len()]),
        None => format!("{}{REDACTED}", &text[..whole.len() - value.len()]),
    }
}

/// A private key block with every line of its body blanked, line for line.
fn blank_key(caps: &regex::Captures<'_>) -> String {
    let whole = caps.get(0).unwrap();
    let text = whole.as_str();
    let body = caps
        .name("body")
        .or_else(|| caps.name("rest"))
        .map_or(0..0, |found| {
            found.start() - whole.start()..found.end() - whole.start()
        });
    let blanked = text[body.clone()]
        .split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line
            } else {
                REDACTED
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{}{blanked}{}", &text[..body.start], &text[body.end..])
}

/// `true` for an id that is one plain name below a directory: `[a-zA-Z0-9_-]{1,64}`.
fn safe_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Store {
    /// What the model sees of a tool result: the result itself while it fits a turn,
    /// otherwise a summary of a redacted copy kept below the store directory as
    /// `tool-outputs/<session>/out-N.log`, ending in one JSON line that names the copy:
    /// `{"spilled":true,"output_id":"out-1","total_bytes":..,"total_lines":..,"anchor_lines":[..],"hint":".."}`.
    /// A directory that is not private, or anything else that keeps the copy from being
    /// written, loses the copy and not the summary: the line then reads
    /// `"spilled":false,"spill_unavailable":true` and names no copy.
    pub fn summarize_output(&self, session: &str, text: &str) -> String {
        self.summarize_capture(session, text, None)
    }

    pub(crate) fn summarize_capture(
        &self,
        session: &str,
        text: &str,
        totals: Option<(u64, u64)>,
    ) -> String {
        summarize(self, session, text, totals)
    }

    /// One page of a spilled result of `session`, in answer to `args`
    /// (`{"output_id":"out-1","offset_line":1,"limit_lines":80}`): `L<N>: <text>` for
    /// lines `offset_line` on, at most `limit_lines` (default 80; anything above 200 is
    /// clamped to 200 and the footer says so) and 16 KiB, ending in a bracketed line that
    /// says whether more lines follow. A line that alone exceeds the page is cut and the
    /// footer names `offset_byte` to continue within it; a later line that does not fit is
    /// deferred whole to the next page. Only the session's own copy
    /// is read, and only when every directory on the way is private and the file is a
    /// private single-link regular one.
    pub fn read_tool_output(&self, session: &str, args: &str) -> Result<String> {
        read(self, session, args)
    }
}

/// The `tool-outputs` directory below the store directory, created on request; one that
/// is not private to the current user is refused, never fixed.
fn outputs_dir(parent: &Dir, create: bool) -> Result<Dir> {
    #[cfg(unix)]
    {
        crate::platform::strict_private_dir(parent, ROOT, create)
    }
    #[cfg(windows)]
    {
        if create {
            parent.child_or_create(ROOT)
        } else {
            parent.child(ROOT)
        }
    }
}

/// The directory of one session's outputs below `root`, on the same terms.
fn session_dir(root: &Dir, session: &str, create: bool) -> Result<Dir> {
    #[cfg(unix)]
    {
        crate::platform::strict_private_dir(root, session, create)
    }
    #[cfg(windows)]
    {
        if create {
            root.child_or_create(session)
        } else {
            root.child(session)
        }
    }
}

fn check_spill(file: &std::fs::File, id: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o600 {
            return Err(format!("{TOOL}: output {id} is not a private file").into());
        }
    }
    if file.metadata()?.len() > SPILL_BYTES as u64 {
        return Err("output exceeds size limit".into());
    }

    Ok(())
}

// Copy only the immutable, completed spills referenced by the committed
// snapshot. A concurrently running turn may have unrelated, partial files.
pub(super) fn fork_spills(parent: &Dir, original: &str, fork: &str, ids: &BTreeSet<String>) -> Result<()> {
    if ids.is_empty() { return Ok(()); }
    if !safe_id(original) || !safe_id(fork) { return Err("invalid spill session".into()); }
    let root = outputs_dir(parent, false)?;
    let source = session_dir(&root, original, false)?;
    let dest = session_dir(&root, fork, true)?;
    for id in ids {
        if !id.strip_prefix("out-").is_some_and(|s| s.parse::<u64>().is_ok()) {
            return Err("invalid spill identifier".into());
        }
        let name = format!("{id}.log");
        let (file, _) = source.open_file(&name)?.ok_or("missing fork output")?;
        check_spill(&file, id)?;
        let len = file.metadata()?.len();
        let mut input = std::io::Read::take(file, SPILL_BYTES as u64 + 1);
        dest.stage_with(super::private(), |output| {
            let copied = std::io::copy(&mut input, output)?;
            if copied != len || copied > SPILL_BYTES as u64 { return Err("fork output changed".into()); }
            Ok(())
        })?.publish(name.as_ref(), false)?;
    }
    Ok(())
}

/// The summary of `text`; see [`Store::summarize_output`].
fn summarize(store: &Store, session: &str, text: &str, totals: Option<(u64, u64)>) -> String {
    if text.len() <= KEEP_BYTES && text.lines().count() <= KEEP_LINES {
        return redact_output(text);
    }
    let captured_lines = text.lines().count() as u64;
    let (total_bytes, total_lines) = totals.unwrap_or((text.len() as u64, captured_lines));
    let clean = redact_output(text);
    let (kept, truncated) = cut(&clean);
    // Only real source is spilled: a truncation note written into the file would be
    // served back by `read_tool_output` as if it were a retrievable line of the output.
    let content = kept;
    let stored_lines = content.lines().count() as u64;
    let mut summary = Summary::new(captured_lines);
    for (index, line) in clean.lines().enumerate() {
        summary.push(index as u64 + 1, line);
    }
    let (output_id, reason) = match spill(store, session, content) {
        Ok(id) => (Some(id), None),
        Err(error) => {
            crate::log::warn(
                "tool_output_spill_refused",
                json!({ "error": error.to_string() }),
            );
            (None, Some(error.to_string()))
        }
    };
    let anchors: Vec<u64> = summary.anchors.iter().map(|(number, _)| *number).collect();
    // A truncated copy holds fewer lines than the output had: the summary must only
    // point at lines the model can actually page back.
    let anchors: Vec<u64> = if truncated || totals.is_some() {
        anchors.into_iter().filter(|&n| n <= stored_lines).collect()
    } else {
        anchors
    };
    let mut footer = json!({
        "spilled":output_id.is_some(), "total_bytes":total_bytes,
        "total_lines":total_lines, "anchor_lines":anchors,
    });
    if truncated || totals.is_some() {
        footer["truncated"] = json!(true);
        footer["stored_bytes"] = json!(content.len());
        footer["stored_lines"] = json!(stored_lines);
    }
    if let Some(id) = output_id {
        let from = anchors.first().copied().unwrap_or(1);
        footer["output_id"] = json!(id);
        footer["hint"] = json!(format!(
            "Use read_tool_output(output_id=\"{id}\", offset_line={from}, limit_lines={PAGE_DEFAULT}) to inspect lines (up to {PAGE_LINES} lines / {} KiB per call; larger limit_lines are clamped).",
            PAGE_BYTES / 1024
        ));
    } else {
        footer["spill_unavailable"] = json!(true);
        footer["reason"] = json!(
            reason
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>()
        );
        footer["hint"] = json!(
            "The full output could not be stored; re-run the tool with a narrower range to see other lines."
        );
    }
    let mut out = String::new();
    for (number, line) in &summary.head {
        let _ = writeln!(out, "L{number}: {line}");
    }
    if !summary.anchors.is_empty() {
        let _ = writeln!(
            out,
            "--- error lines ({} of {}) ---",
            summary.anchors.len(),
            summary.matched
        );
        for (number, line) in &summary.anchors {
            let _ = writeln!(out, "L{number}: {line}");
        }
    }
    let gap = match (summary.head.last(), summary.tail.first()) {
        (Some((last, _)), Some((next, _))) => *next > last + 1,
        _ => false,
    };
    if gap {
        let _ = writeln!(out, "--- last {EDGE_LINES} lines ---");
    }
    for (number, line) in &summary.tail {
        let _ = writeln!(out, "L{number}: {line}");
    }
    let _ = writeln!(out, "{footer}");
    out
}

/// `text` up to [`SPILL_BYTES`], ending at a line end when there is one near the cap,
/// and whether anything was cut.
fn cut(text: &str) -> (&str, bool) {
    if text.len() <= SPILL_BYTES {
        return (text, false);
    }
    let mut end = text.floor_char_boundary(SPILL_BYTES - 96);
    if let Some(newline) = text[..end].rfind('\n')
        && end - newline <= 64 * 1024
    {
        end = newline + 1;
    }
    (&text[..end], true)
}

/// Writes `content` as the next `out-N.log` of `session`: the two directories created
/// private to the user or checked to be so, the file created exclusively and never
/// through a link. The id of the new file, or why none could be written.
fn spill(store: &Store, session: &str, content: &str) -> Result<String> {
    if !safe_id(session) {
        return Err("session id is not a plain name".into());
    }
    let root = outputs_dir(&store.dirfd, true)?;
    let dir = session_dir(&root, session, true)?;
    let (id, mut file) = create(&dir, next_id(&dir)?)?;
    if let Err(error) = file
        .write_all(content.as_bytes())
        .and_then(|_| file.sync_data())
    {
        drop(file);
        let _ = dir.remove(format!("{id}.log"));
        return Err(error.into());
    }
    Ok(id)
}

/// One more than the number of every `out-N.log` already there, so ids only grow.
fn next_id(dir: &Dir) -> Result<u64> {
    let mut next = 1;
    for name in dir.entry_names()? {
        let name = name.to_string_lossy();
        if let Some(number) = name
            .strip_prefix("out-")
            .and_then(|rest| rest.strip_suffix(".log"))
            && let Ok(number) = number.parse::<u64>()
        {
            next = next.max(number.saturating_add(1));
        }
    }
    Ok(next)
}

/// `out-N.log` created exclusively below `dir` from `first` on: a name another writer
/// took meanwhile is skipped, a name of anything else is never written through.
fn create(dir: &Dir, first: u64) -> Result<(String, std::fs::File)> {
    for number in first..first.saturating_add(64) {
        let id = format!("out-{number}");
        match dir.create_exclusive(format!("{id}.log")) {
            Ok(file) => return Ok((id, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
    }
    Err("too many outputs written at once".into())
}

/// The head and the tail of a result and, between them, the first distinct lines that
/// name a failure. Every line is cut to [`SUMMARY_LINE_BYTES`].
struct Summary {
    total: u64,
    head: Vec<(u64, String)>,
    anchors: Vec<(u64, String)>,
    /// Every line between head and tail that matched, repeated ones included.
    matched: u64,
    seen: BTreeSet<String>,
    tail: Vec<(u64, String)>,
}

impl Summary {
    fn new(total: u64) -> Self {
        Self {
            total,
            head: Vec::new(),
            anchors: Vec::new(),
            matched: 0,
            seen: BTreeSet::new(),
            tail: Vec::new(),
        }
    }

    /// Sorts line `number` of the output into the summary.
    fn push(&mut self, number: u64, line: &str) {
        if number <= EDGE_LINES {
            self.head.push((number, clip(line)));
        } else if number + EDGE_LINES > self.total {
            self.tail.push((number, clip(line)));
        } else if ANCHOR.is_match(line) {
            self.matched += 1;
            let text = clip(line);
            let distinct = text
                .split_once(": ")
                .filter(|(prefix, _)| {
                    prefix
                        .rsplit(':')
                        .next()
                        .is_some_and(|number| number.parse::<u64>().is_ok())
                })
                .map_or(text.as_str(), |(_, body)| body);
            if self.anchors.len() < ANCHOR_LINES && self.seen.insert(distinct.to_owned()) {
                self.anchors.push((number, text));
            }
        }
    }
}

/// `line` cut to `max` bytes on a character boundary, with `…` when something was cut.
fn clip(line: &str) -> String {
    let end = line.floor_char_boundary(SUMMARY_LINE_BYTES);
    match end == line.len() {
        true => line.to_owned(),
        false => format!("{}…", &line[..end]),
    }
}

/// A page of a spilled output; see [`Store::read_tool_output`].
fn read(store: &Store, session: &str, args: &str) -> Result<String> {
    let args: Value = serde_json::from_str(args)?;
    read_value(store, session, &args)
}

fn read_value(store: &Store, session: &str, args: &Value) -> Result<String> {
    let object = args.as_object().ok_or("arguments must be an object")?;
    for key in object.keys() {
        if !matches!(key.as_str(), "output_id" | "offset_line" | "limit_lines" | "offset_byte") {
            // The name is text the model produced; only a plain identifier is echoed back.
            let plain =
                key.len() <= 32 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            let shown = if plain {
                format!(" {key}")
            } else {
                String::new()
            };
            return Err(format!("{TOOL}: unknown argument{shown}").into());
        }
    }
    let id = object
        .get("output_id")
        .and_then(Value::as_str)
        .ok_or(format!("{TOOL}: output_id must be a string"))?;
    if !safe_id(id) {
        return Err(format!("{TOOL}: output_id must match [a-zA-Z0-9_-]{{1,64}}").into());
    }
    // Only an absent key takes the default: an explicit `null` is a wrong type, not
    // an omission, and is refused like any other non-integer value.
    let number = |key: &str, default: u64, valid: fn(u64) -> bool, expect: &str| -> Result<u64> {
        match object.get(key) {
            None => Ok(default),
            Some(value) => value
                .as_u64()
                .filter(|number| valid(*number))
                .ok_or_else(|| format!("{TOOL}: {key} must be {expect}"))
                .map_err(Into::into),
        }
    };
    let offset = number("offset_line", 1, |n| n >= 1, "a positive integer")?;
    // Any positive count is taken; one above the page cap is clamped and the footer says
    // so, so a validator that lets 500 through never meets a hard error here.
    let requested = number("limit_lines", PAGE_DEFAULT, |n| n >= 1, "a positive integer")?;
    let limit = requested.min(PAGE_LINES);
    let clamped = requested > PAGE_LINES;
    let offset_byte = number("offset_byte", 0, |_| true, "a non-negative integer")?;
    let absent = || format!("{TOOL}: output {id} does not exist");
    if !safe_id(session) {
        return Err(absent().into());
    }
    // Every directory on the way has to be private to the current user, and the file a
    // private single-link regular one reached without a link: anything else is refused.
    let dir = outputs_dir(&store.dirfd, false)
        .and_then(|root| session_dir(&root, session, false))
        .map_err(|error: Box<dyn std::error::Error + Send + Sync>| {
            match refusal(error.as_ref()) {
                Some(Refusal::Missing) => absent(),
                _ => format!("{TOOL}: cannot read output {id}: {error}"),
            }
        })?;
    let Some((file, _mode)) = dir
        .open_file(format!("{id}.log"))
        .map_err(|error| format!("{TOOL}: cannot read output {id}: {error}"))?
    else {
        return Err(absent().into());
    };
    check_spill(&file, id)?;
    let mut reader = BufReader::new(std::io::Read::take(file, SPILL_BYTES as u64));
    let mut out = String::new();
    let mut line = Vec::new();
    let (mut total, mut shown, mut first, mut last) = (0u64, 0u64, 0u64, 0u64);
    // The first line a following page has to start at, the line this page cut and where
    // within it (a byte offset into the line).
    let (mut next, mut cut_line) = (None, None);
    let mut cut_end = 0usize;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        total += 1;
        if next.is_some() || total < offset {
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\r', '\n']);
        // A line that already carries this number (a whole-file read is numbered `N: `)
        // is shown as it is; it would otherwise read `L12: 12: ...`.
        let prefix = if text.starts_with(&format!("{total}: ")) { String::new() } else { format!("L{total}: ") };
        let room = PAGE_BYTES.saturating_sub(FOOTER_BYTES + out.len() + prefix.len() + 1);
        // A page that starts inside a line continues from that byte.
        let start = if total == offset && offset_byte > 0 {
            if offset_byte as usize >= text.len() {
                return Err(format!(
                    "{TOOL}: offset_byte {offset_byte} is past the end of line {offset}"
                )
                .into());
            }
            text.floor_char_boundary(offset_byte as usize)
        } else {
            0
        };
        let text = &text[start..];
        if text.len() <= room && shown < limit {
            out.push_str(&prefix);
            out.push_str(text);
            out.push('\n');
        } else if shown == 0 && room >= LINE_FLOOR {
            // Only the first line of a page is ever cut: a later one that does not fit
            // is deferred whole to the next page. The marker counts the bytes left on
            // the line exactly; a marker one digit wider than estimated still fits.
            let mut end = text.floor_char_boundary(room);
            let mut more;
            loop {
                more = format!("… [+{} more bytes in this line]", text.len() - end);
                let fitted = text.floor_char_boundary(room.saturating_sub(more.len()));
                if fitted >= end {
                    end = fitted;
                    break;
                }
                end = fitted;
            }
            out.push_str(&prefix);
            out.push_str(&text[..end]);
            out.push_str(&more);
            out.push('\n');
            cut_line = Some(total);
            cut_end = start + end;
            // Bytes of this line still unread: the cursor continues inside it.
            next = if start + text.len() > cut_end { Some(total) } else { Some(total + 1) };
        } else {
            next = Some(total);
            continue;
        }
        if shown == 0 {
            first = total;
        }
        last = total;
        shown += 1;
        if shown == limit {
            next.get_or_insert(total + 1);
        }
    }
    let clamp = match clamped {
        true => format!("limit_lines clamped from {requested} to {PAGE_LINES}; "),
        false => String::new(),
    };
    let footer = match shown == 0 {
        // A clamp is reported even when nothing was shown, so the model learns the
        // cap before it retries with the same oversized request.
        true => format!("[{clamp}no line {offset}: the output has {total} lines]"),
        false => {
            let rest = match next {
                // A line cut at the page limit continues inside it; a line cut at its
                // very end may be the last one, so nothing follows.
                Some(next) if cut_line == Some(next) && next <= total => {
                    format!("continue with offset_line={next}, offset_byte={cut_end}")
                }
                Some(next) if next <= total => format!("continue with offset_line={next}"),
                _ => "end of output".to_owned(),
            };
            let cut = match cut_line {
                Some(cut) => format!("line {cut} is cut at the page limit; "),
                None => String::new(),
            };
            format!("[{cut}{clamp}lines {first}-{last} of {total}; {rest}]")
        }
    };
    let _ = writeln!(out, "{footer}");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use super::{PAGE_BYTES, PAGE_DEFAULT, PAGE_LINES, SPILL_BYTES, redact_output};

    #[test]
    fn a_quoted_credential_is_blanked_whole_and_redaction_stays_idempotent() {
        for (raw, clean) in [
            // The value runs past its first space: all of it goes, quotes and all.
            (r#"password="alpha beta gamma""#, r#"password="[REDACTED]""#),
            ("password='alpha beta gamma'", "password='[REDACTED]'"),
            (r#"{"password": "alpha beta gamma", "user": "me"}"#, r#"{"password": "[REDACTED]", "user": "me"}"#),
            (r#"api_key="sk-abcdefghijklmnopqrstuvwxyz0123""#, r#"api_key="[REDACTED]""#),
            // Never closed on its line: to the end of that line, and no further.
            ("password=\"alpha beta\nuser=me\n", "password=[REDACTED]\nuser=me\n"),
            // Bare values stop where they always did; what the earlier patterns took whole
            // is not cut down to its first word, and the scheme before it stays.
            ("password=alpha beta", "password=[REDACTED] beta"),
            ("Authorization: Bearer abc.def-123", "Authorization: Bearer [REDACTED]"),
            ("Authorization: Basic dXNlcjpwYXNz", "Authorization: Basic [REDACTED]"),
            ("token=eyJabcdefghijklmnop.abcdefgh.ijklmnop", "token=[REDACTED]"),
            ("user=me", "user=me"),
        ] {
            let redacted = redact_output(raw);
            assert_eq!(redacted, clean, "{raw}");
            assert_eq!(redacted.lines().count(), raw.lines().count(), "{raw}");
            assert_eq!(redact_output(&redacted), redacted, "{raw}: a second pass changes nothing");
        }
    }

    fn page(text: &str, args: &str) -> String {
        page_with(text, args, None)
    }

    /// A page of `text` after a summary that claims `totals` (bytes, lines), as a
    /// capture of a shell command larger than the spill would.
    fn page_with(text: &str, args: &str, totals: Option<(u64, u64)>) -> String {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lyon-outputs-pages-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let store = super::Store::open(&dir.join("store.db")).unwrap();
        let summary = match totals {
            Some(totals) => store.summarize_capture("s", text, Some(totals)),
            None => store.summarize_output("s", text),
        };
        let meta: Value = serde_json::from_str(summary.lines().last().unwrap()).unwrap();
        let mut args: Value = serde_json::from_str(args).unwrap();
        args["output_id"] = meta["output_id"].clone();
        let page = store.read_tool_output("s", &args.to_string()).unwrap();
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
        page
    }

    fn footer(page: &str) -> &str {
        page.lines().last().unwrap()
    }

    #[test]
    fn tri30_a_cut_last_line_ends_the_output_with_and_without_a_final_newline() {
        // The rest of the cut line is no longer lost: the cursor continues inside it.
        for text in ["a".repeat(25000), format!("{}\n", "a".repeat(25000))] {
            let page = page(&text, r#"{"output_id":"out-1"}"#);
            assert!(page.starts_with("L1: aaaa"), "{page}");
            assert!(page.contains("[+"), "{page}");
            assert_eq!(
                footer(&page),
                "[line 1 is cut at the page limit; lines 1-1 of 1; continue with offset_line=1, offset_byte=16088]",
                "{page}"
            );
        }
    }

    #[test]
    fn tri30_a_cut_line_before_a_trailing_empty_line_still_points_at_the_next_one() {
        let first_page = page(&format!("{}\n\n", "a".repeat(25000)), r#"{"output_id":"out-1"}"#);
        assert_eq!(
            footer(&first_page),
            "[line 1 is cut at the page limit; lines 1-1 of 2; continue with offset_line=1, offset_byte=16088]",
            "{first_page}"
        );
        // The rest of line 1, then the empty line: nothing of the output is unreachable.
        let rest = page(
            &format!("{}\n\n", "a".repeat(25000)),
            r#"{"output_id":"out-1","offset_line":1,"offset_byte":16088}"#,
        );
        assert!(rest.starts_with("L1: aaaa"), "{rest}");
        assert_eq!(rest.lines().count(), 3, "the rest of line 1 and the empty line: {rest}");
        assert!(footer(&rest).ends_with("end of output]"), "{rest}");
        let empty = page(&format!("{}\n\n", "a".repeat(25000)), r#"{"output_id":"out-1","offset_line":2}"#);
        assert!(empty.starts_with("L2: \n"), "{empty}");
        assert!(footer(&empty).ends_with("end of output]"), "{empty}");
    }

    fn read_raw(text: &str, args: &str) -> Result<String, String> {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lyon-outputs-raw-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let store = super::Store::open(&dir.join("store.db")).unwrap();
        store.summarize_output("s", text);
        let out = store.read_tool_output("s", args).map_err(|e| format!("{e}"));
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    /// Pages through a spilled output following the footer cursor, and returns every
    /// page in order; the walk must end with `end of output` within `max` pages.
    fn walk(text: &str, args: &str, max: usize) -> Vec<String> {
        let mut pages = Vec::new();
        let mut next = args.to_owned();
        while pages.len() < max {
            let current = read_raw(text, &next).unwrap();
            assert!(
                current.len() <= PAGE_BYTES,
                "page {} is {} bytes: {:?}",
                pages.len(),
                current.len(),
                current.lines().last()
            );
            let last = current.lines().last().unwrap().to_owned();
            let ended = last.ends_with("end of output]");
            pages.push(current);
            if ended {
                return pages;
            }
            let (line, byte) = cursor(&last);
            next = json!({"output_id":"out-1","offset_line":line,"limit_lines":200,"offset_byte":byte})
                .to_string();
        }
        panic!("walk did not end within {max} pages");
    }

    /// The `offset_line` and `offset_byte` a `continue with ...` footer names.
    fn cursor(footer: &str) -> (u64, u64) {
        let rest = footer.split("continue with ").nth(1).expect(footer);
        let line = rest
            .split("offset_line=")
            .nth(1)
            .and_then(|s| s.split([',', ']']).next())
            .unwrap()
            .parse()
            .unwrap();
        let byte = rest
            .split("offset_byte=")
            .nth(1)
            .map(|s| s.trim_end_matches(']').parse().unwrap())
            .unwrap_or(0);
        (line, byte)
    }

    #[test]
    fn r64_limit_lines_is_clamped_never_rejected() {
        let text = (1..=450).map(|n| format!("row {n}\n")).collect::<String>();
        for requested in [1, 80, 200, 201, 500, 10000] {
            let page = read_raw(&text, &json!({"output_id":"out-1","limit_lines":requested}).to_string()).unwrap();
            let shown = page.lines().count() - 1;
            assert_eq!(shown as u64, requested.min(PAGE_LINES), "limit {requested}: {page}");
            assert!(page.len() <= PAGE_BYTES, "limit {requested}");
            let footer = footer(&page);
            assert!(footer.contains(&format!("lines 1-{} of 450; ", requested.min(PAGE_LINES))), "{footer}");
            if requested > PAGE_LINES {
                assert!(
                    footer.contains(&format!("limit_lines clamped from {requested} to {PAGE_LINES}; ")),
                    "{footer}"
                );
            } else {
                assert!(!footer.contains("clamped"), "{footer}");
            }
        }
        // Only an omitted key falls back to the default; an explicit null is refused.
        let page = read_raw(&text, r#"{"output_id":"out-1"}"#).unwrap();
        assert_eq!(page.lines().count() - 1, PAGE_DEFAULT as usize);
        for args in [
            json!({"output_id":"out-1","limit_lines":null}),
            json!({"output_id":"out-1","offset_line":null}),
            json!({"output_id":"out-1","offset_byte":null}),
        ] {
            let error = read_raw(&text, &args.to_string()).err().unwrap_or_else(|| panic!("{}", args.to_string()));
            assert!(error.to_string().starts_with("read_tool_output: "), "{error}");
        }
        // A clamp is reported even past the end, where nothing is shown.
        let past = read_raw(&text, &json!({"output_id":"out-1","offset_line":1000,"limit_lines":500}).to_string()).unwrap();
        let foot = footer(&past);
        assert!(foot.starts_with("[limit_lines clamped from 500 to 200; no line 1000: the output has 450 lines]"), "{foot}");
        let pages = walk(&text, r#"{"output_id":"out-1","limit_lines":10000}"#, 3);
        assert_eq!(pages.len(), 3, "450 lines over pages of 200");
        assert_eq!(pages[0].lines().count() - 1, 200);
        assert!(pages[0].lines().last().unwrap().contains("clamped from 10000"));
    }

    #[test]
    fn r64_invalid_arguments_are_still_rejected() {
        // A genuinely spilled output: every case below must fail on its argument alone,
        // never because `out-1` does not exist. A valid read proves the fixture first.
        let text = (1..=401).map(|n| format!("row {n}\n")).collect::<String>();
        let control = read_raw(&text, r#"{"output_id":"out-1","limit_lines":5}"#).unwrap();
        assert!(control.contains("L1: row 1"), "{control}");
        for (args, key) in [
            (json!({"output_id":"out-1","limit_lines":0}), "limit_lines"),
            (json!({"output_id":"out-1","limit_lines":-1}), "limit_lines"),
            (json!({"output_id":"out-1","limit_lines":1.5}), "limit_lines"),
            (json!({"output_id":"out-1","limit_lines":"80"}), "limit_lines"),
            (json!({"output_id":"out-1","limit_lines":true}), "limit_lines"),
            (json!({"output_id":"out-1","limit_lines":null}), "limit_lines"),
            (json!({"output_id":"out-1","offset_line":0}), "offset_line"),
            (json!({"output_id":"out-1","offset_line":-3}), "offset_line"),
            (json!({"output_id":"out-1","offset_line":2.5}), "offset_line"),
            (json!({"output_id":"out-1","offset_line":null}), "offset_line"),
            (json!({"output_id":"out-1","offset_byte":-1}), "offset_byte"),
            (json!({"output_id":"out-1","offset_byte":1.5}), "offset_byte"),
            (json!({"output_id":"out-1","offset_byte":"9"}), "offset_byte"),
            (json!({"output_id":"out-1","offset_byte":null}), "offset_byte"),
        ] {
            let error = read_raw(&text, &args.to_string()).err().unwrap_or_else(|| panic!("{}", args.to_string()));
            assert!(
                error.starts_with("read_tool_output: ") && error.contains(&format!("{key} must be")),
                "{args}: {error}"
            );
        }
        for (args, what) in [
            (json!({"output_id":"../etc"}), "output_id must match"),
            (json!({"output_id":"a b"}), "output_id must match"),
            (json!({"output_id":""}), "output_id must match"),
            (json!({"output_id":7}), "output_id must be a string"),
            (json!({"output_id":"out-1/../../x"}), "output_id must match"),
            (json!({"output_id":"out-1","extra":1}), "unknown argument extra"),
        ] {
            let error = read_raw(&text, &args.to_string()).err().unwrap_or_else(|| panic!("{}", args.to_string()));
            assert!(error.starts_with("read_tool_output: ") && error.contains(what), "{args}: {error}");
        }
        // Well-formed but absent: still an explicit error, and a different one.
        let absent = read_raw(&text, r#"{"output_id":"out-9"}"#).err().unwrap();
        assert!(!absent.contains("must be"), "{absent}");
    }

    #[test]
    fn r64_a_later_long_line_is_deferred_whole_not_cut() {
        // Line 2 alone is over the page: page one shows line 1 and defers it whole.
        let text = format!("short\n{}\nlast\n", "b".repeat(30000));
        let first = read_raw(&text, r#"{"output_id":"out-1"}"#).unwrap();
        assert_eq!(first.lines().next(), Some("L1: short"), "{first}");
        assert_eq!(first.lines().count(), 2, "{first}");
        assert_eq!(footer(&first), "[lines 1-1 of 3; continue with offset_line=2]");
        let pages = walk(&text, r#"{"output_id":"out-1"}"#, 5);
        assert_eq!(pages.len(), 3, "line 2 takes two pages; its tail and line 3 share the second");
        assert!(pages[1].starts_with("L2: bbbb") && pages[1].lines().count() == 2, "{}", pages[1]);
        assert!(pages[1].lines().last().unwrap().contains("offset_line=2, offset_byte="), "{}", pages[1]);
        assert!(pages[2].starts_with("L2: bbbb") && pages[2].contains("\nL3: last\n"), "{}", pages[2]);
    }

    #[test]
    fn r64_a_byte_boundary_defers_a_line_that_does_not_fit() {
        // 300-byte lines: the 54th does not fit beside the 53 before it in 16 KiB.
        let text = (1..=120).map(|n| format!("{n:06} {}\n", "c".repeat(290))).collect::<String>();
        let first = read_raw(&text, r#"{"output_id":"out-1","limit_lines":200}"#).unwrap();
        let shown = first.lines().count() - 1;
        assert!(shown > 40 && shown < 60, "shown {shown}");
        assert!(first.lines().all(|l| l.len() < 320), "no line is cut");
        assert!(first.len() <= PAGE_BYTES);
        assert_eq!(
            footer(&first),
            format!("[lines 1-{shown} of 120; continue with offset_line={}]", shown + 1)
        );
        assert!(cursor(footer(&first)).1 == 0, "a whole line continues at byte 0");
    }

    #[test]
    fn r64_a_40kib_line_is_recovered_in_full_across_pages() {
        // Multi-byte characters keep the slicing honest about char boundaries.
        let mut text = String::new();
        while text.len() < 40 * 1024 {
            text.push_str("λ-lines-界-");
        }
        assert!(text.len() >= 40 * 1024 && !text.contains('\n'));
        let pages = walk(&text, r#"{"output_id":"out-1"}"#, 6);
        assert_eq!(pages.len(), 3, "40 KiB over pages of about 16 KiB");
        // Every page after the first starts at the byte the previous footer named, and
        // the marker counts exactly the bytes of the line left after the cut.
        let mut rest = text.as_str();
        let mut consumed = 0usize;
        for (index, page) in pages.iter().enumerate() {
            let last = page.lines().last().unwrap();
            let body = &page[..page.len() - last.len() - 1];
            let chunk = body.strip_prefix("L1: ").unwrap().strip_suffix('\n').unwrap();
            if index + 1 < pages.len() {
                let marker = chunk.rfind("… [+").expect("a cut page carries its marker");
                let claimed: usize = chunk[marker + "… [+".len()..chunk.len() - 1]
                    .trim_end_matches(" more bytes in this line")
                    .parse()
                    .unwrap();
                let shown = &chunk[..marker];
                assert_eq!(claimed, rest.len() - shown.len(), "page {index}: {last}");
                // The cursor is an absolute byte offset into the line.
                let (line, byte) = cursor(last);
                assert_eq!((line, byte as usize), (1, consumed + shown.len()), "{last}");
                assert!(rest.starts_with(shown), "page {index}");
                rest = &rest[shown.len()..];
                consumed += shown.len();
            } else {
                assert!(last.ends_with("end of output]"), "{last}");
                assert_eq!(rest, chunk, "the final page finishes the line exactly");
                rest = "";
            }
        }
        assert!(rest.is_empty());
        // Reading from the exact end of the cut line is an explicit error, not a silent page.
        let error = read_raw(&text, &json!({"output_id":"out-1","offset_byte":text.len()}).to_string()).unwrap_err();
        assert!(error.to_string().contains("past the end of line 1"), "{error}");
    }

    #[test]
    fn r64_truncated_spill_anchors_never_exceed_stored_lines() {
        // Claims 4 MiB + a line of output but stores a cut copy, with failure lines
        // scattered well beyond what the copy keeps: none may be advertised.
        let mut text = String::new();
        while text.len() < SPILL_BYTES + 4096 {
            text.push_str("filler line\n");
        }
        for n in 1..=30 {
            text.push_str(&format!("error: beyond {n}\n"));
        }
        {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!("lyon-outputs-trunc-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            std::fs::create_dir(&dir).unwrap();
            let store = super::Store::open(&dir.join("store.db")).unwrap();
            let summary = store.summarize_output("s", &text);
            let meta: Value = serde_json::from_str(summary.lines().last().unwrap()).unwrap();
            assert_eq!(meta["truncated"], true, "{meta}");
            let stored: u64 = meta["stored_lines"].as_u64().unwrap();
            assert!(meta["total_lines"].as_u64().unwrap() > stored, "{meta}");
            let anchors = meta["anchor_lines"].as_array().unwrap();
            assert!(anchors.iter().all(|a| a.as_u64().is_some_and(|n| n <= stored)), "{meta}");
            // The hint starts at a retrievable line too.
            let from = anchors.first().and_then(Value::as_u64).unwrap_or(1);
            assert!(from <= stored);
            assert!(meta["hint"].as_str().unwrap().contains(&format!("offset_line={from}")));
            assert!(meta["hint"].as_str().unwrap().contains("larger limit_lines are clamped"));
            // `stored_lines` counts only real source: the line after it is the synthetic
            // truncation marker, which must never be served as retrievable output.
            let id = meta["output_id"].as_str().unwrap();
            let last_page = store
                .read_tool_output("s", &json!({"output_id":id,"offset_line":stored}).to_string())
                .unwrap();
            assert!(last_page.contains(&format!("L{stored}: filler line")), "{last_page}");
            assert!(!last_page.contains("[output truncated"), "the marker is not a source line: {last_page}");
            let beyond = store
                .read_tool_output("s", &json!({"output_id":id,"offset_line":stored + 1}).to_string())
                .unwrap();
            assert!(beyond.contains(&format!("no line {}: the output has {stored} lines", stored + 1)), "{beyond}");
            drop(store);
            let _ = std::fs::remove_dir_all(&dir);
        };
    }
}
