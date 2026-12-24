use super::*;

pub(super) struct ToolDetail {
    pub(super) title: Option<String>,
    pub(super) summary: String,
    pub(super) status: crate::progress::ToolStatus,
    pub(super) elapsed: std::time::Duration,
    pub(super) preview: Vec<String>,
}

pub(super) fn tool_time(elapsed: std::time::Duration) -> String {
    if elapsed.as_secs() > 0 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else {
        format!("{}ms", elapsed.as_millis())
    }
}

fn format_tool_title(title: &str, width: usize, verbose: bool) -> String {
    let clean = safe(title)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if verbose {
        return clean;
    }
    let budget = width.saturating_sub(3).max(20);
    clip(&clean, budget).to_owned()
}

impl ToolDetail {
    /// Option A (AGY-surpassing inline execution marquee): renders every tool call as
    /// a crisp 1-line semantic event (`● Bash(cargo test)  ✓ 42ms`), showing up to 3
    /// concise diagnostic lines ONLY when partial or failed.
    pub(super) fn show_marquee(&self, out: &mut Screen<impl Write>, name: &str) -> io::Result<()> {
        use crate::progress::ToolStatus;
        let (dot, mark, palette) = match self.status {
            ToolStatus::Succeeded => ('●', '✓', 7),
            ToolStatus::Partial => ('!', '!', 8),
            ToolStatus::Unknown => ('●', '?', 1),
            ToolStatus::Failed | ToolStatus::Blocked => ('✗', '✗', 9),
        };
        let time = tool_time(self.elapsed);
        let max_arg = out.width.saturating_sub(24).clamp(16, 120);
        let headline = activity::format_tool_marquee(
            name,
            self.title.as_deref(),
            &self.summary,
            max_arg,
        );
        let badge = format!("{mark} {time}");
        let colors = ColorTier::detect(out.color);
        let row = if out.color {
            let d = crate::render::paint(&dot.to_string(), palette, true);
            let h = if mark == '✗' {
                colors.error_text(&headline)
            } else {
                headline
            };
            let b = crate::render::paint(&badge, if mark == '✓' { 1 } else { palette }, true);
            format!("{d} {h}  {b}")
        } else {
            format!("{dot} {headline}  {badge}")
        };
        transcript(out, &row)?;
        if self.status != ToolStatus::Succeeded {
            let start = self.preview.len().saturating_sub(3);
            let mut shown_diag = false;
            for (i, msg) in self.preview[start..]
                .iter()
                .flat_map(|s| s.lines())
                .filter(|s| !s.trim().is_empty())
                .take(3)
                .enumerate()
            {
                shown_diag = true;
                let msg = safe(msg).replace('\t', "  ");
                let gutter = crate::render::paint(if i == 0 { "  • " } else { "    " }, palette, out.color);
                let text = if mark == '✗' { colors.error_text(&msg) } else { msg };
                transcript(out, &format!("{gutter}{text}"))?;
            }
            if !shown_diag && !self.summary.trim().is_empty() {
                let msg = safe(&self.summary).replace(['\n', '\t'], " ");
                let gutter = crate::render::paint("  • ", palette, out.color);
                let text = if mark == '✗' { colors.error_text(&msg) } else { msg };
                transcript(out, &format!("{gutter}{text}"))?;
            }
        }
        Ok(())
    }

    pub(super) fn show(&self, out: &mut Screen<impl Write>) -> io::Result<()> {
        use crate::progress::ToolStatus;
        let (mark, palette) = match self.status {
            ToolStatus::Succeeded => ('✓', 7),
            ToolStatus::Partial => ('!', 8),
            ToolStatus::Unknown => ('?', 1),
            ToolStatus::Failed | ToolStatus::Blocked => ('✗', 9),
        };
        let time = tool_time(self.elapsed);
        let density = out.density.effective(out.width);
        let colors = ColorTier::detect(out.color);
        if density == Density::Plain {
            let message = format!("{} · {time}", self.summary);
            if mark == '✗' {
                crate::report_error(&message);
            } else {
                eprintln!("{mark} {}", safe(&message));
            }
            return Ok(());
        }
        if density == Density::Rich && let Some(title) = &self.title {
            let clean = format_tool_title(title, out.width, out.verbose_tools);
            progress(out, &format!("● {clean}"))?;
        }
        let label = if density == Density::Rich { "  " } else { "" };
        let badge = format!("[ {mark} · {time} ]");
        if self.status != ToolStatus::Succeeded && density == Density::Rich {
            // Shell previews end with the diagnostic, after any usable stdout.
            let start = self.preview.len().saturating_sub(3);
            for (i, msg) in self.preview[start..].iter().flat_map(|s| s.lines())
                .filter(|s| !s.trim().is_empty()).take(3).enumerate()
            {
                let msg = safe(msg).replace('\t', "  ");
                let gutter = crate::render::paint(if i == 0 { "  • " } else { "    " }, palette, out.color);
                let text = if mark == '✗' { colors.error_text(&msg) } else { msg };
                transcript(out, &format!("{gutter}{text}"))?;
            }
        }
        let body = safe(&self.summary).replace(['\n', '\t'], " ");
        let row = if mark == '✗' {
            format!("{}{} {}", crate::render::paint(label, 9, out.color), colors.error_text(&body), colors.error_badge(&badge))
        } else {
            format!("{label}{body} {}", crate::render::paint(&badge, palette, out.color))
        };
        transcript(out, &row)
    }
}

#[derive(Default)]
pub(super) struct ToolBatch {
    pub(super) count: usize,
    pub(super) partial: usize,
    pub(super) elapsed: std::time::Duration,
}

#[derive(Default)]
pub(super) struct Reply {
    pub(super) tools: ToolBatch,
    pub(super) usage:crate::model::Usage,
    pub(super) md: Markdown,
    pub(super) started: bool,
    pub(super) newline: bool,
    pub(super) thought_text: String,
    pub(super) thought_shown: bool,
    pub(super) edge: String,
    pub(super) active_tools: Vec<(Option<String>, String)>,
    pub(super) spoken_buf: String,
}

fn estimate_thought_tokens(text: &str) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let mut cjk = 0usize;
    let mut ascii = 0usize;
    for ch in trimmed.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            cjk += 1;
        }
    }
    ((cjk * 2 + 2) / 3 + (ascii + 3) / 4).max(1)
}

impl Reply {
    pub(super) fn flush_thought(&mut self, out: &mut Screen<impl Write>, elapsed: Option<std::time::Duration>) -> io::Result<()> {
        if self.thought_shown || (elapsed.is_none() && self.thought_text.is_empty()) {
            return Ok(());
        }
        self.thought_shown = true;
        let text = std::mem::take(&mut self.thought_text);
        let colors = ColorTier::detect(out.color && out.density != Density::Plain);
        let expanded = out.expanded && out.density == Density::Rich && !text.trim().is_empty();
        if out.density != Density::Plain {
            let arrow = if expanded { '▾' } else { '▸' };
            let est_tokens = estimate_thought_tokens(&text);
            let is_en = crate::i18n::current() == crate::i18n::Lang::En;
            let title = match (elapsed, est_tokens) {
                (Some(t), tok) if tok > 0 && is_en => {
                    format!("{arrow} Thought for {:.1}s, {tok} tokens", t.as_secs_f64())
                }
                (Some(t), _) if is_en => format!("{arrow} Thought for {:.1}s", t.as_secs_f64()),
                (Some(t), tok) if tok > 0 => {
                    format!("{arrow} 思考 · {:.1}s · {tok} tokens", t.as_secs_f64())
                }
                (Some(t), _) => format!("{arrow} {} · {:.1}s", crate::t!("思考过程"), t.as_secs_f64()),
                (None, tok) if tok > 0 && is_en => format!("{arrow} Thought · {tok} tokens"),
                (None, tok) if tok > 0 => format!("{arrow} {} · {tok} tokens", crate::t!("思考过程")),
                (None, _) => format!("{arrow} {}", crate::t!("思考过程")),
            };
            transcript(out, &colors.thought(&title))?;
        }
        if expanded {
            for line in text.replace("****", "**\n**").split_terminator('\n') {
                let body = line.trim_end_matches([' ', '\t']).replace('\t', "  ");
                let formatted = if let Some(heading) =
                    body.strip_prefix("**").and_then(|s| s.strip_suffix("**"))
                    && !heading.is_empty()
                    && !heading.contains("**")
                {
                    if out.color && out.density != Density::Plain {
                        styled(&crate::render::paint(heading, 1, true), "1", true)
                    } else {
                        heading.to_owned()
                    }
                } else {
                    colors.thinking("  ", &body)
                };
                transcript(out, &formatted)?;
            }
        }
        Ok(())
    }

    pub(super) fn write(&mut self, out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
        if self.spoken_buf.len() < 1600 {
            self.spoken_buf.push_str(text);
        }
        self.flush_thought(out, None)?;
        if !self.started {
            self.md.density = out.density;
            out.append("\n")?;
            self.started = true;
        }
        let mut rendered = std::mem::take(&mut self.edge);
        rendered += &self.md.push(text, out.color, out.width);
        // A dock repaint can cancel the terminal's pending wrap. Keep the final
        // grapheme until the next glyph or EOL if the stream fills the margin.
        if out.color && !rendered.ends_with('\n') {
            let tail = rendered.rsplit('\n').next().unwrap();
            let col = if tail.len() == rendered.len() { out.column } else { 0 };
            if measure(tail, out.width, col, |_| {}).1 >= out.width.max(1)
                && let Some((index, _)) = tail.grapheme_indices(true).next_back()
            {
                self.edge = rendered.split_off(rendered.len() - tail.len() + index);
            }
        }
        if !rendered.is_empty() {
            out.append(&rendered)?;
            self.newline = rendered.ends_with('\n');
        }
        out.save()
    }

    pub(super) fn active_tool_status(&self, width: usize) -> String {
        if self.active_tools.is_empty() {
            return crate::t!("思考中").to_owned();
        }
        if self.active_tools.len() == 1 {
            return crate::t!(
                "调用工具: {}",
                clip(
                    &crate::progress::redact_shapes(&safe(&self.active_tools[0].1)),
                    width.saturating_sub(46).clamp(8, 72)
                )
            );
        }
        let names = self
            .active_tools
            .iter()
            .take(2)
            .map(|(_, title)| crate::progress::redact_shapes(&safe(title)))
            .collect::<Vec<_>>()
            .join(", ");
        crate::t!(
            "并行工具 ({}): {}",
            self.active_tools.len(),
            clip(&names, width.saturating_sub(50).clamp(8, 72))
        )
    }

    pub(super) fn clear_pending_tools(&mut self) {
        self.thought_shown = false;
        self.active_tools.clear();
    }

    pub(super) fn flush_pending_tools(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
        if self.active_tools.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.active_tools);
        if out.density.effective(out.width) != Density::Rich {
            return Ok(());
        }
        for (_, title) in pending {
            let clean = format_tool_title(&title, out.width, out.verbose_tools);
            progress(out, &format!("● {clean}"))?;
        }
        Ok(())
    }

    pub(super) fn flush_tools(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
        let batch = std::mem::take(&mut self.tools);
        if batch.count == 0 { return Ok(()); }
        let is_en = crate::i18n::current() == crate::i18n::Lang::En;
        let (mark, extra) = if batch.partial == 0 {
            (crate::render::paint("✓", 7, out.color), String::new())
        } else if is_en {
            (crate::render::paint("!", 8, out.color), format!(" ({} partial)", batch.partial))
        } else {
            (crate::render::paint("!", 8, out.color), format!("（{} 项部分完成）", batch.partial))
        };
        let hint = crate::render::paint(
            if is_en { "(/verbose for details)" } else { "(/verbose 展开)" },
            1,
            out.color,
        );
        let summary = if is_en {
            format!("{mark} Checks completed: {}{extra} · {} {hint}", batch.count, tool_time(batch.elapsed))
        } else {
            format!("{mark} 已完成 {} 项检查{extra} · {} {hint}", batch.count, tool_time(batch.elapsed))
        };
        transcript(out, &summary)
    }

    pub(super) fn finish(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
        self.flush_tools(out)?;
        self.finish_text(out)
    }

    pub(super) fn take_spoken(&mut self) -> String {
        std::mem::take(&mut self.spoken_buf)
    }

    pub(super) fn finish_text(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
        self.flush_thought(out, None)?;
        if self.started {
            let mut tail = std::mem::take(&mut self.edge);
            tail += &self.md.finish(out.width);
            if !tail.is_empty() || !self.newline {
                out.append(&tail)?;if !tail.ends_with('\n'){out.append("\n")?;}
            }
            out.save()?;
            self.started = false;
            self.newline = false;
        }
        Ok(())
    }
}

pub(super) fn extract_message_text(content: &serde_json::Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for part in parts {
        if let Some(text) = part["text"].as_str() {
            if !out.is_empty() && !out.ends_with('\n') && !text.starts_with('\n') {
                out.push('\n');
            }
            out.push_str(text);
        } else if matches!(part["type"].as_str(), Some("image_url" | "input_image" | "image")) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("[图片]");
        }
    }
    out
}

fn format_replayed_tool_output(raw: &str, max_w: usize) -> (bool, Vec<String>) {
    let trimmed = raw.trim();
    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(status) = val.get("status").and_then(serde_json::Value::as_i64)
    {
        let stdout = val.get("stdout").and_then(serde_json::Value::as_str).unwrap_or("");
        let stderr = val.get("stderr").and_then(serde_json::Value::as_str).unwrap_or("");
        let out_lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
        let err_lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
        if status == 0 {
            let summary = if out_lines.is_empty() {
                "✓ exit 0".to_owned()
            } else if out_lines.len() == 1 {
                let first = safe(out_lines[0]).replace('\t', " ");
                format!("✓ {}", clip(&first, max_w.saturating_sub(2)))
            } else {
                format!("✓ exit 0 · {} lines stdout", out_lines.len())
            };
            return (false, vec![summary]);
        }
        let mut lines = vec![format!("exit {status}")];
        if let Some(first) = err_lines.first().or_else(|| out_lines.first()) {
            let clean = safe(first).replace('\t', " ");
            lines.push(clip(&clean, max_w).to_owned());
        }
        return (true, lines);
    }
    let is_err = trimmed.starts_with("error:") || trimmed.starts_with("tool error");
    let non_empty: Vec<&str> = trimmed.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return (is_err, Vec::new());
    }
    let first_clean = safe(non_empty[0]).replace('\t', " ");
    let first = clip(&first_clean, max_w);
    if non_empty.len() == 1 {
        (is_err, vec![first.to_owned()])
    } else {
        (is_err, vec![format!("{first}  (+{} lines)", non_empty.len() - 1)])
    }
}

pub(super) fn show_messages(out: &mut Screen<impl Write>, messages: &[serde_json::Value]) -> io::Result<()> {
    for message in messages {
        match message["role"].as_str() {
            Some("user") => {
                let text = extract_message_text(&message["content"]);
                if !text.is_empty() {
                    user_line(out, &text)?;
                }
            }
            Some("assistant") => {
                let mut reply = Reply::default();
                let mut status = String::new();
                if let Some(thinking) = message["lyon_thinking"].as_str().filter(|t| !t.trim().is_empty()) {
                    reply.update(out, Update::Thinking(thinking.to_owned()), &mut status)?;
                }
                if let Some(ms) = message["lyon_thinking_ms"].as_u64().filter(|&ms| ms > 0) {
                    reply.update(out, Update::Thought(std::time::Duration::from_millis(ms)), &mut status)?;
                }
                reply.finish(out)?;
                // The marker of a turn cancelled before any reply is said by the rule
                // below; the body stays out of the transcript.
                let text = extract_message_text(&message["content"]);
                if !text.is_empty()
                    && !(message["lyon_interruption"] == "cancelled" && text == "[已取消]")
                {
                    let mut reply = Reply::default();
                    reply.write(out, &text)?;
                    reply.finish(out)?;
                }
                if let Some(reason) = message["lyon_interruption"].as_str() {
                    let label = match reason {
                        "cancelled" => rule_book::local("已取消", "Cancelled"),
                        "tool_limit" => rule_book::local("工具调用超过上限", "Tool call limit exceeded"),
                        "invalid_tool_call" => rule_book::local("工具调用无效或重复", "Invalid or repeated tool call"),
                        "unavailable_tool" => rule_book::local("模型请求了不可用的工具", "Unavailable tool requested"),
                        "unknown" => rule_book::local("未能确定中止原因", "Interruption cause unknown"),
                        _ => "",
                    };
                    if reason == "cancelled" {
                        line(out, label)?;
                    } else if !label.is_empty() {
                        failure(out, label)?;
                    }
                }
                if let Some(calls) = message["tool_calls"].as_array() {
                    for call in calls {
                        let name = call["function"]["name"].as_str().unwrap_or("tool");
                        let verb = match name {
                            "read_file" => "Read",
                            "write_file" => "Write",
                            "edit_file" => "Edit",
                            "apply_patch" => "Patch",
                            "list_dir" => "List",
                            "find_files" => "Find",
                            "grep_search" => "Grep",
                            "shell" => "Shell",
                            "web_fetch" => "Fetch",
                            "web_search" => "Search",
                            "background_run" => "Background",
                            "manage_task" => "Task",
                            "delegate" => "Delegate",
                            "remember" => "Remember",
                            "recall_memory" => "Recall",
                            other => other,
                        };
                        let raw_args = call["function"]["arguments"].as_str().unwrap_or("");
                        let brief = compact_tool_args(raw_args);
                        let header = if brief.is_empty() {
                            format!("● {verb}")
                        } else {
                            format!("● {verb} {brief}")
                        };
                        progress(out, &header)?;
                    }
                }
            }
            Some("tool") => {
                let text = extract_message_text(&message["content"]);
                if !text.is_empty() {
                    let max_w = out.width.saturating_sub(6).clamp(40, 120);
                    let (is_err, lines) = format_replayed_tool_output(&text, max_w);
                    let colors = ColorTier::detect(out.color);
                    for (idx, line_text) in lines.into_iter().enumerate() {
                        if is_err {
                            let prefix = if idx == 0 {
                                colors.error_badge("  ✗ ")
                            } else {
                                colors.error_gutter("  │ ")
                            };
                            transcript(out, &(prefix + &colors.error_text(&line_text)))?;
                        } else {
                            progress(out, &format!("  └─ {line_text}"))?;
                        }
                    }
                }
            }
            _ => (),
        }
    }
    Ok(())
}

pub(super) fn compact_tool_args(raw: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
        && let Some(obj) = val.as_object()
    {
        for key in ["path", "command", "query", "url", "name", "pattern"] {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                return clip_chars(s.lines().next().unwrap_or(""), 100);
            }
        }
    }
    clip_chars(raw.lines().next().unwrap_or(""), 80)
}

pub(super) fn clip_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in text.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub(super) fn progress(out: &mut Screen<impl Write>, item: &str) -> io::Result<()> {
    if out.color && !out.inline && !out.held && out.column == 0 {
        queue!(out.writer, Clear(ClearType::CurrentLine))?;
    }
    let trimmed = item.trim_start();
    if let Some(message) = trimmed.strip_prefix('✗') {
        let indent = &item[..item.len() - trimmed.len()];
        let error = ColorTier::detect(out.color).error(message.trim_start());
        return transcript(out, &format!("{indent}{error}"));
    }
    if out.color
        && let Some(rest) = trimmed.strip_prefix("● ")
    {
        let indent = &item[..item.len() - trimmed.len()];
        let (verb, detail) = rest.split_once(' ').unwrap_or((rest, ""));
        let prefix = crate::render::paint("● ", 0, true);
        let head = styled(&crate::render::paint(verb, 4, true), "1", true);
        if detail.is_empty() {
            return transcript(out, &format!("{indent}{prefix}{head}"));
        }
        let body = crate::render::paint(detail, 1, true);
        return transcript(out, &format!("{indent}{prefix}{head} {body}"));
    }
    let style = match trimmed.chars().next() {
        Some('✓' | '☑') => "32",
        Some('│' | '○') => "2",
        _ => "36",
    };
    transcript(out, &styled(item, style, out.color))
}

impl Reply {
    pub(super) fn update(
        &mut self,
        out: &mut Screen<impl Write>,
        event: Update,
        status: &mut String,
    ) -> io::Result<()> {
        if matches!(event, Update::Delta(_) | Update::Thinking(_) | Update::Thought(_) | Update::Retry { .. }) {
            self.flush_tools(out)?;
        }
        match event {
            Update::Delta(text) => {
                *status = crate::t!("回复中").to_owned();
                self.write(out, &text)
            }
            Update::Thinking(text) => {
                *status = crate::t!("思考中").to_owned();
                if self.started { self.finish(out)?; }
                self.thought_shown = false;
                if out.expanded && out.density == Density::Rich {
                    self.thought_text.push_str(&safe(&text));
                }
                Ok(())
            }
            Update::Thought(elapsed) => self.flush_thought(out, Some(elapsed)),
            Update::Retry {
                attempt,
                max,
                reason,
            } => {
                self.finish(out)?;
                *status = crate::t!("重试中 ({attempt}/{max})", attempt = attempt, max = max);
                let reason = model_reason(&reason);
                progress(
                    out,
                    &crate::t!(
                        "↻ 重试中 ({attempt}/{max})… {reason}",
                        attempt = attempt,
                        max = max,
                        reason = reason
                    ),
                )
            }
            Update::ToolStart { call_id, title, .. } => {
                self.finish_text(out)?;
                self.active_tools.push((call_id, title));
                *status = self.active_tool_status(out.width);
                Ok(())
            }
            Update::ToolEnd {
                call_id,
                summary,
                status: tool_status,
                name,
                elapsed,
                preview,
                ..
            } => {
                let matched = self.active_tools.iter().position(|(id, _)| *id == call_id)
                    .map(|idx| self.active_tools.remove(idx));
                *status = self.active_tool_status(out.width);
                let detail = ToolDetail {
                    title: matched.map(|(_, title)| title),
                    summary, status: tool_status, elapsed, preview,
                };
                // Option A (AGY-surpassing inline execution marquee): emit a crisp 1-line
                // semantic event per tool call (`● Bash(...)  ✓ 42ms`) instead of burying
                // calls in an opaque `✓ 已完成 N 项检查` counter; keep full history for `/verbose`.
                if name != "ask_question" && out.collapse_tools && !out.verbose_tools && out.color
                    && out.density.effective(out.width) == Density::Rich
                {
                    self.flush_tools(out)?;
                    detail.show_marquee(out, &name)?;
                    out.tool_history.push(detail);
                    return Ok(());
                }
                self.flush_tools(out)?;
                detail.show(out)
            }
            crate::progress::Event::TasksUpdated { .. } => Ok(()),
            crate::progress::Event::Usage { usage,.. } => {self.usage=self.usage.saturating_add(&usage);Ok(())},
        }
    }
}

pub(super) fn start_job(chat: &crate::Chat, job: Job) -> Running {
    let (status_tx, notices) = tokio::sync::mpsc::channel(128);
    let (approval_tx, approvals) = tokio::sync::mpsc::channel(8);
    let (question_tx, questions) = tokio::sync::mpsc::channel(8);
    let engine = match &job {
        Job::Swarm { .. } if chat.settings.agents == 0 => chat
            .engine
            .clone()
            .configured(chat.settings.compact_bytes, 4),
        Job::Review { .. } => chat.engine.clone().reviewing(),
        Job::Plan { .. } => chat.engine.clone().planning(),
        Job::Boost { effort: Some(e), .. } => chat.engine.clone().effort(*e),
        Job::Boost { effort: None, .. } => chat.engine.clone(),
        _ => chat.engine.clone(),
    };
    let engine = engine
        .cancellable_job()
        .with_status(status_tx)
        .with_approvals(approval_tx)
        .with_questions(question_tx);
    let control = engine.clone();
    let status = job.label();
    let (tx, events) = tokio::sync::mpsc::channel(128);
    let task = chat.runtime.spawn(async move {
        let result = match job {
            Job::Turn { id, prompt } | Job::Swarm { id, prompt } => {
                engine.turn(&id, &prompt, tx).await
            }
            Job::Compact { id } => engine.compact(&id, tx).await,
            Job::SideQuestion { prompt } => engine.btw(&prompt, tx).await,
            Job::Plan { id, prompt } => engine.turn(&id, &prompt, tx).await,
            Job::Boost { id, prompt, .. } => engine.turn(&id, &prompt, tx).await,
            Job::Review { id, root } => {
                let prompt = tokio::task::spawn_blocking(move || crate::commands::review(&root))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
                engine.turn(&id, &prompt, tx).await
            }
        };
        result.map_err(|error| error.to_string())
    });
    Running {
        task,
        events,
        job: control,
        notices,
        approvals,
        questions,
        started: std::time::Instant::now(),
        status,
    }
}
