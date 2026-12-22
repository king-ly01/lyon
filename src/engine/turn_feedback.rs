use super::*;

pub(super) fn read_output_definition() -> Value {
    json!({"type":"function","function":{"name":"read_tool_output",
                    "description":"Read numbered lines from a spilled output in this session.",
                    "parameters":{"type":"object","properties":{
                        "output_id":{"type":"string","pattern":"^[a-zA-Z0-9_-]{1,64}$"},
                        "offset_line":{"type":"integer","minimum":1,"default":1},
                        "limit_lines":{"type":"integer","minimum":1,"maximum":200,"default":80}},
                        "required":["output_id"],"additionalProperties":false}}})
}

pub(super) fn command_handoff(text: &str) -> bool {
    static HANDOFF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?im)(?:```(?:bash|sh|shell|zsh|powershell|cmd)\b[ \t]*\r?\n\s*[^`\s]|(?:请运行|\brun:)\s*\S)").unwrap()
    });
    HANDOFF.is_match(text)
}

#[derive(Default)]
pub(super) struct FailureStreak {
    last: Option<(String, String, String)>,
    count: usize,
}

impl FailureStreak {
    pub(super) fn observe(&mut self, name: &str, args: &str, ok: bool, output: &str) -> bool {
        if ok || name == "manage_task" {
            *self = Self::default();
            return false;
        }
        let normalized = output
            .lines()
            .filter(|line| !line.contains("\"spilled\":"))
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ");
        let signature = (
            name.to_owned(),
            short_prefix_hash(args),
            short_prefix_hash(&normalized),
        );
        if self.last.as_ref() != Some(&signature) {
            self.last = Some(signature);
            self.count = 0;
        }
        self.count += 1;
        self.count == 2
    }
}

pub(super) fn summarize_result(store: &Store, session: &str, name: &str, raw: &str) -> String {
    if name == "shell"
        && let Ok(value) = serde_json::from_str::<Value>(raw)
    {
        let stdout = value["stdout"].as_str().unwrap_or_default();
        let stderr = value["stderr"].as_str().unwrap_or_default();
        let sep = if stdout.is_empty() || stdout.ends_with('\n') || stderr.is_empty() {
            ""
        } else {
            "\n"
        };
        let text = format!("{stdout}{sep}{stderr}");
        if text.len() > 16384 || text.lines().count() > 200 {
            let totals = value["capture_bytes"]
                .as_u64()
                .zip(value["capture_lines"].as_u64());
            let summary = store.summarize_capture(session, &text, totals);
            return format!("{}\n{summary}", json!({"status":value["status"]}));
        }
        return raw.to_owned();
    }
    let mut summary = store.summarize_output(session, raw);
    if name == "read_file" && raw.len() > 16384 && raw.lines().count() == 1 {
        let line = crate::store::redact_output(raw);
        if let Some(first) = summary.strip_prefix("L1: ") {
            summary = first.to_owned();
        }
        summary.push('\n');
        summary.push_str(&line[line.ceil_char_boundary(line.len().saturating_sub(512))..]);
    }
    summary
}

/// The headers [`fallback_sections`] opens its sections with. A reader groups by these
/// alone: anything else that starts with `[` is an item, such as a path that begins with
/// a bracketed identifier, and is not mistaken for a header that opens a group.
pub(super) const FALLBACK_HEADERS: [&str; 4] =
    ["[open_tasks]", "[modified_files]", "[last_error]", "[spilled_outputs]"];

pub(super) fn fallback_sections(messages: &[Value]) -> Vec<String> {
    let mut lines = vec![FALLBACK_HEADERS[0].to_owned()];
    if let Some(tasks) = latest_tasks(messages)
        && let Some(items) = tasks.as_array()
    {
        for item in items
            .iter()
            .filter(|t| matches!(t["status"].as_str(), Some("pending" | "in_progress")))
        {
            lines.push(format!("- {}", task_line(item)));
        }
    }
    let mut paths = BTreeSet::new();
    let mut spills = BTreeMap::new();
    let mut error = String::new();
    for (i, message) in messages.iter().enumerate() {
        let Some(calls) = message["tool_calls"].as_array() else {
            continue;
        };
        for (j, call) in calls.iter().enumerate() {
            let Some(out) = messages
                .get(i + j + 1)
                .filter(|o| o["tool_call_id"] == call["id"])
            else {
                continue;
            };
            let name = call["function"]["name"].as_str().unwrap_or_default();
            let text = out["content"].as_str().unwrap_or_default();
            if matches!(name, "read_file" | "grep_search" | "shell") {
                for line in text
                    .lines()
                    .filter(|l| l.starts_with('{') && l.contains("\"spilled\""))
                {
                    if let Ok(meta) = serde_json::from_str::<Value>(line)
                        && meta["spilled"] == true
                        && let Some(id) = meta["output_id"].as_str()
                    {
                        spills.insert(
                            id.to_owned(),
                            format!(
                                "{id} total_lines={} anchor_lines={}",
                                meta["total_lines"], meta["anchor_lines"]
                            ),
                        );
                    }
                }
            }
            let shell = (name == "shell")
                .then(|| serde_json::from_str::<Value>(text.lines().next()?).ok())
                .flatten();
            if out["lyon_failed"] == true
                || text.starts_with("tool error")
                || text.starts_with("pre_tool hook blocked")
                || text.starts_with("tool permission")
                || text.starts_with("permission denied")
                || shell.as_ref().is_some_and(|v| v["status"] != 0)
            {
                let diagnostic = shell
                    .as_ref()
                    .and_then(|v| {
                        ["stderr", "stdout"]
                            .into_iter()
                            .filter_map(|k| v[k].as_str())
                            .find(|s| !s.trim().is_empty())
                    })
                    .or_else(|| {
                        shell
                            .as_ref()
                            .and_then(|_| text.split_once('\n').map(|(_, body)| body))
                    })
                    .unwrap_or(text);
                static ERROR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                    regex::Regex::new(r"(?i)\b(error|fail(?:ed|ure)?|panic|traceback|assertion|exception|fatal)\b").unwrap()
                });
                let first = diagnostic
                    .lines()
                    .find(|line| ERROR.is_match(line))
                    .or_else(|| diagnostic.lines().find(|l| !l.trim().is_empty()))
                    .unwrap_or(text);
                error = format!("{name}: {}", clip(&crate::store::redact_output(first), 320));
            } else if WRITE_TOOLS.contains(&name)
                && (text.starts_with("File ") || text.starts_with("Patch applied"))
            {
                let args = Call::parse(call["function"]["arguments"].as_str().unwrap_or_default());
                paths.extend(patch_paths(name, &args).iter().map(|p| ledger_path(p)));
            }
        }
    }
    lines.push(FALLBACK_HEADERS[1].into());
    lines.extend(paths);
    lines.push(FALLBACK_HEADERS[2].into());
    lines.push(error);
    lines.push(FALLBACK_HEADERS[3].into());
    lines.extend(spills.into_values());
    lines
}
