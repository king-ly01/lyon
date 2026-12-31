use super::*;
use crate::store::outputs::{KEEP_BYTES, KEEP_LINES, PAGE_BYTES, PAGE_DEFAULT, PAGE_LINES};

pub(crate) fn read_output_definition() -> Value {
    json!({"type":"function","function":{"name":"read_tool_output",
                    "description":format!("Read numbered lines (N: content) from a spilled tool output in this session. offset_line is 1-based (default 1); limit_lines defaults to {PAGE_DEFAULT} with an effective maximum of {PAGE_LINES} lines per call (values above {PAGE_LINES} are clamped to {PAGE_LINES}, not rejected). Each call returns at most {} KiB including the bracketed footer line, which says whether more lines follow and gives the next cursor. A line longer than the page budget is cut at the limit and the footer names offset_byte to continue inside it; later lines never are.", PAGE_BYTES / 1024),
                    "parameters":{"type":"object","properties":{
                        "output_id":{"type":"string","pattern":"^[a-zA-Z0-9_-]{1,64}$"},
                        "offset_line":{"type":"integer","minimum":1,"default":1},
                        "limit_lines":{"type":"integer","minimum":1,"default":PAGE_DEFAULT,"description":format!("Lines to return; values above {PAGE_LINES} are clamped to {PAGE_LINES}.")},
                        "offset_byte":{"type":"integer","minimum":0,"default":0,"description":"Optional 0-based UTF-8 byte offset within offset_line to continue a line clipped at the 16 KiB page limit."}},
                        "required":["output_id"],"additionalProperties":false}}})
}

pub(crate) fn command_handoff(text: &str) -> bool {
    static HANDOFF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?im)(?:```(?:bash|sh|shell|zsh|powershell|cmd)\b[ \t]*\r?\n\s*[^`\s]|(?:请运行|\brun:)\s*\S)").unwrap()
    });
    HANDOFF.is_match(text)
}

#[derive(Default)]
pub(crate) struct FailureStreak {
    last: Option<(String, String, String)>,
    count: usize,
}

impl FailureStreak {
    pub(crate) fn observe(&mut self, name: &str, args: &str, ok: bool, output: &str) -> bool {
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

pub(crate) fn summarize_result(store: &Store, session: &str, name: &str, raw: &str) -> String {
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
        if text.len() > KEEP_BYTES || text.lines().count() > KEEP_LINES {
            let totals = value["capture_bytes"]
                .as_u64()
                .zip(value["capture_lines"].as_u64());
            let summary = store.summarize_capture(session, &text, totals);
            return format!("{}\n{summary}", json!({"status":value["status"]}));
        }
        return raw.to_owned();
    }
    let mut summary = store.summarize_output(session, raw);
    if name == "read_file" && raw.len() > KEEP_BYTES && raw.lines().count() == 1 {
        // The JSON line naming the copy stays the last line: the tail preview goes before it.
        let (body, meta) = match summary.lines().collect::<Vec<_>>().split_last() {
            Some((last, head)) => (head.join("\n"), *last),
            None => (String::new(), ""),
        };
        let line = crate::store::redact_output(raw);
        let body = body.strip_prefix("L1: ").unwrap_or(&body);
        summary = format!(
            "{body}\n{}\n{meta}",
            &line[line.ceil_char_boundary(line.len().saturating_sub(512))..]
        );
    }
    summary
}

/// The headers [`fallback_sections`] opens its sections with. A reader groups by these
/// alone: anything else that starts with `[` is an item, such as a path that begins with
/// a bracketed identifier, and is not mistaken for a header that opens a group.
pub(crate) const FALLBACK_HEADERS: [&str; 4] =
    ["[open_tasks]", "[modified_files]", "[last_error]", "[spilled_outputs]"];

pub(crate) fn fallback_sections(messages: &[Value]) -> Vec<String> {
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
    let mut failures = BTreeMap::new();
    for (i, message) in messages.iter().enumerate() {
        let Some(calls) = message["tool_calls"].as_array() else {
            continue;
        };
        // Correlate only within this tool block. Ambiguous IDs have no safe result.
        let mut by_id = BTreeMap::new();
        for call in calls {
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                by_id.entry(id).and_modify(|v| *v = None).or_insert(Some(call));
            }
        }
        let results = messages[i + 1..].iter().take_while(|o| o["role"] == "tool");
        let mut seen = BTreeSet::new();
        for out in results.clone() {
            if let Some(id) = out["tool_call_id"].as_str() && !seen.insert(id) {
                by_id.remove(id);
            }
        }
        for (j, out) in results.enumerate() {
            let Some(call) = out["tool_call_id"].as_str().and_then(|id| by_id.get(id)).copied().flatten() else {
                continue;
            };
            let name = call["function"]["name"].as_str().unwrap_or_default();
            let key = (name, call["function"]["arguments"].as_str().unwrap_or_default());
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
                static ERROR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                    regex::Regex::new(r"(?i)\b(error|fail(?:ed|ure)?|panic|traceback|assertion|exception|fatal)\b").unwrap()
                });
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
                // An error line on either stream outranks a non-error line on the preferred one.
                let first = shell
                    .as_ref()
                    .and_then(|v| {
                        ["stderr", "stdout"]
                            .into_iter()
                            .filter_map(|k| v[k].as_str())
                            .flat_map(str::lines)
                            .find(|line| ERROR.is_match(line))
                    })
                    .or_else(|| diagnostic.lines().find(|line| ERROR.is_match(line)))
                    .or_else(|| diagnostic.lines().find(|l| !l.trim().is_empty()))
                    .unwrap_or(text);
                let error = format!("{name}: {}", clip(&crate::store::redact_output(first), 320));
                failures.insert(key, (i + j, error));
                continue;
            }
            if name != "shell" || shell.as_ref().is_some_and(|v| v["status"] == 0) {
                failures.remove(&key);
            }
            if WRITE_TOOLS.contains(&name)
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
    lines.push(failures.into_values().max_by_key(|(at, _)| *at).map(|(_, e)| e).unwrap_or_default());
    lines.push(FALLBACK_HEADERS[3].into());
    lines.extend(spills.into_values());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_history(stderr: &str, stdout: &str) -> Vec<Value> {
        vec![
            json!({"role":"user","content":"build it"}),
            json!({"role":"assistant","tool_calls":[{"id":"e","type":"function","function":{
                "name":"shell","arguments":"{\"command\":\"cargo build\"}"}}]}),
            json!({"role":"tool","tool_call_id":"e",
                "content":json!({"status":1,"stderr":stderr,"stdout":stdout}).to_string()}),
        ]
    }

    fn last_error(sections: &[String]) -> &str {
        sections
            .iter()
            .position(|l| l == "[last_error]")
            .and_then(|i| sections.get(i + 1))
            .map(String::as_str)
            .unwrap()
    }

    #[test]
    fn tri50_last_error_keeps_stdout_error_over_stderr_warning() {
        let sections = fallback_sections(&shell_history("warning: deprecated", "error: build failed"));
        assert_eq!(last_error(&sections), "shell: error: build failed");
    }

    #[test]
    fn tri50_last_error_still_prefers_stderr_when_both_streams_err() {
        let sections = fallback_sections(&shell_history("error: linker failed", "error: noise"));
        assert_eq!(last_error(&sections), "shell: error: linker failed");
    }

    #[test]
    fn tri50_last_error_falls_back_to_first_non_empty_stream_without_error_line() {
        let sections = fallback_sections(&shell_history("warning: deprecated", "cargo build\nfinished"));
        assert_eq!(last_error(&sections), "shell: warning: deprecated");
    }

    fn write_history(name: &str, args: &str, content: &str) -> Vec<Value> {
        vec![
            json!({"role":"user","content":"write it"}),
            json!({"role":"assistant","tool_calls":[{"id":"w","type":"function","function":{
                "name":name,"arguments":args}}]}),
            json!({"role":"tool","tool_call_id":"w","content":content}),
        ]
    }

    fn modified_files(sections: &[String]) -> &[String] {
        let start = sections
            .iter()
            .position(|l| l == "[modified_files]")
            .unwrap()
            + 1;
        let end = sections[start..]
            .iter()
            .position(|l| l.starts_with('['))
            .unwrap()
            + start;
        &sections[start..end]
    }

    #[test]
    fn tri50_write_without_success_marker_not_counted_as_modified() {
        let history = write_history("write_file", r#"{"path":"src/a.rs","content":"x"}"#, "");
        assert!(modified_files(&fallback_sections(&history)).is_empty());
    }

    #[test]
    fn tri50_confirmed_write_still_counted_as_modified() {
        let history = write_history("write_file", r#"{"path":"src/a.rs","content":"x"}"#, "File written");
        assert_eq!(modified_files(&fallback_sections(&history)), ["src/a.rs"]);
    }
}

#[cfg(test)]
mod round46 {
    use super::*;
    fn call(id: &str, cmd: &str) -> Value {
        json!({"id":id,"function":{"name":"shell","arguments":json!({"command":cmd}).to_string()}})
    }
    fn result(id: &str, status: i32) -> Value {
        json!({"role":"tool","tool_call_id":id,"content":json!({"status":status,"stderr":"error: compile"}).to_string()})
    }
    fn error(messages: &[Value]) -> String {
        let s = fallback_sections(messages);
        s[s.iter().position(|x|x=="[last_error]").unwrap()+1].clone()
    }
    #[test]
    fn reordered_and_ambiguous() {
        let a = json!({"role":"assistant","tool_calls":[call("a","make"),call("b","ls")]});
        assert_eq!(error(&[a.clone(),result("b",0),result("a",1)]),"shell: error: compile");
        assert!(error(&[a.clone(),result("a",1),result("a",0)]).is_empty());
        assert!(error(&[a.clone(),json!({"role":"user"}),result("a",1)]).is_empty());
        assert!(error(&[json!({"role":"assistant","tool_calls":[call("","make")]}),result("",1)]).is_empty());
        assert!(error(&[json!({"role":"assistant","tool_calls":[call("a","make"),call("a","ls")]}),result("a",1)]).is_empty());
    }
    #[test]
    fn resolved_retry_only() {
        let a = json!({"role":"assistant","tool_calls":[call("a","make")]});
        let b = json!({"role":"assistant","tool_calls":[call("b","ls")]});
        let mut h=vec![a.clone(),result("a",1),b,result("b",0)];
        assert!(error(&h).contains("compile"));
        h.extend([a,result("a",0)]);
        assert!(error(&h).is_empty());
    }
}

/// Whether `text` ends with the footer of a spilled tool output: its last line is a
/// JSON object whose `spilled` is `true`. Parsed, not searched: output that merely
/// quotes the marker is text, and a page of a spill carries no such footer.
pub(crate) fn spilled_footer(text: &str) -> bool {
    text.lines()
        .last()
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .is_some_and(|footer| footer["spilled"] == true)
}

#[cfg(test)]
mod spilled_tests {
    use super::spilled_footer;

    #[test]
    fn structured_spilled_flag_replaces_substring_rb8() {
        let footer = r#"{"output_id":"out-1","spilled":true,"anchor_lines":[1,2]}"#;
        assert!(spilled_footer(&format!("L1: a\n{footer}")));
        assert!(!spilled_footer(&format!("L1: a\n{}", footer.replace("true", "false"))));
        // Output that quotes the marker, or ends with text after the footer, is not a spill.
        assert!(!spilled_footer("echo \"spilled\":true\n\"spilled\":true\nL2: done"));
        assert!(!spilled_footer("{\"spilled\":true} trailing"));
        assert!(!spilled_footer(""));
    }
}
