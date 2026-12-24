use super::*;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DONE_LINGER: Duration = Duration::from_millis(1200);
const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActivityKind {
    Tool,
    Subagent,
    Background,
}

#[derive(Clone, Debug)]
pub(super) struct ActivityItem {
    pub(super) key: String,
    pub(super) kind: ActivityKind,
    pub(super) started_clock: String,
    pub(super) started: Instant,
    pub(super) finished: Option<Instant>,
    pub(super) label: String,
    pub(super) detail: String,
    pub(super) tools_done: usize,
    pub(super) status: &'static str, // "running" | "done" | "partial" | "failed"
    pub(super) elapsed_override: Option<f64>,
}

/// Formats current wall-clock time as `HH:MM:SS` (local time on Unix/Windows when available,
/// falling back cleanly to UTC with zero external crate dependencies).
pub(super) fn clock_hms_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
        }
        #[repr(C)]
        struct Tm {
            tm_sec: i32,
            tm_min: i32,
            tm_hour: i32,
            tm_mday: i32,
            tm_mon: i32,
            tm_year: i32,
            tm_wday: i32,
            tm_yday: i32,
            tm_isdst: i32,
            tm_gmtoff: i64,
            tm_zone: *const i8,
        }
        let t = secs as i64;
        let mut out = std::mem::MaybeUninit::<Tm>::zeroed();
        // SAFETY: `t` and `out` are valid stack pointers for POSIX `localtime_r`.
        let ptr = unsafe { localtime_r(&t, out.as_mut_ptr()) };
        if !ptr.is_null() {
            let tm = unsafe { out.assume_init() };
            return format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
        }
    }
    let day_secs = secs % 86_400;
    format!(
        "{:02}:{:02}:{:02}",
        day_secs / 3600,
        (day_secs % 3600) / 60,
        day_secs % 60
    )
}

/// Strips noisy shell boilerplate prefixes (`set -euo pipefail;`, `cd /dir &&`, `export K=V;`)
/// so `Bash(...)` surfaces the actual command being executed instead of `Bash(set -euo pipefail)`.
pub(super) fn strip_shell_boilerplate(raw: &str) -> String {
    let mut s = safe(raw)
        .replace('\r', " ")
        .replace('\n', "; ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for _ in 0..6 {
        let trimmed = s.trim_start_matches([';', ' ', '&']).trim();
        let lower = trimmed.to_ascii_lowercase();
        let next = if lower.starts_with("set ") {
            if let Some(idx) = trimmed.find(';') {
                Some(&trimmed[idx + 1..])
            } else if let Some(idx) = trimmed.find("&&") {
                Some(&trimmed[idx + 2..])
            } else {
                None
            }
        } else if lower.starts_with("cd ") {
            if let Some(idx) = trimmed.find("&&") {
                Some(&trimmed[idx + 2..])
            } else if let Some(idx) = trimmed.find(';') {
                Some(&trimmed[idx + 1..])
            } else {
                None
            }
        } else if lower.starts_with("export ") {
            if let Some(idx) = trimmed.find(';') {
                Some(&trimmed[idx + 1..])
            } else if let Some(idx) = trimmed.find("&&") {
                Some(&trimmed[idx + 2..])
            } else {
                None
            }
        } else {
            None
        };
        if let Some(rest) = next {
            let rest = rest.trim();
            if !rest.is_empty() {
                s = rest.to_owned();
                continue;
            }
        }
        break;
    }
    s
}

/// Maps internal tool names + titles into crisp AGY-style semantic verbs:
/// `Bash(...)`, `Read(...)`, `Edit(...)`, `Create(...)`, `Search(...)`, `Web(...)`, `MCP(...)`, `Agent(...)`.
pub(super) fn format_tool_marquee(name: &str, title: Option<&str>, summary: &str, max_arg_cells: usize) -> String {
    let raw_title = title.unwrap_or("").trim();
    let lower_name = name.trim().to_ascii_lowercase();
    let (verb, default_prefix): (&str, &[&str]) = match lower_name.as_str() {
        "shell" | "bash" | "run_command" | "exec" => ("Bash", &["Shell ", "Bash ", "shell ", "bash "]),
        "read_file" | "read" | "view_file" | "read_tool_output" => ("Read", &["Read ", "read_file "]),
        "edit_file" | "apply_patch" | "patch" => ("Edit", &["Edit ", "Patch ", "edit_file "]),
        "write_file" | "create_file" => ("Create", &["Write ", "Create ", "write_file "]),
        "grep" | "glob" | "search" | "symbol_search" | "list_dir" | "find" => {
            ("Search", &["Search ", "Grep ", "Glob ", "List ", "Find "])
        }
        "web_fetch" | "web_search" => ("Web", &["Web ", "Fetch ", "Search "]),
        "update_tasks" | "tasks" => ("Tasks", &["Update ", "Tasks "]),
        "ask_question" => ("Ask", &["Ask "]),
        "delegate" | "agent" | "spawn_agent" => ("Agent", &["Agent ", "Delegate "]),
        _ if lower_name.starts_with("mcp__") || lower_name.contains("mcp") => ("MCP", &["MCP "]),
        _ => {
            if let Some(first) = raw_title.split_whitespace().next()
                && matches!(
                    first,
                    "Shell" | "Bash" | "Read" | "Edit" | "Write" | "Search" | "Web" | "MCP" | "Agent" | "Ask"
                )
            {
                let v = match first {
                    "Shell" => "Bash",
                    "Write" => "Create",
                    other => other,
                };
                let rest = raw_title[first.len()..].trim();
                let clean = if v == "Bash" {
                    strip_shell_boilerplate(rest)
                } else {
                    safe(rest).split_whitespace().collect::<Vec<_>>().join(" ")
                };
                let arg = clip(&clean, max_arg_cells.max(12));
                return if arg.is_empty() {
                    v.to_owned()
                } else {
                    format!("{v}({arg})")
                };
            }
            ("", &[])
        }
    };

    let mut body = if !raw_title.is_empty() {
        raw_title.to_owned()
    } else {
        summary.to_owned()
    };
    for p in default_prefix {
        if let Some(rest) = body.strip_prefix(p) {
            body = rest.trim().to_owned();
            break;
        }
    }
    let clean = if verb == "Bash" {
        strip_shell_boilerplate(&body)
    } else {
        safe(&body).split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let arg = clip(&clean, max_arg_cells.max(12));
    if verb.is_empty() {
        if arg.is_empty() {
            safe(name).to_owned()
        } else {
            arg.to_owned()
        }
    } else if arg.is_empty() {
        verb.to_owned()
    } else {
        format!("{verb}({arg})")
    }
}

#[derive(Default)]
pub(super) struct ActivityMarquee {
    items: Vec<ActivityItem>,
    tick: usize,
}

impl ActivityMarquee {
    pub(super) fn has_live(&self) -> bool {
        let now = Instant::now();
        self.items.iter().any(|it| {
            it.status == "running"
                || it.finished.is_some_and(|t| now.saturating_duration_since(t) < DONE_LINGER)
        })
    }

    pub(super) fn prune(&mut self) -> bool {
        let now = Instant::now();
        let before = self.items.len();
        self.items.retain(|it| {
            it.status == "running"
                || it.finished.is_some_and(|t| now.saturating_duration_since(t) < DONE_LINGER)
        });
        self.items.len() != before
    }

    pub(super) fn clear_tools(&mut self) {
        self.items.retain(|it| it.kind != ActivityKind::Tool);
    }

    pub(super) fn clear_all(&mut self) {
        self.items.clear();
    }

    pub(super) fn on_tool_start(&mut self, call_id: Option<&str>, name: &str, title: &str) {
        let key = format!(
            "tool:{}",
            call_id.filter(|s| !s.is_empty()).unwrap_or(title)
        );
        let label = format_tool_marquee(name, Some(title), "", 96);
        if let Some(existing) = self.items.iter_mut().find(|it| it.key == key && it.status == "running") {
            existing.label = label;
            return;
        }
        self.items.push(ActivityItem {
            key,
            kind: ActivityKind::Tool,
            started_clock: clock_hms_now(),
            started: Instant::now(),
            finished: None,
            label,
            detail: String::new(),
            tools_done: 0,
            status: "running",
            elapsed_override: None,
        });
    }

    pub(super) fn on_tool_done(
        &mut self,
        call_id: Option<&str>,
        title: Option<&str>,
        status: crate::progress::ToolStatus,
        elapsed: Duration,
    ) {
        use crate::progress::ToolStatus;
        let st = match status {
            ToolStatus::Succeeded => "done",
            ToolStatus::Partial => "partial",
            ToolStatus::Failed | ToolStatus::Blocked => "failed",
            ToolStatus::Unknown => "done",
        };
        let key_exact = call_id.filter(|s| !s.is_empty()).map(|id| format!("tool:{id}"));
        let idx = key_exact
            .as_deref()
            .and_then(|k| self.items.iter().position(|it| it.key == k && it.status == "running"))
            .or_else(|| {
                title.and_then(|t| {
                    let k = format!("tool:{t}");
                    self.items.iter().position(|it| it.key == k && it.status == "running")
                })
            })
            .or_else(|| {
                self.items
                    .iter()
                    .position(|it| it.kind == ActivityKind::Tool && it.status == "running")
            });
        if let Some(i) = idx {
            let item = &mut self.items[i];
            item.status = st;
            item.finished = Some(Instant::now());
            item.elapsed_override = Some(elapsed.as_secs_f64());
        }
    }

    pub(super) fn sync_agents(&mut self, snapshots: &[crate::engine::Snapshot]) {
        let now = Instant::now();
        let mut active_keys = std::collections::HashSet::new();
        for snap in snapshots {
            let key = format!("agent:{}", snap.id);
            active_keys.insert(key.clone());
            let st: &'static str = match snap.status {
                "running" => "running",
                "done" => "done",
                "cancelled" | "failed" | "error" => "failed",
                _ => "done",
            };
            let phase = snap
                .current_tool
                .as_deref()
                .map(|t| format_tool_marquee(t, Some(t), "", 40))
                .unwrap_or_else(|| snap.phase.to_owned());
            let tail_snip = snap
                .tail
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|l| safe(l).split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            let detail = if tail_snip.is_empty() {
                phase
            } else {
                format!("{phase} · {}", clip(&tail_snip, 36))
            };
            let label = format!("Agent:{} ({})", safe(&snap.role), safe(&snap.model));
            if let Some(item) = self.items.iter_mut().find(|it| it.key == key) {
                let was_running = item.status == "running";
                item.label = label;
                item.detail = detail;
                item.tools_done = snap.tools_done;
                item.elapsed_override = Some(snap.elapsed_secs);
                item.status = st;
                if was_running && st != "running" && item.finished.is_none() {
                    item.finished = Some(now);
                }
            } else if st == "running" {
                self.items.push(ActivityItem {
                    key,
                    kind: ActivityKind::Subagent,
                    started_clock: clock_hms_now(),
                    started: now,
                    finished: None,
                    label,
                    detail,
                    tools_done: snap.tools_done,
                    status: st,
                    elapsed_override: Some(snap.elapsed_secs),
                });
            }
        }
        // Mark disappeared running subagents as done so they linger cleanly for 1.2s.
        for item in &mut self.items {
            if item.kind == ActivityKind::Subagent
                && item.status == "running"
                && !active_keys.contains(&item.key)
            {
                item.status = "done";
                item.finished = Some(now);
            }
        }
    }

    pub(super) fn sync_background<'a>(&mut self, bg: impl Iterator<Item = (&'a str, &'a str, Duration)>) {
        let now = Instant::now();
        let mut active_keys = std::collections::HashSet::new();
        for (id, label, elapsed) in bg {
            let key = format!("bg:{id}");
            active_keys.insert(key.clone());
            let short_id: String = id.chars().take(8).collect();
            let clean = format!("BgTask({} · {})", short_id, safe(label));
            if let Some(item) = self.items.iter_mut().find(|it| it.key == key) {
                item.label = clean;
                item.elapsed_override = Some(elapsed.as_secs_f64());
                item.status = "running";
                item.finished = None;
            } else {
                self.items.push(ActivityItem {
                    key,
                    kind: ActivityKind::Background,
                    started_clock: clock_hms_now(),
                    started: now,
                    finished: None,
                    label: clean,
                    detail: String::new(),
                    tools_done: 0,
                    status: "running",
                    elapsed_override: Some(elapsed.as_secs_f64()),
                });
            }
        }
        for item in &mut self.items {
            if item.kind == ActivityKind::Background
                && item.status == "running"
                && !active_keys.contains(&item.key)
            {
                item.status = "done";
                item.finished = Some(now);
            }
        }
    }

    pub(super) fn advance_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
    }

    #[allow(dead_code)]
    pub(super) fn active_count(&self) -> usize {
        self.items.iter().filter(|it| it.status == "running").count()
    }

    pub(super) fn lines(&self, width: usize, max_rows: usize, color: bool) -> Vec<String> {
        if self.items.is_empty() || width < 18 || max_rows == 0 {
            return Vec::new();
        }
        let now = Instant::now();
        let mut visible: Vec<&ActivityItem> = self
            .items
            .iter()
            .filter(|it| {
                it.status == "running"
                    || it.finished.is_some_and(|t| now.saturating_duration_since(t) < DONE_LINGER)
            })
            .collect();
        if visible.is_empty() {
            return Vec::new();
        }
        // Running subagents & background jobs first, then running tools, then recently completed.
        visible.sort_by_key(|it| {
            (
                it.status != "running",
                match it.kind {
                    ActivityKind::Subagent => 0,
                    ActivityKind::Background => 1,
                    ActivityKind::Tool => 2,
                },
            )
        });

        let total = visible.len();
        let show_more = total > max_rows;
        let slot_count = if show_more && max_rows >= 2 {
            max_rows - 1
        } else {
            max_rows.min(total)
        };
        let spin = SPINNER[self.tick % SPINNER.len()];
        let mut out = Vec::with_capacity(slot_count + usize::from(show_more));

        for item in visible.into_iter().take(slot_count) {
            let elapsed_s = item
                .elapsed_override
                .unwrap_or_else(|| now.saturating_duration_since(item.started).as_secs_f64());
            let time_str = if elapsed_s >= 1.0 {
                format!("{elapsed_s:.1}s")
            } else {
                format!("{}ms", (elapsed_s * 1000.0) as u64)
            };
            let (glyph, g_style, state_word, s_style) = match item.status {
                "running" => (spin, "1;36", "running", "36"),
                "partial" => ("!", "1;33", "partial", "33"),
                "failed" => ("✗", "1;31", "failed", "31"),
                _ => ("✓", "1;32", "done", "32"),
            };
            let mut right_plain = String::new();
            if item.kind == ActivityKind::Subagent && item.tools_done > 0 {
                right_plain.push_str(&format!("{} tools · ", item.tools_done));
            }
            right_plain.push_str(&format!("{time_str} · {state_word}"));

            let mut show_clock = true;
            let mut prefix_plain = format!("  {glyph} [{}] ", item.started_clock);
            if prefix_plain.width() + right_plain.width() + 10 > width {
                right_plain = format!("{time_str} · {state_word}");
            }
            if prefix_plain.width() + right_plain.width() + 10 > width {
                right_plain = time_str.clone();
            }
            if prefix_plain.width() + right_plain.width() + 8 > width {
                show_clock = false;
                prefix_plain = format!("  {glyph} ");
            }
            let reserved = prefix_plain.width() + right_plain.width() + 1;
            let body_budget = width.saturating_sub(reserved).max(4);
            let body_full = if item.detail.is_empty() {
                item.label.clone()
            } else {
                format!("{} · {}", item.label, item.detail)
            };
            let body_clipped = inline_clip(&body_full, body_budget).to_owned();
            let used = prefix_plain.width() + body_clipped.width() + right_plain.width();
            let gap = width.saturating_sub(used).max(1);

            if color {
                let g = styled(glyph, g_style, true);
                let body_styled = if item.status == "running" {
                    body_clipped
                } else {
                    styled(&body_clipped, "2", true)
                };
                let right_styled = styled(&right_plain, s_style, true);
                let row = if show_clock {
                    let clk = styled(&format!("[{}]", item.started_clock), "2", true);
                    format!("  {g} {clk} {body_styled}{}{right_styled}", " ".repeat(gap))
                } else {
                    format!("  {g} {body_styled}{}{right_styled}", " ".repeat(gap))
                };
                out.push(row);
            } else {
                let row = format!(
                    "{prefix_plain}{body_clipped}{}{right_plain}",
                    " ".repeat(gap)
                );
                out.push(inline_clip(&row, width).to_owned());
            }
        }
        if show_more && out.len() < max_rows {
            let extra = format!("  … +{} active (Ctrl+A 看板)", total - slot_count);
            out.push(styled(inline_clip(&extra, width), "2", color));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_boilerplate_prefix_is_stripped_for_crisp_marquee() {
        assert_eq!(
            strip_shell_boilerplate("set -euo pipefail\ncd /home/ubuntu/repo && git push origin v0.37.0"),
            "git push origin v0.37.0"
        );
        assert_eq!(
            format_tool_marquee(
                "shell",
                Some("Shell set -o pipefail; export FOO=1; cargo test --lib"),
                "",
                60
            ),
            "Bash(cargo test --lib)"
        );
        assert_eq!(
            format_tool_marquee("read_file", Some("Read src/voice.rs"), "", 60),
            "Read(src/voice.rs)"
        );
        assert_eq!(
            format_tool_marquee("edit_file", Some("Edit src/terminal/input.rs"), "", 60),
            "Edit(src/terminal/input.rs)"
        );
    }

    #[test]
    fn live_activity_marquee_renders_running_tools_agents_and_overflow_cleanly() {
        let mut m = ActivityMarquee::default();
        m.on_tool_start(Some("c1"), "shell", "Shell set -euo pipefail; cargo build --release");
        m.sync_agents(&[crate::engine::Snapshot {
            id: 1,
            role: "QA-Reviewer".into(),
            model: "6.3-astra".into(),
            phase: "tool",
            current_tool: Some("read_file".into()),
            tools_done: 3,
            elapsed_secs: 14.2,
            status: "running",
            tail: "inspecting src/voice.rs".into(),
        }]);
        m.sync_background(std::iter::once((
            "abcdef123456",
            "gh run watch",
            Duration::from_secs(25),
        )));
        let lines = m.lines(100, 4, true);
        assert_eq!(lines.len(), 3);
        let plain: Vec<String> = lines.iter().map(|l| strip_ansi_line(l)).collect();
        assert!(plain[0].contains("Agent:QA-Reviewer (6.3-astra)") && plain[0].contains("3 tools") && plain[0].contains("running"), "{plain:?}");
        assert!(plain[1].contains("BgTask(abcdef12") && plain[1].contains("running"), "{plain:?}");
        assert!(plain[2].contains("Bash(cargo build --release)") && plain[2].contains("running"), "{plain:?}");
        for p in &plain {
            assert!(p.width() <= 100, "overflowed 100 cols: {p:?}");
        }
        // Narrow 42-col terminal never overflows
        for l in m.lines(42, 2, false) {
            assert!(l.width() <= 42, "overflowed 42 cols: {l:?}");
        }
    }
}
