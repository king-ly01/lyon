use super::*;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DONE_LINGER: Duration = Duration::from_millis(1200);
const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

// Same cell measure as `inline_clip` (ambiguous-width glyphs such as `·` count as 2),
// so a row budgeted to exactly `width` is never clipped by the final pass.
fn cjk_cells(s: &str) -> usize {
    s.width_cjk().max(s.width())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActivityKind {
    Tool,
    Subagent,
    Background,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ActivityItem {
    pub(super) key: String,
    pub(super) kind: ActivityKind,
    /// Raw tool name for `Tool` rows (empty otherwise); lets `lines` hide wrapper tools.
    pub(super) tool_name: String,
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
        "delegate" | "orchestrate" | "agent" | "spawn_agent" => {
            ("Agent", &["Agent ", "Delegate ", "Orchestrate "])
        }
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
    // Turn-persistent subagent bookkeeping: survives `prune()` and is only reset by
    // `clear_tools()` / `clear_all()` so counts stay visible while the parent synthesizes.
    subagent_done_keys: std::collections::HashSet<String>,
    subagent_failed_keys: std::collections::HashSet<String>,
    subagent_seen_keys: std::collections::HashSet<String>,
    subagent_tools_by_key: std::collections::HashMap<String, usize>,
    subagent_queued: usize,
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
        let mut removed = Vec::new();
        self.items.retain(|it| {
            let keep = it.status == "running"
                || it.finished.is_some_and(|t| now.saturating_duration_since(t) < DONE_LINGER);
            if !keep {
                removed.push(it.key.clone());
            }
            keep
        });
        self.items.len() != before
    }

    fn clear_subagents(&mut self) {
        self.subagent_done_keys.clear();
        self.subagent_failed_keys.clear();
        self.subagent_seen_keys.clear();
        self.subagent_tools_by_key.clear();
        self.subagent_queued = 0;
    }

    pub(super) fn clear_tools(&mut self) {
        // Tools and subagents belong to the finished turn; background jobs span turns.
        self.items.retain(|it| it.kind == ActivityKind::Background);
        self.clear_subagents();
    }

    pub(super) fn clear_all(&mut self) {
        self.items.clear();
        self.clear_subagents();
    }

    /// True while the turn still has anything subagent-related to show: a live row, queued
    /// work, or finished agents whose counts must persist until the turn ends.
    pub(super) fn has_subagents(&self) -> bool {
        self.subagent_queued > 0
            || !self.subagent_done_keys.is_empty()
            || !self.subagent_failed_keys.is_empty()
            || self
                .items
                .iter()
                .any(|it| it.kind == ActivityKind::Subagent && it.status == "running")
    }

    /// `(running, queued, done, failed)` for this turn's subagents.
    pub(super) fn subagent_counts(&self) -> (usize, usize, usize, usize) {
        let running = self
            .items
            .iter()
            .filter(|it| it.kind == ActivityKind::Subagent && it.status == "running")
            .count();
        (
            running,
            self.subagent_queued,
            self.subagent_done_keys.len(),
            self.subagent_failed_keys.len(),
        )
    }

    /// Compact persistent badge for the bottom status bar (e.g. `子代理 2运行·3完成` /
    /// `agents 2 run·3 done`). Zero-valued queued/failed parts are omitted.
    pub(super) fn subagent_summary_badge(&self) -> Option<String> {
        if !self.has_subagents() {
            return None;
        }
        let (running, queued, done, failed) = self.subagent_counts();
        let mut parts: Vec<String> = Vec::with_capacity(4);
        if crate::i18n::current() == crate::i18n::Lang::En {
            if running > 0 {
                parts.push(format!("{running} run"));
            }
            if queued > 0 {
                parts.push(format!("{queued} queued"));
            }
            if done > 0 {
                parts.push(format!("{done} done"));
            }
            if failed > 0 {
                parts.push(format!("{failed} failed"));
            }
            (!parts.is_empty()).then(|| format!("agents {}", parts.join("·")))
        } else {
            if running > 0 {
                parts.push(format!("{running}运行"));
            }
            if queued > 0 {
                parts.push(format!("{queued}排队"));
            }
            if done > 0 {
                parts.push(format!("{done}完成"));
            }
            if failed > 0 {
                parts.push(format!("{failed}失败"));
            }
            (!parts.is_empty()).then(|| format!("子代理 {}", parts.join("·")))
        }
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
            tool_name: name.trim().to_ascii_lowercase(),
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
        let idx = if let Some(id) = call_id.filter(|s| !s.is_empty()) {
            let k = format!("tool:{id}");
            self.items.iter().position(|it| {
                it.key == k && it.kind == ActivityKind::Tool && it.status == "running"
            })
        } else {
            title.and_then(|t| {
                let k = format!("tool:{t}");
                self.items.iter().position(|it| {
                    it.key == k && it.kind == ActivityKind::Tool && it.status == "running"
                })
            })
        };
        if let Some(i) = idx {
            let item = &mut self.items[i];
            item.status = st;
            item.finished = Some(Instant::now());
            item.elapsed_override = Some(elapsed.as_secs_f64());
        }
    }
    /// Reconciles this turn's subagent snapshots into live rows plus turn-persistent
    /// counts. Returns `true` when anything on screen may have changed.
    pub(super) fn sync_agents(
        &mut self,
        snapshots: &[crate::engine::Snapshot],
        queued: usize,
    ) -> bool {
        let now = Instant::now();
        let before = self.items.clone();
        let done_before = self.subagent_done_keys.clone();
        let failed_before = self.subagent_failed_keys.clone();
        let mut active_keys = std::collections::HashSet::new();
        self.subagent_queued = queued;
        for snap in snapshots {
            let key = format!("agent:{}", snap.id);
            active_keys.insert(key.clone());
            let st: &'static str = match snap.status.as_str() {
                "running" => "running",
                "done" => "done",
                "partial" => "partial",
                "cancelled" | "failed" | "error" => "failed",
                _ => "failed",
            };
            match snap.status.as_str() {
                "running" => {
                    self.subagent_done_keys.remove(&key);
                    self.subagent_failed_keys.remove(&key);
                }
                "done" => {
                    self.subagent_failed_keys.remove(&key);
                    self.subagent_done_keys.insert(key.clone());
                }
                "partial" | "cancelled" | "failed" | "error" => {
                    self.subagent_done_keys.remove(&key);
                    self.subagent_failed_keys.insert(key.clone());
                }
                _ => {
                    self.subagent_done_keys.remove(&key);
                    self.subagent_failed_keys.insert(key.clone());
                }
            }
            self.subagent_tools_by_key.insert(key.clone(), snap.tools_done);
            let phase = snap
                .current_tool
                .as_deref()
                .map(|t| format_tool_marquee(t, Some(t), "", 40))
                .unwrap_or_else(|| snap.phase.clone());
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
            let label = format!("#{} [{}] ({})", snap.id, safe(&snap.role), safe(&snap.model));
            let first_seen = self.subagent_seen_keys.insert(key.clone());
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
                    tool_name: String::new(),
                    started_clock: clock_hms_now(),
                    started: now,
                    finished: None,
                    label,
                    detail,
                    tools_done: snap.tools_done,
                    status: st,
                    elapsed_override: Some(snap.elapsed_secs),
                });
            } else if first_seen {
                // Fast-finishing subagent first observed in a terminal state: still give it
                // a lingering row so it is never silently dropped from the live view.
                self.items.push(ActivityItem {
                    key,
                    kind: ActivityKind::Subagent,
                    tool_name: String::new(),
                    started_clock: clock_hms_now(),
                    started: now,
                    finished: Some(now),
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
                self.subagent_done_keys.insert(item.key.clone());
            }
        }
        before.iter().zip(&self.items).any(|(a, b)| {
            a != b && (a.label != b.label || a.detail != b.detail || a.status != b.status || a.tools_done != b.tools_done)
        })
            || before.len() != self.items.len()
            || done_before != self.subagent_done_keys
            || failed_before != self.subagent_failed_keys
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
                    tool_name: String::new(),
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
        if width < 18 || max_rows == 0 {
            return Vec::new();
        }
        let (sub_running, sub_queued, sub_done, sub_failed) = self.subagent_counts();
        let has_sub_header = self.has_subagents() && max_rows >= 1;
        if self.items.is_empty() && !has_sub_header {
            return Vec::new();
        }
        let now = Instant::now();
        // While subagents are in play, hide the parent's wrapper tool rows (`delegate`,
        // `orchestrate`, ...) so the real per-agent rows get the full slot budget.
        let wrapper_tool = |it: &ActivityItem| {
            it.kind == ActivityKind::Tool
                && has_sub_header
                && matches!(
                    it.tool_name.as_str(),
                    "delegate" | "orchestrate" | "spawn_agent" | "subagent"
                )
        };
        let mut visible: Vec<&ActivityItem> = self
            .items
            .iter()
            .filter(|it| {
                !wrapper_tool(it)
                    && (it.status == "running"
                        || it.finished.is_some_and(|t| now.saturating_duration_since(t) < DONE_LINGER))
            })
            .collect();
        if visible.is_empty() && !has_sub_header {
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
        let sub_tools: usize = if !self.subagent_tools_by_key.is_empty() {
            self.subagent_tools_by_key.values().sum()
        } else {
            self.items
                .iter()
                .filter(|it| it.kind == ActivityKind::Subagent)
                .map(|it| it.tools_done)
                .sum()
        };
        let rows_for_items = if has_sub_header { max_rows - 1 } else { max_rows };
        let show_more = total > rows_for_items && rows_for_items >= 2;
        let slot_count = if show_more {
            rows_for_items - 1
        } else {
            rows_for_items.min(total)
        };
        let spin = SPINNER[self.tick % SPINNER.len()];
        let mut out = Vec::with_capacity(
            usize::from(has_sub_header) + slot_count + usize::from(show_more),
        );
        if has_sub_header {
            let is_en = crate::i18n::current() == crate::i18n::Lang::En;
            let mut parts: Vec<String> = Vec::with_capacity(6);
            if is_en {
                parts.push(format!("{sub_running} running"));
                if sub_queued > 0 {
                    parts.push(format!("{sub_queued} queued"));
                }
                parts.push(format!("{sub_done} done"));
                if sub_failed > 0 {
                    parts.push(format!("{sub_failed} failed"));
                }
                if sub_tools > 0 {
                    parts.push(format!("{sub_tools} tools"));
                }
                parts.push("Ctrl+A".to_owned());
            } else {
                parts.push(format!("{sub_running} 运行中"));
                if sub_queued > 0 {
                    parts.push(format!("{sub_queued} 排队"));
                }
                parts.push(format!("{sub_done} 已完成"));
                if sub_failed > 0 {
                    parts.push(format!("{sub_failed} 失败"));
                }
                if sub_tools > 0 {
                    parts.push(format!("{sub_tools} 工具调用"));
                }
                parts.push("Ctrl+A 看板".to_owned());
            }
            let hdr_plain = format!(
                "  ▸ {} · {}",
                if is_en { "Subagents" } else { "子代理" },
                parts.join(" · ")
            );
            out.push(styled(inline_clip(&hdr_plain, width), "1;36", color));
        }

        let overflow_running = visible.iter().skip(slot_count)
            .filter(|it| it.status == "running").count();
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
            if cjk_cells(&prefix_plain) + cjk_cells(&right_plain) + 10 > width {
                right_plain = format!("{time_str} · {state_word}");
            }
            if cjk_cells(&prefix_plain) + cjk_cells(&right_plain) + 10 > width {
                right_plain = time_str.clone();
            }
            if cjk_cells(&prefix_plain) + cjk_cells(&right_plain) + 8 > width {
                show_clock = false;
                prefix_plain = format!("  {glyph} ");
            }
            let reserved = cjk_cells(&prefix_plain) + cjk_cells(&right_plain) + 1;
            let body_budget = width.saturating_sub(reserved).max(4);
            let body_full = if item.detail.is_empty() {
                item.label.clone()
            } else {
                format!("{} · {}", item.label, item.detail)
            };
            let body_clipped = inline_clip(&body_full, body_budget).to_owned();
            let used = cjk_cells(&prefix_plain) + cjk_cells(&body_clipped) + cjk_cells(&right_plain);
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
        if show_more && overflow_running > 0 && out.len() < max_rows {
            let extra = format!("  … +{overflow_running} active (Ctrl+A 看板)",);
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
            phase: "tool".into(),
            current_tool: Some("read_file".into()),
            tools_done: 3,
            elapsed_secs: 14.2,
            status: "running".into(),
            tail: "inspecting src/voice.rs".into(),
        }], 0);
        m.sync_background(std::iter::once((
            "abcdef123456",
            "gh run watch",
            Duration::from_secs(25),
        )));
        let lines = m.lines(100, 4, true);
        assert_eq!(lines.len(), 4);
        let plain: Vec<String> = lines.iter().map(|l| strip_ansi_line(l)).collect();
        assert!(
            (plain[0].contains("子代理") || plain[0].contains("Subagents"))
                && plain[0].contains("1")
                && plain[0].contains("3"),
            "missing live subagent summary header: {plain:?}"
        );
        assert!(plain[1].contains("#1 [QA-Reviewer] (6.3-astra)") && plain[1].contains("3 tools") && plain[1].contains("running"), "{plain:?}");
        assert!(plain[2].contains("BgTask(abcdef12") && plain[2].contains("running"), "{plain:?}");
        assert!(plain[3].contains("Bash(cargo build --release)") && plain[3].contains("running"), "{plain:?}");
        for max_r in [1usize, 2, 3] {
            assert!(m.lines(80, max_r, false).len() <= max_r);
        }
        for p in &plain {
            assert!(p.width() <= 100, "overflowed 100 cols: {p:?}");
        }
        // Narrow 42-col terminal never overflows
        for l in m.lines(42, 2, false) {
            assert!(l.width() <= 42, "overflowed 42 cols: {l:?}");
        }
    }

    #[test]
    fn tri12_overflow_counts_only_unshown_running_items() {
        let mut m = ActivityMarquee::default();
        m.on_tool_start(Some("r1"), "read_file", "Read src/a.rs");
        m.on_tool_start(Some("r2"), "read_file", "Read src/b.rs");
        m.on_tool_start(Some("r3"), "read_file", "Read src/c.rs");
        m.on_tool_done(Some("r1"), None, crate::progress::ToolStatus::Succeeded, Duration::from_millis(300));
        m.on_tool_done(Some("r2"), None, crate::progress::ToolStatus::Succeeded, Duration::from_millis(400));

        let plain: Vec<String> = m.lines(100, 2, false);
        assert_eq!(plain.len(), 1, "overflow hint is suppressed, so only the running slot is shown: {plain:?}");
        assert!(plain[0].contains("Read(src/c.rs)") && plain[0].contains("running"), "{plain:?}");
        assert!(
            !plain.iter().any(|l| l.contains("active")),
            "finished items must not be counted as active overflow: {plain:?}"
        );

        let single = m.lines(100, 1, false);
        assert_eq!(single.len(), 1, "{single:?}");
        assert!(single[0].contains("Read(src/c.rs)") && single[0].contains("running"), "{single:?}");

        m.advance_tick();
        let wide = m.lines(100, 3, false);
        assert_eq!(wide.len(), 3, "{wide:?}");
        assert!(wide[0].contains("running") && wide[1].contains("done") && wide[2].contains("done"), "{wide:?}");
    }

    #[test]
    fn tri12_overflow_counts_all_when_everything_is_running() {
        let mut m = ActivityMarquee::default();
        for i in 1..=4 {
            m.on_tool_start(Some(&format!("w{i}")), "read_file", &format!("Read src/{i}.rs"));
        }
        for (rows, expect) in [(4usize, None), (3, Some(2)), (2, Some(3))] {
            let plain = m.lines(100, rows, false);
            assert_eq!(plain.len(), rows, "rows={rows}: {plain:?}");
            match expect {
                Some(n) => assert!(
                    plain.last().unwrap().contains(&format!("+{n} active")),
                    "rows={rows}: {plain:?}"
                ),
                None => assert!(
                    !plain.iter().any(|l| l.contains("active")),
                    "rows={rows}: {plain:?}"
                ),
            }
            assert!(plain.iter().filter(|l| l.contains("running")).count() >= rows - 1, "rows={rows}: {plain:?}");
        }
    }

    #[test]
    fn tri12_cjk_ambiguous_cells_keep_state_word_within_100_cols() {
        let mut m = ActivityMarquee::default();
        for i in 1..=3 {
            m.on_tool_start(Some(&format!("d{i}")), "read_file", &format!("Read src/{i}.rs"));
        }
        for color in [false, true] {
            for rows in [1usize, 2, 3] {
                let lines = m.lines(100, rows, color);
                assert_eq!(lines.len(), rows, "rows={rows}: {lines:?}");
                for l in &lines {
                    let plain = strip_ansi_line(l);
                    assert!(cjk_cells(&plain) <= 100 && plain.width() <= 100, "overflowed 100 cols: {plain:?}");
                    if plain.contains("running") {
                        assert!(plain.ends_with("running"), "state word clipped at 100 cols: {plain:?}");
                    }
                }
            }
        }
        let two = m.lines(100, 2, false);
        assert!(two[1].contains("+2 active"), "{two:?}");
    }

    fn snapshot(id: u64, status: &'static str, tools_done: usize) -> crate::engine::Snapshot {
        crate::engine::Snapshot {
            id,
            role: "QA-Reviewer".into(),
            model: "6.3-astra".into(),
            phase: if status == "running" { "tool" } else { "finished" }.to_owned(),
            current_tool: None,
            tools_done,
            elapsed_secs: 1.0,
            status: status.to_owned(),
            tail: String::new(),
        }
    }

    fn plain_lines(lines: &[String]) -> Vec<String> {
        lines.iter().map(|line| strip_ansi_line(line)).collect()
    }

    #[test]
    fn round46_four_agents_finish_once() {
        let mut m = ActivityMarquee::default();
        let mut rows = (1..=4).map(|id| snapshot(id, "running", 1)).collect::<Vec<_>>();
        m.sync_agents(&rows, 0);
        for i in [3, 0, 2, 1] {
            rows[i] = snapshot(i as u64 + 1, "done", 2);
            m.sync_agents(&rows, 0);
        }
        m.sync_agents(&rows, 0);
        let lines = plain_lines(&m.lines(120, 3, false));
        assert!(lines[0].contains("4 已完成") || lines[0].contains("4 done"), "{lines:?}");
        assert!(lines[0].contains("8 工具调用") || lines[0].contains("8 tools"), "{lines:?}");
        m.clear_tools();
        m.sync_agents(&[], 0);
        assert!(m.items.is_empty());
    }

    #[test]
    fn subagent_counts_and_tools_reset_when_the_turn_ends() {
        let mut m = ActivityMarquee::default();
        m.sync_agents(&[snapshot(1, "running", 3), snapshot(2, "running", 5)], 0);
        let live = plain_lines(&m.lines(120, 4, false));
        assert!(
            live[0].contains("2 运行中") || live[0].contains("2 running"),
            "{live:?}"
        );
        assert!(
            live[0].contains("8 工具调用") || live[0].contains("8 tools"),
            "{live:?}"
        );

        m.sync_agents(&[snapshot(1, "done", 3), snapshot(2, "done", 5)], 0);
        let done = plain_lines(&m.lines(120, 4, false));
        assert!(
            (done[0].contains("2 已完成") && done[0].contains("8 工具调用"))
                || (done[0].contains("2 done") && done[0].contains("8 tools")),
            "{done:?}"
        );

        m.clear_tools();
        assert!(m.items.iter().all(|it| it.kind != ActivityKind::Subagent));
        m.sync_agents(&[], 0);

        m.on_tool_start(Some("next-1"), "shell", "Shell cargo test");
        let tool_only = plain_lines(&m.lines(120, 3, false));
        assert!(
            !tool_only
                .iter()
                .any(|line| line.contains("子代理") || line.contains("Subagents")),
            "stale subagent summary leaked into a later turn: {tool_only:?}"
        );

        m.sync_agents(&[snapshot(1, "running", 1)], 0);
        let next = plain_lines(&m.lines(120, 4, false));
        assert!(
            (next[0].contains("1 运行中")
                && next[0].contains("0 已完成")
                && next[0].contains("1 工具调用"))
                || (next[0].contains("1 running")
                    && next[0].contains("0 done")
                    && next[0].contains("1 tools")),
            "new turn inherited stale subagent counters: {next:?}"
        );
    }

    #[test]
    fn subagent_header_names_the_existing_board_shortcut() {
        let mut m = ActivityMarquee::default();
        m.sync_agents(&[snapshot(1, "running", 0)], 0);
        {
            let _guard = crate::i18n::scoped(crate::i18n::Lang::ZhCn);
            let lines = plain_lines(&m.lines(120, 3, false));
            assert!(lines[0].contains("Ctrl+A"), "{lines:?}");
            assert!(!lines[0].contains("Ctrl+B"), "{lines:?}");
        }
        {
            let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
            let lines = plain_lines(&m.lines(120, 3, false));
            assert!(lines[0].contains("Ctrl+A"), "{lines:?}");
            assert!(!lines[0].contains("Ctrl+B"), "{lines:?}");
        }
    }

    #[test]
    fn tool_end_without_call_id_does_not_complete_an_unrelated_tool() {
        use crate::progress::ToolStatus;
        let mut m = ActivityMarquee::default();
        m.on_tool_start(Some("c1"), "shell", "Shell sleep 5");
        m.on_tool_start(Some("c2"), "shell", "Shell echo done");
        m.on_tool_done(None, Some("echo done"), ToolStatus::Succeeded, Duration::from_millis(50));
        let c1 = m.items.iter().find(|it| it.key == "tool:c1").expect("c1");
        assert_eq!(c1.status, "running", "a call_id-less end completed an unrelated tool");
        let c2 = m.items.iter().find(|it| it.key == "tool:c2").expect("c2");
        assert_eq!(c2.status, "running", "call_id-less end should not guess between running tools");

        m.on_tool_done(Some("c2"), Some("echo done"), ToolStatus::Succeeded, Duration::from_millis(50));
        let c1 = m.items.iter().find(|it| it.key == "tool:c1").expect("c1");
        let c2 = m.items.iter().find(|it| it.key == "tool:c2").expect("c2");
        assert_eq!(c1.status, "running");
        assert_eq!(c2.status, "done");

        m.on_tool_start(None, "shell", "Shell check");
        m.on_tool_done(None, Some("Shell check"), ToolStatus::Succeeded, Duration::from_millis(10));
        assert!(m
            .items
            .iter()
            .any(|it| it.key == "tool:Shell check" && it.status == "done"));
    }

    #[test]
    fn new_turn_before_lingering_rows_expire_excludes_stale_subagent_totals_and_tools() {
        let mut m = ActivityMarquee::default();
        m.sync_agents(&[snapshot(1, "running", 3), snapshot(2, "running", 5)], 0);
        m.sync_agents(&[snapshot(1, "done", 3), snapshot(2, "done", 5)], 0);
        m.clear_tools();

        // The next turn's #1 starts before the previous turn's #1 and #2 rows expire.
        m.sync_agents(&[snapshot(1, "running", 1)], 0);
        let lines = plain_lines(&m.lines(120, 4, false));
        assert!(
            (lines[0].contains("1 运行中")
                && lines[0].contains("0 已完成")
                && lines[0].contains("1 工具调用"))
                || (lines[0].contains("1 running")
                    && lines[0].contains("0 done")
                    && lines[0].contains("1 tools")),
            "new turn counted lingering prior subagents: {lines:?}"
        );
    }

    fn running(id: u64, tool: Option<&str>, tools: usize) -> crate::engine::Snapshot {
        crate::engine::Snapshot {
            id,
            role: "Builder".into(),
            model: "local".into(),
            phase: "tool".into(),
            current_tool: tool.map(str::to_owned),
            tools_done: tools,
            elapsed_secs: 3.5,
            status: "running".into(),
            tail: "step 2/3\n".into(),
        }
    }

    #[test]
    fn fast_finished_subagent_is_not_dropped_on_first_sync() {
        let mut m = ActivityMarquee::default();
        m.sync_agents(&[snapshot(1, "done", 4)], 0);
        let lines = plain_lines(&m.lines(100, 3, false));
        assert!(lines.iter().any(|l| l.contains("#1 [QA-Reviewer]")), "{lines:?}");
        assert_eq!(m.subagent_counts(), (0, 0, 1, 0));

        let mut m = ActivityMarquee::default();
        m.sync_agents(&[snapshot(2, "failed", 1)], 0);
        let lines = plain_lines(&m.lines(100, 3, false));
        assert!(lines.iter().any(|l| l.contains("#2 [QA-Reviewer]")), "{lines:?}");
        assert_eq!(m.subagent_counts(), (0, 0, 0, 1));
    }

    #[test]
    fn failed_and_cancelled_are_counted_separately_from_done() {
        let mut m = ActivityMarquee::default();
        m.sync_agents(
            &[
                snapshot(1, "done", 1),
                snapshot(2, "failed", 1),
                snapshot(3, "cancelled", 1),
                snapshot(4, "error", 1),
            ],
            0,
        );
        assert_eq!(m.subagent_counts(), (0, 0, 1, 3));
        let mut rows = vec![
            snapshot(1, "done", 1),
            snapshot(2, "running", 1),
            snapshot(3, "cancelled", 1),
            snapshot(4, "error", 1),
        ];
        rows[1] = snapshot(2, "done", 2);
        m.sync_agents(&rows, 0);
        assert_eq!(m.subagent_counts(), (0, 0, 2, 2));
        let lines = plain_lines(&m.lines(100, 6, false));
        assert!(lines[0].contains("2 失败") || lines[0].contains("2 failed"), "{lines:?}");
    }

    #[test]
    fn queued_count_shows_in_header_and_badge() {
        let mut m = ActivityMarquee::default();
        m.sync_agents(&[snapshot(1, "running", 2)], 3);
        let lines = plain_lines(&m.lines(100, 4, false));
        assert!(
            (lines[0].contains("3 排队") && lines[0].contains("1 运行中"))
                || (lines[0].contains("3 queued") && lines[0].contains("1 running")),
            "{lines:?}"
        );
        let badge = m.subagent_summary_badge().unwrap();
        assert!(
            badge == "子代理 1运行·3排队" || badge == "agents 1 run·3 queued",
            "{badge}"
        );
        m.clear_tools();
        assert!(m.subagent_summary_badge().is_none());
    }

    #[test]
    fn counts_persist_after_done_linger_until_turn_ends() {
        let mut m = ActivityMarquee::default();
        m.sync_agents(&[snapshot(1, "running", 1), snapshot(2, "running", 1)], 0);
        m.sync_agents(&[snapshot(1, "done", 2), snapshot(2, "failed", 1)], 0);
        for it in &mut m.items {
            it.finished = Some(Instant::now() - DONE_LINGER - Duration::from_millis(50));
        }
        assert!(m.prune());
        assert!(m.items.is_empty());
        assert!(m.has_subagents());
        assert_eq!(m.subagent_counts(), (0, 0, 1, 1));
        let lines = plain_lines(&m.lines(100, 4, false));
        assert_eq!(lines.len(), 1, "header alone after rows expire: {lines:?}");
        assert!(lines[0].contains("Ctrl+A"), "{lines:?}");
        m.clear_tools();
        assert!(!m.has_subagents());
        assert!(m.lines(100, 4, false).is_empty());
    }

    #[test]
    fn single_row_budget_still_renders_subagent_header() {
        let mut m = ActivityMarquee::default();
        m.sync_agents(&[running(1, Some("read_file"), 3)], 0);
        let lines = plain_lines(&m.lines(80, 1, false));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("子代理") || lines[0].contains("Subagents"), "{lines:?}");
        assert!(lines[0].contains("3 tools") || lines[0].contains("3 工具调用"), "{lines:?}");
    }

    #[test]
    fn wrapper_tools_do_not_duplicate_subagent_rows() {
        for wrapper in ["subagent", "delegate", "orchestrate", "spawn_agent"] {
            let mut m = ActivityMarquee::default();
            m.on_tool_start(Some("w"), wrapper, "Agent run review");
            m.sync_agents(&[running(1, Some("read_file"), 2)], 0);
            let lines = plain_lines(&m.lines(100, 6, false));
            assert_eq!(lines.len(), 2, "{wrapper}: {lines:?}");
            assert!(lines[1].contains("#1 [Builder]") && lines[1].contains("Read(read_file)"), "{lines:?}");
            assert!(lines[1].contains("2 tools") || lines[1].contains("2 工具"), "{lines:?}");
            assert!(lines[1].contains("step 2/3"), "{lines:?}");
            assert!(
                !lines.iter().any(|l| l.contains("run review")),
                "{wrapper} wrapper row leaked: {lines:?}"
            );
            // Other parent tools still render alongside.
            let mut m = ActivityMarquee::default();
            m.on_tool_start(Some("w"), "shell", "Shell cargo test");
            m.sync_agents(&[running(1, None, 0)], 0);
            assert_eq!(m.lines(100, 6, false).len(), 3);
        }
        assert_eq!(
            format_tool_marquee("orchestrate", Some("Orchestrate pipeline"), "", 60),
            "Agent(pipeline)"
        );
        assert_eq!(format_tool_marquee("orchestrate", None, "run tests", 60), "Agent(run tests)");
    }

    #[test]
    fn partial_subagent_counts_as_failed_not_done() {
        let mut m = ActivityMarquee::default();
        let snap = crate::engine::Snapshot {
            id: 99,
            role: "verify".into(),
            model: "glm-5.4".into(),
            phase: "partial".into(),
            current_tool: None,
            tools_done: 3,
            elapsed_secs: 2.1,
            status: "partial".into(),
            tail: "verification failed".into(),
        };
        m.sync_agents(&[snap], 0);
        assert_eq!(m.subagent_counts(), (0, 0, 0, 1));
        let lines = m.lines(100, 4, false);
        let joined = lines.join("\n");
        assert!(joined.contains("1 失败") || joined.contains("1 failed"), "header missing failed count for partial: {joined}");
        assert!(joined.contains("partial"), "row should render partial state, not done: {joined}");
    }
}
