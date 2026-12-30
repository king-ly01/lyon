use super::*;

pub(crate) const MAX_STEPS: usize = 128;

/// One final reply after the last authorized call. Request budgets remain independent.
pub(crate) fn turn_steps(max_tool_calls: usize) -> usize {
    if max_tool_calls >= DEFAULT_TOOL_CEILING {
        return DEFAULT_TOOL_CEILING + MAX_GUARD_REFUSALS + 2;
    }
    max_tool_calls.saturating_add(1).max(MAX_STEPS)
}

pub(crate) const MAX_TOOL_CALLS: usize = 256;

/// The one cap both sides use: a batch of `MAX_TOOL_CALLS` calls is allowed and one
/// more is refused, so a streamed call's index is `0..MAX_TOOL_CALLS`. The decoder
/// bounds indices with [`tool_call_index_in_cap`] and the executor bounds the batch
/// with [`tool_batch_in_cap`]; they agree on the exact boundary.
pub(crate) fn tool_call_index_in_cap(index: u64) -> bool { index < MAX_TOOL_CALLS as u64 }

pub(crate) fn tool_batch_in_cap(count: usize) -> bool { count <= MAX_TOOL_CALLS }

/// Default per-turn ceiling: a runaway backstop, not a working limit. Like Claude Code,
/// Codex and Gemini CLI, a turn runs until the model stops calling tools; only an explicit
/// `--max-tool-calls` (at most 2000) brings back the hard budget, reserve and read guard.
pub(crate) const DEFAULT_TOOL_CEILING: usize = 5000;

/// Identical successful batches (same calls, same results, no writes) before a hint, and
/// before the turn stops as stalled.
pub(crate) const STALL_HINT: usize = 12;

pub(crate) const STALL_STOP: usize = 18;

pub(crate) const ELASTIC_MAX: usize = 4 * MAX_TOOL_CALLS;

pub(crate) const ELASTIC_STEPS: usize = ELASTIC_MAX + MAX_GUARD_REFUSALS + 2;

pub(crate) const IDLE_BATCHES: usize = 8;

pub(crate) const MIN_PROGRESS: usize = MAX_TOOL_CALLS / 8;

pub(crate) const FRESH_CALLS: usize = 16;

#[derive(Default)]
pub(crate) struct TurnProgress {
    // Novelty spans the whole turn. Only the credit and its freshness reset on renewal.
    pub(crate) paths: HashSet<String>,
    pub(crate) states: HashSet<(String, String)>,
    pub(crate) edits: HashSet<(String, Option<[u8; 32]>)>,
    /// Named shell-test outcomes: a test whose verdict changed (pass → fail or the
    /// reverse) is new evidence; the same verdict again is a rerun and earns nothing.
    pub(crate) checks: HashSet<(String, bool)>,
    pub(crate) credit: usize,
    pub(crate) last: usize,
    pub(crate) recent: std::collections::VecDeque<Vec<String>>,
    pub(crate) idle: usize,
}

#[derive(Default)]
pub(crate) enum Observation {
    #[default]
    Other,
    Read(String, String),
    Checklist(String),
    /// A named test command with its verdict, so a failing run and a passing run of
    /// the same test are two distinct facts and a repeat of either is not.
    ShellTest(String, bool),
    Tasks { action: String, states: Vec<(String, String)>, output: String, wait: bool },
    Edit(Vec<ChangeDigest>),
}

/// The identity a read path scores under: an absolute path keeps its normalized
/// components (mapped to `@alias/rest` under a configured extra root); a relative
/// path is `./`-prefixed; `@alias/rest` keeps its alias prefix whether configured
/// or not, so two alias roots and the workspace-relative spelling stay distinct.
pub(crate) fn read_identity(raw: &str, aliases: &[(String, std::path::PathBuf)]) -> Option<String> {
    let path = std::path::Path::new(raw);
    if path.is_absolute() {
        let normalized = path.components().collect::<std::path::PathBuf>();
        for (alias, root) in aliases {
            if let Ok(rest) = normalized.strip_prefix(root) {
                let parts = Tools::parts(rest.to_str()?).ok()?;
                return Some(if parts.is_empty() { format!("@{alias}") } else { format!("@{alias}/{}", parts.join("/")) });
            }
        }
        return Some(normalized.to_string_lossy().into_owned());
    }
    let (prefix, rest) = match raw.strip_prefix('@') {
        Some(rest) => {
            let (alias, rest) = rest.split_once('/').unwrap_or((rest, "."));
            (format!("@{alias}/"), rest)
        }
        None => ("./".to_owned(), raw),
    };
    let parts = Tools::parts(rest).ok()?;
    if parts.is_empty() { return None; }
    Some(prefix + &parts.join("/"))
}

impl Observation {
    pub(crate) fn success(name: &str, call: &Call, output: &str, aliases: &[(String, std::path::PathBuf)]) -> Self {
        match name {
            "read_file" => {
                let raw = call.text("path").unwrap_or_default();
                // Tools::locate already authorized successful absolute reads under extra or skills roots.
                let Some(path) = read_identity(raw, aliases) else { return Self::Other };
                let layer = |name: &str| call.args["content_layers"].as_array()
                    .is_some_and(|layers| layers.iter().any(|v| v == name));
                // Mirror tools::multimodal::read and the text fallback, not the shared schema.
                let selection = match raw.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
                    "pdf" => {
                        let first = call.number("start_page").unwrap_or(1);
                        let image = layer("page_image");
                        let last = call.number("end_page").unwrap_or(if image { first } else { i32::MAX as u64 });
                        json!([first, last, image, !image || layer("page_text")])
                    }
                    "xlsx" => {
                        let cells = call.text("visible_cells").unwrap_or("A1:XFD1048576")
                            .replace('$', "").to_ascii_uppercase();
                        let (lo, hi) = cells.split_once(':').unwrap_or((&cells, &cells));
                        let cell = |s: &str| {
                            let i = s.find(|c: char| c.is_ascii_digit()).unwrap_or(s.len());
                            format!("{}{}", &s[..i], s[i..].trim_start_matches('0'))
                        };
                        json!([call.number("sheet_index"), cell(lo), cell(hi), layer("formulas")])
                    }
                    "mp3" | "wav" | "m4a" | "mp4" | "webm" => {
                        let frames = call.number("frames").unwrap_or_else(||
                            u64::from(layer("frames") || call.args["frames"] == true));
                        json!(frames)
                    }
                    "docx" | "pptx" | "ods" | "odt" | "odp" => Value::Null,
                    _ if crate::context::image_path(raw) => Value::Null,
                    // The output hash distinguishes an actual outline from numbered lines.
                    _ => json!([
                        call.number("start_line").unwrap_or(1),
                        call.number("end_line").unwrap_or(u64::MAX),
                    ]),
                };
                let query = short_prefix_hash(&json!([path, selection]).to_string());
                // The image summary embeds the raw path; aliases must hash to one key.
                // Only that leading path goes, so other output differences still count.
                let output = image_summary_path_normalized(raw, output);
                Self::Read(path, format!("read:{query}:{}", short_prefix_hash(output)))
            }
            "read_tasks" => Self::Checklist(format!("todo:{}", short_prefix_hash(output))),
            "manage_task" => {
                let Some(action @ ("list" | "status" | "subagents" | "wait")) = call.text("action") else { return Self::Other };
                let Ok(value) = serde_json::from_str::<Value>(output) else { return Self::Other };
                let rows = value["tasks"].as_array().or_else(|| value["subagents"].as_array())
                    .map_or(std::slice::from_ref(&value), Vec::as_slice);
                let mut states: Vec<_> = rows.iter().filter_map(|row| {
                    let id = row["task_id"].as_str().or_else(|| row["id"].as_str())?;
                    Some((id.to_owned(), row["status"].as_str()?.to_owned()))
                }).collect();
                states.sort_unstable();
                let output = value["output"].as_str().map(short_prefix_hash).unwrap_or_default();
                Self::Tasks { action: action.to_owned(), states, output, wait: action == "wait" }
            }
            _ => call.changes.as_ref().map_or(Self::Other, |changes| Self::Edit(changes.deltas.clone())),
        }
    }
}

// `Image <raw path> (<mime>, <dimensions>)`: only the leading raw path goes, so the
// alias `./a.png` and `a.png` hash to one key while other output differences still count.
pub(crate) fn image_summary_path_normalized<'a>(raw: &str, output: &'a str) -> &'a str {
    if !crate::context::image_path(raw) {
        return output;
    }
    match output.strip_prefix("Image ").and_then(|rest| rest.strip_prefix(raw)) {
        // ` (` is the summary separator; `a.png.bak` or trailing text is not this summary.
        Some(rest) if rest.starts_with(" (") => rest,
        Some(_) | None => output,
    }
}

impl TurnProgress {
    pub(crate) fn observe_free(&mut self, batch: Vec<Observation>, mut used: usize, investigation: bool, refusals: &[Option<String>], free: &[bool]) -> bool {
        let mut polls = Vec::new();
        let count = batch.len();
        for ((item, refusal), free) in batch.into_iter().zip(refusals).zip(free) {
            // A refused call and a free call both spend nothing: neither is progress.
            if refusal.is_some() || *free { continue; }
            used += 1;
            let novel = match item {
                Observation::Read(path, key) => {
                    polls.push(key);
                    self.paths.insert(path) && investigation
                }
                Observation::Checklist(key) => { polls.push(key); false }
                Observation::Tasks { action, states, output, wait } => {
                    if !wait || !states.iter().any(|(_, status)| status == "running") {
                        polls.push(format!("tasks:{action}:{states:?}:{output}"));
                    }
                    let before = self.states.len();
                    self.states.extend(states);
                    !wait && self.states.len() > before
                }
                Observation::Edit(versions) => {
                    use sha2::{Digest, Sha256};
                    let mut novel = false;
                    for change in versions {
                        // Returning to an observed state is not new work. Still
                        // record all paths of a patch even after one earns credit.
                        self.edits.insert((change.path.clone(), change.before));
                        let fresh = self.edits.insert((change.path, change.after));
                        let empty_create = change.before.is_none()
                            && change.after == Some(Sha256::digest([]).into());
                        novel |= fresh && !empty_create;
                    }
                    novel
                }
                Observation::ShellTest(name, passed) => {
                    // A verdict not yet seen for this test is new evidence (a failure
                    // most of all); the same verdict again is a rerun without credit
                    // and, like any repeated poll, counts toward the idle stop.
                    polls.push(format!("test:{name}:{passed}"));
                    self.checks.insert((name, passed))
                }
                Observation::Other => false,
            };
            if novel {
                // One credit per executed call, not per row returned by a list or patch.
                self.credit += 1;
                self.last = used;
            }
        }
        if polls.len() != count || polls.is_empty() {
            self.idle = 0;
            self.recent.clear();
        } else {
            polls.sort_unstable();
            // Detect short polling cycles without treating new queries as repetitions.
            self.idle = if self.recent.contains(&polls) { self.idle + 1 } else { 1 };
            if self.recent.len() == 4 { self.recent.pop_front(); }
            self.recent.push_back(polls);
        }
        self.idle >= IDLE_BATCHES
    }

    /// Every call in `batch` is charged (none free); the common case.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn observe(&mut self, batch: Vec<Observation>, used: usize, investigation: bool, refusals: &[Option<String>]) -> bool {
        let free = vec![false; batch.len()];
        self.observe_free(batch, used, investigation, refusals, &free)
    }

    pub(crate) fn renew(&mut self, used: usize, pending: usize, limit: &mut usize) -> bool {
        if *limit >= ELASTIC_MAX || used.saturating_add(pending) <= *limit
            || self.credit < MIN_PROGRESS || used.saturating_sub(self.last) >= FRESH_CALLS
        {
            return false;
        }
        *limit += MAX_TOOL_CALLS;
        self.credit = 0;
        self.last = 0;
        true
    }
}

pub(crate) const TOOL_BYTES: usize = 32 * 1024;

pub(crate) fn over_budget(history: &[Value], bytes: usize) -> bool {
    HistoryBudget::default().exceeded(history, bytes)
}

// The model window is append-only between compactions.
#[derive(Default)]
pub(crate) struct HistoryBudget {
    pub(crate) scanned: usize,
    pub(crate) units: usize,
}

impl HistoryBudget {
    pub(crate) fn exceeded(&mut self, history: &[Value], bytes: usize) -> bool {
        if bytes == 0 { return false; }
        if self.units >= bytes { return true; }
        for message in &history[self.scanned..] {
            if !self.charge(message, bytes) { return true; }
            self.scanned += 1;
        }
        false
    }

    pub(crate) fn charge(&mut self, message: &Value, bytes: usize) -> bool {
        let units = &mut self.units;
        let count_str = |text: &str, units: &mut usize| -> bool {
            for c in text.chars() {
                *units += if c.is_ascii() { 1 } else { 4 };
                if *units >= bytes {
                    return true;
                }
            }
            false
        };
        if let Some(obj) = message.as_object() {
            for (k, v) in obj {
                if matches!(
                    k.as_str(),
                    "lyon_thinking" | "lyon_thinking_ms" | "lyon_elapsed_ms" | "lyon_interruption" | "lyon_native" | "lyon_steering"
                ) {
                    continue;
                }
                if count_str(k, units) || count_str(&v.to_string(), units) {
                    return false;
                }
            }
        } else if count_str(&message.to_string(), units) {
            return false;
        }
        true
    }
}

pub(crate) fn units(history: &[Value]) -> usize {
    let mut budget = HistoryBudget::default();
    budget.exceeded(history, usize::MAX);
    budget.units
}

pub(crate) fn message_units(message: &Value) -> usize {
    units(std::slice::from_ref(message))
}

pub(crate) fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    const MARKER: &str = "\n…\n";
    if limit < MARKER.len() {
        return text[..text.floor_char_boundary(limit)].to_owned();
    }
    let half = (limit - MARKER.len()) / 2;
    let head = &text[..text.floor_char_boundary(half)];
    let tail = &text[text.ceil_char_boundary(text.len() - half)..];
    format!("{head}{MARKER}{tail}")
}

pub(crate) fn tool_content(name: &str, result: String) -> String {
    if result.len() <= TOOL_BYTES || matches!(name, "delegate" | "orchestrate") {
        return result;
    }
    if matches!(name, "shell" | "manage_task")
        && let Ok(mut value) = serde_json::from_str::<Value>(&result)
    {
        for field in ["stdout", "stderr", "output"] {
            if let Some(text) = value[field].as_str() {
                value[field] = json!(clip(text, TOOL_BYTES / 2));
            }
        }
        return value.to_string();
    }
    clip(&result, TOOL_BYTES)
}

pub(crate) const RUNNING: u8 = 0;

pub(crate) const CANCELLED: u8 = 1;

pub(crate) const SAVING: u8 = 2;

pub(crate) const ABORT_NOTE: &str = "工具执行后回合中止。";

pub(crate) const INTERRUPTED_TOOL: &str = "[interrupted] 进程中断，此工具调用未完成，请按需重新执行";

pub(crate) const GREP_PREVIEW: usize = 3;

pub(crate) const SHELL_PREVIEW: usize = 4;

/// What `ask_question` reports when the user cancelled or no display could ask.
pub(crate) const CANCELLED_QUESTION: &str = "user cancelled question";

pub(crate) const READ_TOOLS: [&str; 7] = [
    "read_tool_output",
    "read_file",
    "view_image",
    "list_dir",
    "find_files",
    "grep_search",
    "load_skill",
];

pub(crate) const WRITE_TOOLS: [&str; 4] = ["office_create", "write_file", "edit_file", "apply_patch"];

pub(crate) const BUDGET_REMIND_NOTE: &str = "[lyon guard] 已用掉一半以上工具调用额度。请聚焦用户要求的改动并为验证留出额度；证据或授权不足时说明阻塞。";

pub(crate) const LEDGER_LIMIT: usize = 1500;

/// One file the model has read during this turn, with the stamp it had when last read.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ReadEntry {
    pub(crate) count: usize,
    pub(crate) stamp: Option<(u64, u64)>,
    pub(crate) last_call: usize,
}

/// Files read during one turn: `path -> (reads, mtime+len at last read, call ordinal)`.
#[derive(Debug, Default)]
pub(crate) struct ReadLedger {
    pub(crate) reads: std::collections::BTreeMap<String, ReadEntry>,
    pub(crate) changed: std::collections::BTreeSet<String>,
}

impl ReadLedger {
    /// Records a read of `path`; `Some(note)` when the file is unchanged and read 3+ times.
    pub(crate) fn record_read(&mut self, path: &str, root: Option<&std::path::Path>, call: usize) -> Option<String> {
        let path = ledger_path(path);
        let stamp = root.and_then(|root| file_stamp(&root.join(&path)));
        let entry = self.reads.entry(path.clone()).or_default();
        if entry.stamp.is_some() && entry.stamp != stamp {
            // The file changed since the last read: its content is new again.
            entry.count = 0;
        }
        entry.count += 1;
        entry.last_call = call;
        entry.stamp = stamp;
        if stamp.is_some() && entry.count >= 3 && !self.changed.contains(&path) {
            Some(format!(
                "\n[lyon guard] 该文件已读 {} 次、内容未变，请复用已有内容，只补读缺失部分。",
                entry.count
            ))
        } else {
            None
        }
    }

    pub(crate) fn record_write(&mut self, path: &str) {
        self.changed.insert(ledger_path(path));
    }

    /// The file lists kept across compaction, capped at `limit` bytes.
    pub(crate) fn summary(&self, limit: usize) -> String {
        if self.reads.is_empty() && self.changed.is_empty() {
            return String::new();
        }
        let read: Vec<&str> = self
            .reads
            .iter()
            .filter(|(path, _)| !self.changed.contains(*path))
            .map(|(path, _)| path.as_str())
            .collect();
        let changed: Vec<&str> = self.changed.iter().map(String::as_str).collect();
        let head = "[lyon file ledger] 本轮已读未改文件（内容已在上下文或此前摘要中，请勿重读）：";
        let mid = "\n[lyon file ledger] 本轮已修改文件：";
        let head_len = head.len() + mid.len() + 16;
        let budget = limit.saturating_sub(head_len).max(16);
        let half = budget / 2;
        let mut text = format!("{head}{}", clip(&read.join(", "), half));
        text.push_str(mid);
        text.push_str(&clip(&changed.join(", "), half));
        text
    }

    /// The wrap-up lines for the end-of-budget report: what was read, what was
    /// modified and what is still open, so the summary starts from the ledger.
    pub(crate) fn report(&self, tasks_incomplete: bool, failed_checks: &HashSet<String>) -> String {
        let read: Vec<String> = self
            .reads
            .iter()
            .filter(|(path, _)| !self.changed.contains(*path))
            .map(|(path, entry)| format!("{path}(x{})", entry.count))
            .collect();
        let changed: Vec<&str> = self.changed.iter().map(String::as_str).collect();
        let read_line = if read.is_empty() { "无".to_owned() } else { clip(&read.join(", "), 600) };
        let changed_line = if changed.is_empty() {
            "无".to_owned()
        } else {
            clip(&changed.join(", "), 600)
        };
        let mut open: Vec<String> = Vec::new();
        if tasks_incomplete {
            open.push("任务清单仍有 pending/in_progress 项".to_owned());
        }
        if !failed_checks.is_empty() {
            let mut checks: Vec<&str> = failed_checks.iter().map(String::as_str).collect();
            checks.sort_unstable();
            open.push(format!(
                "写入后未通过的命令：{}",
                clip(&checks.join(" ; "), 300)
            ));
        }
        let open_line = if open.is_empty() {
            "账本无记录（未用任务清单或已全部完成），请按上下文列出".to_owned()
        } else {
            open.join("；")
        };
        format!(
            "\n本轮已读文件：{read_line}\n本轮已改文件：{changed_line}\n未完成项：{open_line}"
        )
    }
}

pub(crate) fn ledger_report(
    ledger: &std::sync::Mutex<ReadLedger>,
    tasks_incomplete: bool,
    failed_checks: &HashSet<String>,
) -> String {
    ledger
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .report(tasks_incomplete, failed_checks)
}

/// Paths a successful write touched: `write_file`/`edit_file` by `path`, `apply_patch`
/// by the `*** Add/Update/Delete File:` headers of its patch body.
pub(crate) fn patch_paths(name: &str, call: &Call) -> Vec<String> {
    if name != "apply_patch" {
        return call.text("path").map(|p| vec![p.to_owned()]).unwrap_or_default();
    }
    let text = call.text("patch").unwrap_or("");
    Tools::patch_targets(text).map(str::to_owned).collect()
}

/// Normalizes a path for the ledger so `./a.rs`, `a.rs` and `a.rs/` share one entry.
pub(crate) fn ledger_path(path: &str) -> String {
    let path = path.trim().trim_matches(['\'', '"']);
    let path = path.strip_prefix("./").unwrap_or(path);
    path.trim_end_matches('/').to_owned()
}

pub(crate) fn file_stamp(path: &std::path::Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() { return None; }
    // Millisecond resolution: a same-second rewrite with the same length still counts as a change.
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some((mtime, meta.len()))
}

/// A shell command that writes to a file (`>`, `>>`, `tee`, `sed -i`, `mv`, `cp`, `rm`...).
pub(crate) fn shell_is_write(command: &str) -> bool {
    for line in split_shell(command) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Quoted `2>&1`-style redirections never count; only output to a path does.
        let bytes = line.as_bytes();
        let mut in_quote = Option::<u8>::None;
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            match in_quote {
                Some(q) if c == q => in_quote = None,
                Some(_) => {}
                None if c == b'\'' || c == b'"' => in_quote = Some(c),
                None if c == b'>' => {
                    // `2>&1` / `>&2` redirect to an fd, not a file.
                    let rest = &line[i + 1..];
                    let rest = rest.strip_prefix('>').unwrap_or(rest);
                    let target = rest.trim_start();
                    if !target.starts_with('&') && target.split_whitespace().next() != Some("/dev/null") {
                        return true;
                    }
                    i += usize::from(line[i + 1..].starts_with('>'));
                }
                _ => {}
            }
            i += 1;
        }
        let word = line
            .split(|c: char| c.is_whitespace())
            .find(|w| !w.is_empty())
            .unwrap_or("");
        let word = word.rsplit('/').next().unwrap_or(word);
        if matches!(word, "tee" | "rm" | "mv" | "cp" | "mkdir" | "touch" | "chmod" | "ln" | "install") {
            return true;
        }
        if word == "sed" && line.split_whitespace().any(|w| w == "-i" || w.starts_with("-i")) {
            return true;
        }
    }
    false
}

/// Splits a shell command on `|`, `||`, `&&`, `;` and newlines outside quotes.
pub(crate) fn split_shell(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote = Option::<char>::None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
                current.push(c);
            }
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                current.push(c);
            }
            None if c == '\\' => {
                current.push(c);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            None if c == ';' || c == '\n' || c == '|' || c == '&' => {
                if c == '|' || c == '&' {
                    if chars.peek() == Some(&c) {
                        chars.next();
                    } else if c == '&' && current.ends_with('>') {
                        current.push(c);
                        continue;
                    } else if c == '&' {
                        // A trailing `&` backgrounds; it does not end the words.
                        continue;
                    }
                }
                segments.push(std::mem::take(&mut current));
            }
            None => current.push(c),
        }
    }
    segments.push(current);
    segments
}

/// Splits one simple command into words, honoring quotes.
pub(crate) fn shell_tokens(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote = Option::<char>::None;
    let mut had = false;
    for c in segment.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    current.push(c);
                }
            }
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                had = true;
            }
            None if c.is_whitespace() => {
                if had || !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                    had = false;
                }
            }
            None => current.push(c),
        }
    }
    if had || !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Files a tool call reads: `read_file` directly, or the readers above through `shell`.
pub(crate) fn tool_read_paths(name: &str, args: &str) -> Vec<String> {
    tool_read_paths_unfiltered(name, args)
        .into_iter()
        .filter(|path| plausible_path(path))
        .collect()
}

/// A path the ledger may hold: never a shell substitution (`$(…)`, `…`), a variable
/// expansion (`${…}`), a command wrapper (`file:line`, `--flag`) or anything with
/// control characters; those are pseudo-filenames a token scan mistook for a file.
pub(crate) fn plausible_path(path: &str) -> bool {
    // A drive letter is the only colon a real path may hold (`C:\x`); a `file:line`
    // wrapper or a `file:column` reference is not a file.
    let basename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let drive_colon = path.len() > 1 && path.as_bytes()[1] == b':' && path.as_bytes()[0].is_ascii_alphabetic();
    !path.is_empty()
        && !path.starts_with('-')
        && !path.contains(['$', '`', ';', '|', '<', '>', '\n', '\r'])
        && !path.starts_with('(')
        && !path.ends_with(')')
        && !path.contains("://")
        && !(basename.contains(':') && !(drive_colon && basename == path))
}

pub(crate) fn tool_read_paths_unfiltered(name: &str, args: &str) -> Vec<String> {
    let call = Call::parse(args);
    if matches!(name, "read_file" | "view_image" | "grep_search") {
        return call.text("path").map(|p| vec![ledger_path(p)]).unwrap_or_default();
    }
    if name != "shell" {
        return Vec::new();
    }
    let Some(command) = call.text("command") else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for segment in split_shell(command) {
        let tokens = shell_tokens(&segment);
        let Some(first) = tokens.first() else {
            continue;
        };
        // A substitution in the command hands the reader its expanded output, not the
        // literal words: nothing in such a segment names a file that was read.
        if segment.contains("$(") || segment.contains('`') || segment.contains("${") {
            continue;
        }
        let program = first.rsplit('/').next().unwrap_or(first);
        if matches!(program, "sed" | "cat" | "head" | "tail" | "nl" | "awk" | "grep" | "rg") {
            paths.extend(read_paths_of(program, &tokens[1..]));
        }
    }
    paths
}

pub(crate) fn read_paths_of(program: &str, words: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut pattern = matches!(program, "grep" | "rg");
    let mut skip_next = false;
    for token in words {
        if skip_next {
            skip_next = false;
            continue;
        }
        if token == "|"
            || token == "||"
            || token == "&&"
            || token == "<"
            || token == ">"
            || token == ">>"
            || token.starts_with('>')
        {
            break;
        }
        if token.starts_with('-') {
            if pattern && matches!(token.as_str(), "-e" | "--regexp" | "-f" | "--file") {
                pattern = false;
                skip_next = true;
            }
            if matches!(token.as_str(), "-A" | "-B" | "-C" | "-m" | "-g" | "--glob" | "--type") {
                skip_next = true;
            }
            if matches!((program, token.as_str()), ("awk", "-f") | ("awk", "--file") | ("sed", "-f") | ("sed", "--file")) {
                skip_next = true;
            }
            continue;
        }
        if pattern {
            pattern = false;
            continue;
        }
        if !looks_like_path(token) {
            // `sed -n '120,200p' file`: the quoted address is a word, not a file.
            continue;
        }
        if program == "awk" && token.contains('{') && !token.contains('/') {
            continue;
        }
        paths.push(token.clone());
    }
    paths
}

/// A shell word that can name a file: not a `sed` address (`120,200p`, `$`), not an
/// `awk` program, and not a redirection.
pub(crate) fn looks_like_path(token: &str) -> bool {
    let body = token.trim_start_matches(['-', '+']);
    if body.is_empty() || body.contains(['{', '}', ';']) || token.contains('>') {
        return false;
    }
    // `sed -n '120,200p' f`, `sed '$d' f`: digits/`$`/`,` then an optional short suffix.
    let digits = body
        .chars()
        .take_while(|c| matches!(c, '0'..='9' | '$' | ','))
        .count();
    let address = digits > 0
        && body[digits..]
            .chars()
            .all(|c| c.is_ascii_alphabetic())
        && body.len() - digits <= 3;
    !address
}

/// The `manage_task` actions that address the session's peer mailbox (AGY-GAP-07). They
/// touch only the private mailbox file, so they are read-class for every gate.
pub(crate) fn is_mailbox_action(action: &str) -> bool {
    matches!(action, "send_message" | "read_messages" | "schedule_wakeup" | "cancel_wakeup")
}

pub(crate) fn is_semantic_grep(name: &str, args: &str) -> bool {
    name == "grep_search" && Call::parse(args).args["semantic"] == true
}

/// Read-only tools blocked by the 75% no-write gate.
pub(crate) fn is_read_only_tool(name: &str, args: &str) -> bool {
    if is_semantic_grep(name, args) { return false; }
    if name == "manage_task" && Call::parse(args).text("action").is_some_and(|a| a == "subagents" || is_mailbox_action(a)) { return true; }
    if matches!(name, "read_tasks" | "recall_memory" | "web_fetch" | "web_search") {
        return true;
    }
    if READ_TOOLS.contains(&name) {
        return true;
    }
    if !matches!(name, "shell" | "background_run") {
        return false;
    }
    let call = Call::parse(args);
    let command = call.text("command").unwrap_or("");
    !shell_is_write(command) && !shell_is_test(command) && !verification::is_check_command(command)
}

/// A shell command that only builds or runs tests, so it stays allowed under the gate.
pub(crate) fn shell_is_test(command: &str) -> bool {
    for segment in split_shell(command) {
        let words = shell_tokens(&segment);
        let Some(first) = words.first() else {
            continue;
        };
        let program = first.rsplit('/').next().unwrap_or(first);
        let sub = words.get(1).map(String::as_str);
        match program {
            "cargo" if sub.is_some_and(|w| matches!(w, "test" | "build" | "check" | "clippy")) => {
                return true;
            }
            "pytest" | "py.test" | "test" | "vitest" | "jest" => return true,
            "node" if sub.is_some_and(|s| s == "--test" || s == "--check" || s.contains("test")) => return true,
            "npm" | "pnpm" | "bun" | "yarn" if sub == Some("run") && words.get(2).is_some_and(|s| matches!(s.as_str(), "test" | "build" | "lint" | "check")) => return true,
            "go" | "make" | "just" | "npx" | "pnpm" | "yarn" | "npm" | "bun" if sub == Some("test") => {
                return true;
            }
            "python3" | "python" if sub == Some("-m") && words.get(2).is_some_and(|w| w == "pytest") => {
                return true;
            }
            _ => {}
        }
    }
    false
}

// Both guards inspect the direct object, never a later reference to source material.
pub(crate) fn generation_object(request: &str) -> Option<&str> {
    static GENERATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?ix)^\s*(?:(?:please|can\s+you|could\s+you)\s+|请|帮我|直接|继续)*",
            r"(?:(?:write|create|make)\s+(?:to\s+)?(?:(?:a|an|the)\s+)?(?:(?:new|simple|basic|small)\s+)*",
            r"|(?:创建|制作|写入|写个|写一|写)(?:一个|一段|段|个)?)\s*"
        )).unwrap()
    });
    GENERATE.find(request).map(|verb| &request[verb.end()..])
}

// A verification gate can also mean tests or review. Only steer a clear edit
// request before the first write; never infer intent from history or tool text.
pub(crate) fn requests_edit(request: &str) -> bool {
    // Match the object immediately after the verb, not files mentioned as evidence.
    static EDIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?ix)^\s*(?:(?:please|can\s+you|could\s+you)\s+|请|帮我|继续|直接)*",
            r"(?:(?:edit|modify|implement|fix|add|refactor|update|redesign|rewrite|change|improve)\s+(?:the\s+)?",
            r"|(?:修改|编辑|实现|新增|修复|添加|优化|改造|重构|美化|重写)\s*)"
        )).unwrap()
    });
    static FILE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)^(?:file\s+(?:(?:named|called)\s+)?|文件\s*)?[`'"]?(?:[\w./-]+/)?(?:[\w.-]+\.[a-z][a-z0-9]{0,9}|readme|dockerfile)\b"#).unwrap()
    });
    static TARGET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:文件|代码|模块|函数|脚本|接口|测试|配置|页面|组件|功能|缺陷|错误|漏洞|(?:files?|code|modules?|functions?|scripts?|api|tests?|config|page|component|feature|bug|error)\b)").unwrap()
    });
    static NON_EDIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)只读|仅分析|只解释|不要|不改|别改|禁止|无需|进度|进展|排查|诊断|报告|方案|计划|建议|总结|汇报|[？?]",
            r"|清单|列表|解释|说明|概述|梳理",
            r"|\b(read[- ]?only|do not|don['’]t|without|no edits?|diagnose|diagnosis|progress|status|report|plan|explain|explanation|list|overview|review|analysis|summary|update me)\b"
        )).unwrap()
    });
    let direct = if let Some(verb) = EDIT.find(request) {
        let object = &request[verb.end()..];
        FILE.is_match(object) || TARGET.is_match(object)
    } else {
        generation_object(request).is_some_and(|object| FILE.is_match(object))
    };
    direct && !NON_EDIT.is_match(request)
}

/// Budget stage for the no-write guard: `None` until half the limit is used.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum BudgetStage {
    Remind,
    Block,
}

/// `Remind` once >= 50% of the limit is used with zero writes, `Block` from 75% on.
pub(crate) fn budget_stage(used: usize, limit: usize) -> Option<BudgetStage> {
    if limit < 4 || used == 0 {
        return None;
    }
    if used * 4 >= limit * 3 {
        Some(BudgetStage::Block)
    } else if used * 2 >= limit {
        Some(BudgetStage::Remind)
    } else {
        None
    }
}

/// The ordered stream of model deltas, thoughts and tool progress for one turn.
pub(crate) type Events = mpsc::Sender<Event>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Once,
    Session,
    Always,
    UnsandboxedOnce,
    /// Host-only grant for eligible commands in this session.
    UnsandboxedSession,
    Deny,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxChoice {
    None,
    Optional,
    /// Only an explicit unsandboxed grant can run this command.
    Required { allow_session: bool },
}

impl SandboxChoice {
    pub(crate) fn is_required(self) -> bool {
        matches!(self, Self::Required { .. })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Permit {
    Denied,
    PolicyDenied,
    NoReviewer,
    Normal(&'static str),
    UnsandboxedOnce,
    UnsandboxedSession(&'static str),
}

pub(crate) struct PendingAudit<F: FnOnce()>(pub(crate) Option<F>);

impl<F: FnOnce()> Drop for PendingAudit<F> {
    fn drop(&mut self) {
        if let Some(record) = self.0.take() { record(); }
    }
}

pub struct ApprovalReply(oneshot::Sender<(Decision, &'static str)>);

impl ApprovalReply {
    pub(crate) fn new(tx: oneshot::Sender<(Decision, &'static str)>) -> Self { Self(tx) }

    pub(crate) fn send(self, decision: Decision) -> Result<()> {
        self.0.send((decision, "host_terminal")).map_err(|_| "approval cancelled".into())
    }

    pub(crate) fn attached(self, decision: Decision) -> Result<()> {
        if matches!(decision, Decision::UnsandboxedOnce | Decision::UnsandboxedSession) {
            return Err("local confirmation required".into());
        }
        self.0.send((decision, "authenticated_attachment")).map_err(|_| "approval cancelled".into())
    }
}

pub struct Approval {
    pub name: String,
    pub summary: String,
    pub rule: Option<String>,
    pub once_only: bool,
    pub sandbox_choice: SandboxChoice,
    pub reply: ApprovalReply,
}

impl Approval {
    /// A sensitive desktop action the host must allow before it runs.
    pub(crate) fn desktop(
        tx: oneshot::Sender<(Decision, &'static str)>,
        tool: &str,
        arguments: &str,
        class: &str,
        summary: String,
    ) -> Self {
        Self {
            name: format!("{class} {tool}"),
            summary,
            rule: Some(arguments.to_owned()),
            once_only: true,
            sandbox_choice: SandboxChoice::None,
            reply: ApprovalReply::new(tx),
        }
    }
}

/// A question the model asks the user; the turn waits for the reply.
pub struct Question {
    pub question: String,
    pub options: Vec<String>,
    pub multi: bool,
    /// `Some(text)` is the answer; `None` means the user cancelled.
    pub reply: oneshot::Sender<Option<String>>,
}

#[derive(Clone)]
pub(crate) struct Local {
    pub(crate) root: Tools,
}

pub(crate) fn task_event(items: &Value, key: Option<&str>) -> Event {
    let mut tasks = items.as_array().cloned().unwrap_or_default();
    for (i, task) in tasks.iter_mut().enumerate() {
        if !task.is_object() { continue; }
        if task.get("id").is_none() { task["id"] = json!(format!("t{}", i + 1)); }
        if task.get("priority").is_none() { task["priority"] = json!("medium"); }
        for field in ["text", "id"] {
            task[field] = json!(crate::progress::redact(task[field].as_str().unwrap_or_default(), key));
        }
    }
    let done = tasks.iter().filter(|t| t["status"] == "completed").count();
    Event::TasksUpdated { tasks, done }
}

pub(crate) fn task_line(task: &Value) -> String {
    let mark = match task["status"].as_str() {
        Some("completed") => "☑",
        Some("cancelled" | "skipped") => "⊘",
        Some("in_progress") => "◐",
        _ => "☐",
    };
    format!("{mark} {}", task["text"].as_str().unwrap_or_default())
}

pub(crate) fn redact_arguments(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                let key = key.to_ascii_lowercase();
                if [
                    "token",
                    "key",
                    "secret",
                    "pass",
                    "auth",
                    "credential",
                    "cookie",
                ]
                .iter()
                .any(|part| key.contains(part))
                {
                    *value = json!("[redacted]");
                } else {
                    redact_arguments(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_arguments),
        _ => (),
    }
}

/// Parsed tool arguments; a missing or malformed field reads as absent.
pub(crate) struct Call {
    pub(crate) args: Value,
    pub(crate) changes: Option<LineStats>,
}

impl Call {
    pub(crate) fn parse(args: &str) -> Self {
        Self { args: serde_json::from_str(args).unwrap_or_default(), changes: None }
    }

    pub(crate) fn text(&self, field: &str) -> Option<&str> {
        self.args[field].as_str()
    }

    pub(crate) fn count(&self, field: &str) -> Option<usize> {
        self.args[field].as_array().map(Vec::len)
    }

    pub(crate) fn number(&self, field: &str) -> Option<u64> {
        self.args[field].as_u64()
    }
}

/// Collapses whitespace so an untrusted label stays on one line.
pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Passes untrusted text through `safe_display_line` (which checks before shortening) and keeps a
/// visible marker when the text was sensitive.
pub(crate) fn shield(text: &str, key: Option<&str>) -> String {
    let line = safe_display_line(text, key);
    if line.is_empty() && text.chars().any(|c| !c.is_control()) {
        "[redacted]".into()
    } else {
        line
    }
}

/// Checks every preview line on its own, then their concatenation, so a secret split over
/// several lines of output is hidden as well.
pub(crate) fn protect(lines: impl IntoIterator<Item = String>, key: Option<&str>) -> Vec<String> {
    let safe: Vec<String> = lines
        .into_iter()
        .map(|line| safe_display_line(&line, key))
        .filter(|line| !line.is_empty())
        .collect();
    let joined = safe.concat();
    if !joined.is_empty() && safe_line(&joined, key).is_empty() {
        return vec!["[redacted]".into()];
    }
    safe
}

pub(crate) fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub(crate) fn labeled(verb: &str, detail: &str) -> String {
    if detail.is_empty() {
        verb.to_owned()
    } else {
        format!("{verb} {detail}")
    }
}

/// The range a `read_file` call asked for, as `start-end`.
pub(crate) fn read_range(call: &Call) -> Option<String> {
    let (start, end) = (call.number("start_line"), call.number("end_line"));
    (start.is_some() || end.is_some()).then(|| {
        format!(
            "{}-{}",
            start.unwrap_or(1),
            end.map_or("end".to_owned(), |end| end.to_string())
        )
    })
}

/// Whether a level lets a class of tools through: `Allow` always, `Ask` only where a
/// live display can prompt.
pub(crate) fn permits(level: Level, ask: bool) -> bool {
    level == Level::Allow || (ask && level == Level::Ask)
}

/// Drops the definitions of `names` unless `permitted`.
pub(crate) fn retain_tools(definitions: &mut Vec<Value>, permitted: bool, names: &[&str]) {
    if !permitted {
        definitions.retain(|definition| {
            !definition["function"]["name"]
                .as_str()
                .is_some_and(|name| names.contains(&name))
        });
    }
}

/// The key two spellings of one file share when parallel writes are told apart: `.`,
/// repeated separators and a trailing slash collapse, an `@alias/` prefix is kept and
/// both separators and letter case are folded, so one file has one key.
/// `None` for a path the file tools refuse (empty, absolute, traversing parents), so the
/// call runs in order through the tools' own validation instead of a parallel wave.
pub(crate) fn write_path_key(path: &str) -> Option<String> {
    let path = path.trim().replace('\\', "/");
    let path = path.as_str();
    if path.is_empty() {
        return None;
    }
    let (prefix, rest) = match path.strip_prefix('@') {
        Some(rest) => {
            let (alias, rest) = rest.split_once('/').unwrap_or((rest, "."));
            (format!("@{alias}/"), rest)
        }
        None => (String::new(), path),
    };
    let key = Tools::parts(rest).ok()?.join("/");
    (!key.is_empty()).then(|| format!("{prefix}{key}").to_lowercase())
}

/// One-line label shown when a tool starts.
pub(crate) fn tool_title(name: &str, call: &Call, key: Option<&str>) -> String {
    let path = || shield(&one_line(call.text("path").unwrap_or(".")), key);
    match name {
        "view_image" => labeled("View image", &path()),
        "read_file" => match read_range(call) {
            Some(range) => format!("Read {}:{}", path(), range),
            None => labeled("Read", &path()),
        },
        "list_dir" => labeled("List", &path()),
        "find_files" => labeled(
            "Find",
            &shield(&one_line(call.text("pattern").unwrap_or("")), key),
        ),
        "grep_search" => {
            let head = labeled(
                "Grep",
                &shield(&one_line(call.text("query").unwrap_or("")), key),
            );
            match call.text("path").filter(|path| !path.is_empty()) {
                Some(path) => format!("{head} in {}", shield(&one_line(path), key)),
                None => head,
            }
        }
        "write_file" => labeled("Write", &path()),
        "edit_file" => labeled("Edit", &path()),
        "web_fetch" => labeled(
            "Fetch",
            &shield(
                &crate::tools::web_label(call.text("url").unwrap_or("")),
                key,
            ),
        ),
        "browser" => {
            let action = call.text("action").unwrap_or("");
            let detail = match action {
                "navigate" => call
                    .text("url")
                    .map(|u| format!("{action} {}", crate::tools::web_label(u)))
                    .unwrap_or_else(|| action.to_owned()),
                "click" | "type" | "text" => call
                    .text("selector")
                    .map(|s| format!("{action} {s}"))
                    .unwrap_or_else(|| action.to_owned()),
                "screenshot" => format!(
                    "{action} {}",
                    call.text("path").unwrap_or("screenshot.png")
                ),
                _ => action.to_owned(),
            };
            labeled("Browser", &shield(&one_line(&detail), key))
        }
        "shell" => labeled(
            "Shell",
            &shield(&one_line(call.text("command").unwrap_or("")), key),
        ),
        "load_mcp_tools" => labeled(
            "Load MCP",
            &shield(&one_line(call.text("server").unwrap_or("")), key),
        ),
        "delegate" | "update_tasks" => {
            let verb = if name == "delegate" {
                "Delegate"
            } else {
                "Update"
            };
            match call.count("tasks") {
                Some(count) => format!("{verb} {}", counted(count, "task", "tasks")),
                None => verb.to_owned(),
            }
        }
        "remember" => match first_line(call.text("note").unwrap_or("")) {
            "" => "Remember note".to_owned(),
            note => labeled("Remember", &shield(note, key)),
        },
        "recall_memory" => match call.text("query").filter(|query| !query.is_empty()) {
            Some(query) => labeled("Recall memory", &shield(query, key)),
            None => "Recall memory".to_owned(),
        },
        "background_run" => labeled(
            "Background",
            &shield(&one_line(call.text("command").unwrap_or("")), key),
        ),
        "manage_task" => {
            let action = call.text("action").unwrap_or("");
            let id = call.text("task_id").unwrap_or("");
            let detail = if id.is_empty() {
                action.to_owned()
            } else {
                format!("{action} {id}")
            };
            labeled("Task", &shield(&one_line(&detail), key))
        }
        "ask_question" => labeled(
            "Ask",
            &shield(&one_line(call.text("question").unwrap_or("")), key),
        ),
        _ if name.starts_with("mcp__") => format!(
            "MCP {}",
            name.strip_prefix("mcp__")
                .unwrap_or(name)
                .replacen("__", "/", 1)
        ),
        _ => name.to_owned(),
    }
}

#[derive(Default)]
pub(crate) struct LineStats {
    pub(crate) added: usize,
    pub(crate) removed: usize,
    pub(crate) deltas: Vec<ChangeDigest>,
}

// Turn-local identities; missing and empty files are different states.
#[derive(Clone)]
pub(crate) struct ChangeDigest {
    pub(crate) path: String,
    pub(crate) before: Option<[u8; 32]>,
    pub(crate) after: Option<[u8; 32]>,
}
