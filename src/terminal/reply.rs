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
        let badge = if matches!(self.status, ToolStatus::Partial) {
            time
        } else {
            format!("{mark} {time}")
        };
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
        if matches!(self.status, ToolStatus::Failed | ToolStatus::Blocked) {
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

const SPOKEN_CAP: usize = 1600;

#[derive(Default)]
pub(super) struct Reply {
    pub(super) tools: ToolBatch,
    pub(super) usage:crate::model::Usage,
    pub(super) md: Markdown,
    pub(super) started: bool,
    pub(super) newline: bool,
    pub(super) thought_text: String,
    pub(super) thought_shown: bool,
    thought_continues: bool,
    pub(super) edge: String,
    pub(super) active_tools: Vec<(Option<String>, String)>,
    pub(super) spoken_buf: String,
    // Set once a write was clipped by SPOKEN_CAP; cleared only by take_spoken().
    pub(super) spoken_capped: bool,
}

impl Reply {
    pub(super) fn flush_thought(
        &mut self,
        out: &mut Screen<impl Write>,
        elapsed: Option<std::time::Duration>,
        tokens: usize,
    ) -> io::Result<()> {
        let continuing = self.thought_continues;
        if !continuing && self.thought_shown {
            return Ok(());
        }
        if elapsed.is_none() && self.thought_text.is_empty() {
            return Ok(());
        }
        let text = std::mem::take(&mut self.thought_text);
        let colors = ColorTier::detect(out.color && out.density != Density::Plain);
        let expanded = out.expanded && out.density == Density::Rich && !text.trim().is_empty();
        if !continuing {
            self.thought_shown = true;
            let est_tokens = if text.trim().is_empty() {
                tokens
            } else {
                crate::progress::estimate_thought_tokens(&text)
            };
            if out.density != Density::Plain {
                let arrow = if expanded { '▾' } else { '▸' };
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
        self.thought_continues = elapsed.is_none();
        Ok(())
    }

    pub(super) fn write(&mut self, out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
        if !self.spoken_capped && self.spoken_buf.len() < SPOKEN_CAP {
            let room = SPOKEN_CAP - self.spoken_buf.len();
            let take = text.len().min(room);
            let take = match text.get(..take) {
                Some(s) => s.len(),
                None => {
                    let mut end = take;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    end
                }
            };
            self.spoken_buf.push_str(&text[..take]);
            self.spoken_capped = take < text.len();
        }
        self.flush_thought(out, None, 0)?;
        if !self.started {
            self.md.density = out.density;
            out.append("\n")?;
            self.started = true;
        }
        let mut rendered = std::mem::take(&mut self.edge);
        rendered += &self.md.push(text, out.color, out.width);
        // A dock repaint can cancel the terminal's pending wrap. Keep the final
        // grapheme until the next glyph or EOL if the stream fills the margin.
        // The glyph travels with the CSI / OSC 8 sequences that open its style and
        // link: splitting at the last byte would write `\x1b[0` and park the `m`
        // in `edge`, and the dock would reset SGR under an open link.
        if out.color && !rendered.ends_with('\n') {
            let tail = rendered.rsplit('\n').next().unwrap();
            let col = if tail.len() == rendered.len() { out.column } else { 0 };
            if reply_tail_column(tail, out.width, col) >= out.width.max(1)
                && let Some(index) = last_visible_start(tail)
            {
                let split = rendered.len() - tail.len() + index;
                let held = rendered.split_off(split);
                // The repaint resets SGR before the glyph resumes: reopen the
                // attributes and link it resumes with, and close them here so the
                // dock inherits neither.
                let resume = detach_style(&mut rendered, split);
                self.edge = if resume.is_empty() { held } else { format!("{resume}{held}") };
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
        self.thought_continues = false;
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
        self.spoken_capped = false;
        std::mem::take(&mut self.spoken_buf)
    }

    pub(super) fn finish_text(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
        self.flush_thought(out, None, 0)?;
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

/// Final column `measure` reports for `tail`, without the per-byte offset
/// map it builds once the text holds an escape: printable ASCII is one cell
/// and the sequences `escape_len` recognizes are none. Tab, control, LF,
/// malformed escape and non-ASCII input are left to `measure` itself.
fn reply_tail_column(tail: &str, width: usize, col: usize) -> usize {
    let width = width.max(1);
    let b = tail.as_bytes();
    let mut column = col;
    let mut offset = 0;
    while offset < b.len() {
        if b[offset] == 0x1b {
            match escape_len(&tail[offset..]) {
                Some(n) => offset += n,
                None => return measure(tail, width, col, |_| {}).1,
            }
            continue;
        }
        if !matches!(b[offset], b' '..=b'~') {
            return measure(tail, width, col, |_| {}).1;
        }
        // Same pending wrap as `measure_cells`: a cell that does not fit
        // wraps first unless the column is already 0, so a line that fills
        // the width exactly stays at `width`.
        if column != 0 && column + 1 > width {
            column = 0;
        }
        column += 1;
        offset += 1;
    }
    column
}

/// Start of the last visible grapheme in `tail`, after the CSI / OSC 8 sequences
/// that open its style and link. Clusters are found in the same escape-stripped
/// text `measure` widths, so a ZWJ glyph interrupted by SGR is held whole.
fn last_visible_start(tail: &str) -> Option<usize> {
    let b = tail.as_bytes();
    if b.is_empty() {
        return None;
    }
    if b.is_ascii() {
        // The tail is one line without LF, so each ASCII char is its own
        // grapheme: with no escape the last byte is the last grapheme.
        let Some(mut offset) = tail.find('\x1b') else {
            return Some(b.len() - 1);
        };
        // A trailing run such as the reset after `d` hides no text: the last
        // byte before the first ESC is the last grapheme until a later visible
        // byte replaces it. An escape-only tail has none and stays `None`.
        let mut split = offset.checked_sub(1);
        loop {
            // Walk escape runs and visible bytes without materializing the
            // stripped text and its per-byte offset map. The last visible byte
            // starts right after the escape run that opens it. `find` skips the
            // whole text span between two runs, so `escape_len` only runs at
            // ESC bytes.
            let start = offset;
            while let Some(n) = escape_len(&tail[offset..]) {
                offset += n;
            }
            if offset == b.len() {
                return split;
            }
            // The byte at `offset` is visible: text, or an escape `escape_len`
            // rejects, which still counts as one byte so malformed input advances.
            let end = tail[offset + 1..].find('\x1b').map_or(b.len(), |i| offset + 1 + i);
            split = Some(if end == offset + 1 { start } else { end - 1 });
            offset = end;
        }
    }
    if !b.contains(&0x1b) {
        return tail.grapheme_indices(true).next_back().map(|(i, _)| i);
    }
    // Non-ASCII keeps the grapheme fallback, so a ZWJ glyph or combining
    // mark interrupted by SGR is still held whole.
    let (plain, segments) = stripped(tail);
    let start = plain.grapheme_indices(true).next_back()?.0;
    Some(segments[start])
}

/// `text` without its CSI and OSC 8 sequences, and for each byte of that the
/// offset in `text` where its char begins, after the escape run before it.
fn stripped(text: &str) -> (String, Vec<usize>) {
    let mut plain = String::with_capacity(text.len());
    let mut segments = Vec::with_capacity(text.len());
    let mut offset = 0;
    while offset < text.len() {
        let start = offset;
        while let Some(n) = escape_len(&text[offset..]) {
            offset += n;
        }
        let Some(ch) = text[offset..].chars().next() else { break };
        for _ in 0..ch.len_utf8() {
            segments.push(start);
        }
        plain.push(ch);
        offset += ch.len_utf8();
    }
    (plain, segments)
}

/// Closes the SGR attributes and OSC 8 link `line[..split]` leaves open, and
/// returns the sequences that reopen them once the held glyph resumes.
fn detach_style(line: &mut String, split: usize) -> String {
    // A prefix free of escapes leaves no attribute or link open, so there is
    // nothing to close and nothing to reopen: skip the style scan.
    if !line.as_bytes()[..split].contains(&0x1b) {
        return String::new();
    }
    let resume = style_at(line, split);
    let link_at = resume.rfind("\x1b]8;").unwrap_or(resume.len());
    // `style_at` keeps a lone reset as the closed style and appends an open link last.
    if !matches!(&resume[..link_at], "" | "\x1b[0m" | "\x1b[m") {
        line.push_str("\x1b[0m");
    }
    if link_at != resume.len() {
        line.push_str("\x1b]8;;\x1b\\");
    }
    resume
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

fn format_replayed_tool_output(raw: &str, avail_w: usize) -> (bool, Vec<String>) {
    const PREVIEW_CAP: usize = 120;
    let preview_w = avail_w.min(PREVIEW_CAP);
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
                format!("✓ {}", clip(&first, preview_w.saturating_sub(2)))
            } else {
                format!("✓ exit 0 · {} lines stdout", out_lines.len())
            };
            return (false, vec![clip(&summary, preview_w).to_owned()]);
        }
        let mut lines = vec![clip(&format!("exit {status}"), preview_w).to_owned()];
        if let Some(first) = err_lines.first().or_else(|| out_lines.first()) {
            let clean = safe(first).replace('\t', " ");
            lines.push(clip(&clean, preview_w).to_owned());
        }
        return (true, lines);
    }
    let is_err = trimmed.starts_with("error:") || trimmed.starts_with("tool error");
    let non_empty: Vec<&str> = trimmed.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return (is_err, Vec::new());
    }
    let first_clean = safe(non_empty[0]).replace('\t', " ");
    if non_empty.len() == 1 {
        (is_err, vec![clip(&first_clean, preview_w).to_owned()])
    } else {
        let suffix = format!("  (+{} lines)", non_empty.len() - 1);
        let line = if suffix.len() <= avail_w {
            let preview_budget = (avail_w - suffix.len()).min(PREVIEW_CAP);
            format!("{}{suffix}", clip(&first_clean, preview_budget))
        } else {
            clip(&suffix, preview_w).to_owned()
        };
        (is_err, vec![line])
    }
}

fn replayed_tool_output_is_error(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(status) = val.get("status").and_then(serde_json::Value::as_i64)
    {
        return status != 0;
    }
    trimmed.starts_with("error:") || trimmed.starts_with("tool error")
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
                    reply.update(out, Update::Thought(std::time::Duration::from_millis(ms).into()), &mut status)?;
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
                        let verb_w = unicode_width::UnicodeWidthStr::width(verb);
                        let brief_w = out.width.saturating_sub(2 + verb_w + 1);
                        let brief = compact_tool_args(raw_args, brief_w);
                        let header = if brief.is_empty() {
                            format!("● {verb}")
                        } else {
                            format!("● {verb} {brief}")
                        };
                        let piece = if unicode_width::UnicodeWidthStr::width(header.as_str()) > out.width {
                            clip(&header, out.width)
                        } else {
                            header.as_str()
                        };
                        progress(out, piece)?;
                    }
                }
            }
            Some("tool") => {
                let text = extract_message_text(&message["content"]);
                if !text.is_empty() {
                    let prefix_w = if replayed_tool_output_is_error(&text) { 4 } else { 5 };
                    let avail_w = out.width.saturating_sub(prefix_w);
                    let (is_err, lines) = format_replayed_tool_output(&text, avail_w);
                    let colors = ColorTier::detect(out.color);
                    for (idx, line_text) in lines.into_iter().enumerate() {
                        if is_err {
                            let (plain_prefix, styled_prefix) = if idx == 0 {
                                ("  ✗ ", colors.error_badge("  ✗ "))
                            } else {
                                ("  │ ", colors.error_gutter("  │ "))
                            };
                            let prefix_w = unicode_width::UnicodeWidthStr::width(plain_prefix);
                            if out.width >= prefix_w {
                                let clipped = clip(&line_text, out.width - prefix_w);
                                transcript(out, &(styled_prefix + &colors.error_text(clipped)))?;
                            } else {
                                let full = format!("{plain_prefix}{line_text}");
                                transcript(out, clip(&full, out.width))?;
                            }
                        } else {
                            let row = format!("  └─ {line_text}");
                            progress(out, clip(&row, out.width))?;
                        }
                    }
                }
            }
            _ => (),
        }
    }
    Ok(())
}

pub(super) fn compact_tool_args(raw: &str, max_w: usize) -> String {
    let line = |text: &str| {
        let clean = safe(text.lines().next().unwrap_or("")).replace('\t', "    ");
        clip(&clean, max_w).to_owned()
    };
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
        && let Some(obj) = val.as_object()
    {
        for key in ["path", "command", "query", "url", "name", "pattern"] {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                return line(s);
            }
        }
    }
    line(raw)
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
        if matches!(
            event,
            Update::Delta(_)
                | Update::Thinking(_)
                | Update::Thought(_)
                | Update::Retry { .. }
                | Update::Steered { .. }
        ) {
            self.flush_tools(out)?;
        }
        match event {
            Update::PollWarning => {
                self.flush_tools(out)?;
                *status = crate::progress::poll_label();
                progress(out, status)
            }
            Update::Checking => {
                *status = crate::t!("等待模型响应").to_owned();
                progress(out, crate::progress::checking_label())
            }
            Update::Delta(text) => {
                *status = crate::t!("回复中").to_owned();
                self.write(out, &text)
            }
            Update::Thinking(text) => {
                *status = crate::t!("思考中").to_owned();
                if self.started { self.finish(out)?; }
                if !self.thought_continues {
                    self.thought_shown = false;
                }
                if out.density != Density::Plain {
                    self.thought_text.push_str(&safe(&text));
                }
                Ok(())
            }
            Update::Thought(thought) => {
                if !self.thought_continues && self.thought_text.is_empty() {
                    self.thought_shown = false;
                }
                self.flush_thought(out, Some(thought.elapsed), thought.tokens)
            }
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
            Update::Steered { text, mode, skipped_tools, .. } => {
                self.finish(out)?;
                *status = crate::t!("转向思考中").to_owned();
                let preview = headline(&text);
                let label = if crate::i18n::current() == crate::i18n::Lang::En {
                    if skipped_tools > 0 {
                        format!("↪ Steered ({mode} · skipped {skipped_tools} tools): {preview}")
                    } else {
                        format!("↪ Steered ({mode}): {preview}")
                    }
                } else if skipped_tools > 0 {
                    format!("↪ 已转向（{mode} · 跳过 {skipped_tools} 个未执行工具）：{preview}")
                } else {
                    format!("↪ 已转向（{mode}）：{preview}")
                };
                progress(out, &label)
            }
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
    let prompt = match &job {
        Job::Turn { prompt, .. }
        | Job::Swarm { prompt, .. }
        | Job::Plan { prompt, .. }
        | Job::Boost { prompt, .. }
        | Job::SideQuestion { prompt } => prompt.clone(),
        Job::Compact { .. } | Job::Review { .. } => String::new(),
    };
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
    // The submit side journaled the prompt under this envelope's turn; the job takes
    // that turn back so its first event is seq 2 of the same task, never a second
    // seq 1, and two queued copies of one prompt stay two tasks.
    let (task_id, envelope) = {
        let mut shared = chat.envelope.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let stamp = shared.take_turn(&prompt);
        (stamp.task_id.unwrap_or_default(), shared.clone())
    };
    Running {
        turn_id: super::next_turn_id(),
        task,
        events,
        job: control,
        notices,
        approvals,
        questions,
        started: std::time::Instant::now(),
        status,
        envelope,
        task_id,
        gate: crate::progress::StatusGate::new(std::time::Duration::from_secs(60)),
    }
}

#[cfg(test)]
mod tri16_tests {
    use super::*;

    fn collect(chunks: &[&str]) -> (String, usize) {
        let mut reply = Reply::default();
        for chunk in chunks {
            reply.write(&mut Screen::new(Vec::new(), false), chunk).unwrap();
        }
        (reply.take_spoken(), reply.spoken_buf.len())
    }

    #[test]
    fn tri16_whole_write_is_clipped_to_cap() {
        let text = format!("{}Z", "a".repeat(1600));
        let (spoken, rest) = collect(&[&text]);
        assert_eq!(spoken.len(), 1600);
        assert_eq!(spoken, "a".repeat(1600));
        assert_eq!(rest, 0);
    }

    #[test]
    fn tri16_chunked_write_matches_whole_write() {
        let text = format!("{}Z", "a".repeat(1600));
        let (whole, _) = collect(&[&text]);
        for split in [1usize, 799, 800, 1599, 1600] {
            let (chunked, rest) = collect(&[&text[..split], &text[split..]]);
            assert_eq!(chunked, whole, "split at {split}");
            assert_eq!(rest, 0, "split at {split}");
        }
    }

    #[test]
    fn tri16_take_spoken_drains_and_refills() {
        let mut reply = Reply::default();
        reply.write(&mut Screen::new(Vec::new(), false), &"b".repeat(1601)).unwrap();
        assert_eq!(reply.take_spoken().len(), 1600);
        assert!(reply.take_spoken().is_empty());
        reply.write(&mut Screen::new(Vec::new(), false), "hi").unwrap();
        assert_eq!(reply.take_spoken(), "hi");
    }

    #[test]
    fn tri16_cjk_split_keeps_char_boundary() {
        let text = "你".repeat(800);
        let (spoken, _) = collect(&[&text]);
        assert_eq!(spoken.len(), 1599);
        assert_eq!(spoken, "你".repeat(533));
        for split in [3usize, 798, 1596, 1599] {
            let (chunked, _) = collect(&[&text[..split], &text[split..]]);
            assert_eq!(chunked, spoken, "split at {split}");
        }
        let mixed = format!("{}你{}", "a".repeat(1598), "b".repeat(10));
        let (whole, _) = collect(&[&mixed]);
        assert_eq!(whole, "a".repeat(1598));
        for split in [1598usize, 1601, 1603, 1611] {
            let (chunked, _) = collect(&[&mixed[..split], &mixed[split..]]);
            assert_eq!(chunked, whole, "split at {split}");
        }
    }

    #[test]
    fn tri16_truncated_buf_rejects_chunks_until_drained() {
        let mut reply = Reply::default();
        let mut out = Screen::new(Vec::new(), false);
        let head = format!("{}你", "a".repeat(1598));
        reply.write(&mut out, &head).unwrap();
        reply.write(&mut out, "bb").unwrap();
        reply.write(&mut out, "你").unwrap();
        assert_eq!(reply.spoken_buf.len(), 1598);
        assert_eq!(reply.take_spoken(), "a".repeat(1598));
        reply.write(&mut out, "你好").unwrap();
        assert_eq!(reply.take_spoken(), "你好");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::ToolStatus;

    fn plain(out: &Screen<Vec<u8>>) -> String {
        strip_ansi_line(&out.lines.iter().cloned().collect::<String>())
    }

    #[test]
    fn collapsed_thought_header_reports_tokens() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("look into it".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(std::time::Duration::from_millis(320).into()),
                &mut status,
            )
            .unwrap();
        let text = plain(&out);
        assert!(text.contains("0.3s"), "{text:?}");
        assert!(text.contains("3 tokens"), "{text:?}");
        assert!(!text.contains("look into it"), "collapsed body stays hidden: {text:?}");
    }

    #[test]
    fn collapsed_thought_flushes_without_thought_event() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("plan the fix".into()), &mut status)
            .unwrap();
        reply
            .update(&mut out, Update::Delta("answer\n".into()), &mut status)
            .unwrap();
        let text = plain(&out);
        assert!(text.contains("3 tokens"), "{text:?}");
        assert!(!text.contains("plan the fix"), "collapsed body stays hidden: {text:?}");
        assert!(text.contains("answer"), "{text:?}");
    }

    #[tokio::test]
    async fn hidden_thought_tokens_reach_collapsed_header_without_text() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut thought = crate::progress::Thought::new(
            false,
            std::time::Instant::now() - std::time::Duration::from_millis(320),
        );
        thought.push("look into it", None, &tx).await.unwrap();
        thought.finish(&tx).await.unwrap();
        let mut later = crate::progress::Thought::new(
            false,
            std::time::Instant::now() - std::time::Duration::from_millis(520),
        );
        later.push("another hidden thought", None, &tx).await.unwrap();
        later.finish(&tx).await.unwrap();
        drop(tx);
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        while let Some(event) = rx.recv().await {
            reply.update(&mut out, event, &mut status).unwrap();
        }
        let text = plain(&out);
        assert!(text.contains("0.3s"), "{text:?}");
        assert!(text.contains("3 tokens"), "{text:?}");
        assert!(text.contains("0.5s"), "{text:?}");
        assert!(text.contains("6 tokens"), "{text:?}");
        assert!(!text.contains("look into it"), "hidden text leaked: {text:?}");
        assert!(!text.contains("another hidden thought"), "hidden text leaked: {text:?}");
    }

    #[tokio::test]
    async fn same_duration_hidden_thoughts_keep_their_own_tokens() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let future = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let mut first = crate::progress::Thought::new(false, future);
        first.push("look into it", None, &tx).await.unwrap();
        first.finish(&tx).await.unwrap();
        let mut second = crate::progress::Thought::new(false, future);
        second.push("another hidden thought", None, &tx).await.unwrap();
        second.finish(&tx).await.unwrap();
        drop(tx);
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        while let Some(event) = rx.recv().await {
            reply.update(&mut out, event, &mut status).unwrap();
        }
        let text = plain(&out);
        let first_at = text.find("3 tokens").expect(&text);
        let second_at = text.find("6 tokens").expect(&text);
        assert!(first_at < second_at, "{text:?}");
        assert!(!text.contains("look into it"), "hidden text leaked: {text:?}");
        assert!(!text.contains("another hidden thought"), "hidden text leaked: {text:?}");
    }

    #[test]
    fn status_flush_during_compact_thinking_keeps_one_header() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.density = Density::Compact;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("look into it".into()), &mut status)
            .unwrap();
        reply.finish(&mut out).unwrap();
        reply
            .update(&mut out, Update::Thinking(" more".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(420),
                    4,
                )),
                &mut status,
            )
            .unwrap();
        reply.finish(&mut out).unwrap();
        let text = plain(&out);
        assert_eq!(text.matches("tokens").count(), 1, "{text:?}");
        assert!(!text.contains("look into it"), "collapsed body stays hidden: {text:?}");
    }

    #[test]
    fn distinct_thought_events_after_status_flush_keep_separate_headers() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("first".into()), &mut status)
            .unwrap();
        reply.finish(&mut out).unwrap();
        reply
            .update(&mut out, Update::Thinking(" part".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(300),
                    3,
                )),
                &mut status,
            )
            .unwrap();
        reply
            .update(&mut out, Update::Thinking("second".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(400),
                    2,
                )),
                &mut status,
            )
            .unwrap();
        reply.finish(&mut out).unwrap();
        let text = plain(&out);
        assert_eq!(text.matches("tokens").count(), 2, "{text:?}");
    }

    #[test]
    fn status_flush_during_expanded_thought_keeps_single_header() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = true;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("first".into()), &mut status)
            .unwrap();
        reply.finish(&mut out).unwrap();
        reply
            .update(&mut out, Update::Thinking(" second".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(400),
                    4,
                )),
                &mut status,
            )
            .unwrap();
        reply.finish(&mut out).unwrap();
        let text = plain(&out);
        assert_eq!(text.matches("tokens").count(), 1, "{text:?}");
        assert!(text.contains("first") && text.contains("second"), "{text:?}");
    }

    #[test]
    fn partial_marquee_shows_single_exclamation() {
        let mut out = Screen::new(Vec::new(), true);
        out.collapse_tools = true;
        out.density = Density::Rich;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(
                &mut out,
                Update::ToolStart {
                    call_id: None,
                    name: "shell".into(),
                    title: "check".into(),
                },
                &mut status,
            )
            .unwrap();
        reply
            .update(
                &mut out,
                Update::ToolEnd {
                    call_id: None,
                    name: "shell".into(),
                    summary: "result".into(),
                    status: ToolStatus::Partial,
                    ok: false,
                    elapsed: std::time::Duration::from_millis(1400),
                    preview: Vec::new(),
                },
                &mut status,
            )
            .unwrap();
        let text = plain(&out);
        assert_eq!(text.matches('!').count(), 1, "{text:?}");
        assert!(text.contains("Bash(check)"), "{text:?}");
        assert!(text.contains("1.4s"), "{text:?}");
    }

    fn rendered_lines(out: &Screen<Vec<u8>>) -> Vec<String> {
        out.lines
            .iter()
            .map(|line| strip_ansi_line(line).trim_end_matches('\n').to_owned())
            .collect()
    }

    fn cjk_replay_messages() -> Vec<serde_json::Value> {
        let long_path = "中文路径".repeat(30);
        vec![
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{
                    "function": {
                        "name": "read_file",
                        "arguments": serde_json::json!({"path": long_path}).to_string()
                    }
                }]
            }),
            serde_json::json!({
                "role": "tool",
                "content": "这是一段非常长的中文工具输出用于检查窄屏回放裁剪行为"
            }),
            serde_json::json!({
                "role": "tool",
                "content": "第一行中文输出\n第二行中文输出"
            }),
            serde_json::json!({
                "role": "tool",
                "content": "error: 中文错误输出超过窄屏宽度"
            }),
        ]
    }

    #[test]
    fn fs_p2_g1_c05_narrow_replay_clips_cjk_to_display_width() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 40;
        show_messages(&mut out, &cjk_replay_messages()).unwrap();
        let lines = rendered_lines(&out);
        let rendered = lines.join("\n");
        assert!(rendered.contains("● Read"), "{rendered:?}");
        assert!(rendered.contains("└─ 这是一段"), "{rendered:?}");
        assert!(rendered.contains("(+1 lines)"), "{rendered:?}");
        assert!(rendered.contains("✗ "), "{rendered:?}");
        for line in &lines {
            let width = unicode_width::UnicodeWidthStr::width(line.as_str());
            assert!(width <= 40, "line is {width} cols wide at width 40: {line:?}");
        }
        assert!(
            !rendered.contains(&"中文路径".repeat(20)),
            "long CJK argument was not clipped: {rendered:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width_one_replay_does_not_overflow() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 1;
        show_messages(&mut out, &cjk_replay_messages()).unwrap();
        let lines = rendered_lines(&out);
        assert!(!lines.is_empty());
        for line in &lines {
            let width = unicode_width::UnicodeWidthStr::width(line.as_str());
            assert!(width <= 1, "line is {width} cols wide at width 1: {line:?}");
        }
    }

    #[test]
    fn fs_p2_g1_c05_normal_width_replay_keeps_cjk_visible() {
        let path = "文档/报告/总结.md";
        let output = "中文输出完整保留";
        let messages = vec![
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{
                    "function": {
                        "name": "read_file",
                        "arguments": serde_json::json!({"path": path}).to_string()
                    }
                }]
            }),
            serde_json::json!({"role": "tool", "content": output}),
            serde_json::json!({"role": "tool", "content": "error: 中文错误完整保留"}),
        ];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let rendered = lines.join("\n");
        assert!(rendered.contains(path), "{rendered:?}");
        assert!(rendered.contains(output), "{rendered:?}");
        assert!(rendered.contains("中文错误完整保留"), "{rendered:?}");
        for line in &lines {
            let width = unicode_width::UnicodeWidthStr::width(line.as_str());
            assert!(width <= 80, "line is {width} cols wide at width 80: {line:?}");
        }
    }

    #[test]
    fn fs_p2_g1_c05_shell_tab_normalized_before_clipping_at_width_120() {
        let ascii = "a".repeat(111);
        let command = format!("{ascii}\t中文命令");
        let messages = vec![serde_json::json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "shell",
                    "arguments": serde_json::json!({"command": command}).to_string()
                }
            }]
        })];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 120;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let header = lines
            .iter()
            .find(|line| line.starts_with("● Shell "))
            .expect("shell replay header");
        assert!(!header.contains('\t'), "tab was not normalized: {header:?}");
        assert!(!header.contains('中'), "CJK tail should be clipped at width 120: {header:?}");
        assert!(header.contains(&ascii), "{header:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(header.as_str()),
            120,
            "shell header width at 120 columns: {header:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width20_success_preserves_extra_lines_suffix() {
        let mut content = String::from("preview first line");
        for index in 1..=10 {
            content.push_str(&format!("\nextra {index}"));
        }
        let messages = vec![serde_json::json!({"role": "tool", "content": content})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 20;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.contains("(+10 lines)"))
            .unwrap_or_else(|| panic!("complete suffix missing: {lines:?}"));
        assert_eq!(line, "  └─ pr  (+10 lines)", "{lines:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(line.as_str()),
            20,
            "line does not fit width 20 exactly: {line:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width80_keeps_74_column_result() {
        let payload = "x".repeat(74);
        let messages = vec![serde_json::json!({"role": "tool", "content": payload})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.starts_with("  └─ "))
            .expect("tool replay line");
        assert_eq!(line, &format!("  └─ {payload}"), "{lines:?}");
        assert!(
            unicode_width::UnicodeWidthStr::width(line.as_str()) <= 80,
            "line exceeds width 80: {line:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width18_success_keeps_complete_extra_lines_suffix() {
        let mut content = String::from("preview first line");
        for index in 1..=10 {
            content.push_str(&format!("\nextra {index}"));
        }
        let messages = vec![serde_json::json!({"role": "tool", "content": content})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 18;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.contains("(+10 lines)"))
            .unwrap_or_else(|| panic!("complete suffix missing at width 18: {lines:?}"));
        assert_eq!(line, "  └─   (+10 lines)", "{lines:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(line.as_str()),
            18,
            "line does not fit width 18 exactly: {line:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width80_result_tab_uses_one_space_normalization() {
        let payload = format!("{}\tyz", "x".repeat(71));
        let messages = vec![serde_json::json!({"role": "tool", "content": payload})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.starts_with("  └─ "))
            .expect("tool result replay line");
        assert_eq!(line, &format!("  └─ {} yz", "x".repeat(71)), "{lines:?}");
        assert!(line.ends_with(" yz"), "tab-normalized tail was clipped: {line:?}");
    }

    #[test]
    fn fs_p2_g1_c05_width140_caps_preview_at_120_before_suffix() {
        let first = "p".repeat(120);
        let content = format!("{first}\nextra line");
        let messages = vec![serde_json::json!({"role": "tool", "content": content})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 140;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.contains("(+1 lines)"))
            .unwrap_or_else(|| panic!("extra-lines suffix missing at width 140: {lines:?}"));
        assert_eq!(line, &format!("  └─ {first}  (+1 lines)"), "{lines:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(line.as_str()),
            137,
            "expected 120 preview + suffix + gutter: {line:?}"
        );

        let payload = "q".repeat(200);
        let messages = vec![serde_json::json!({"role": "tool", "content": payload})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 140;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.starts_with("  └─ "))
            .expect("single-line replay");
        assert_eq!(line, &format!("  └─ {}", "q".repeat(120)), "{lines:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(line.as_str()),
            125,
            "preview alone must stay capped at 120: {line:?}"
        );
    }

    fn render_history_with_tool_args_at(arguments: &str, color: bool, width: usize) -> String {
        let messages = [serde_json::json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "shell",
                    "arguments": arguments
                }
            }]
        })];
        let mut out = Screen::new(Vec::new(), color);
        out.width = width;
        show_messages(&mut out, &messages).unwrap();
        String::from_utf8(out.writer).unwrap()
    }

    fn render_history_with_tool_args(arguments: &str, color: bool) -> String {
        render_history_with_tool_args_at(arguments, color, 100)
    }

    fn without_emitted_crlf(raw: &str) -> String {
        raw.replace("\r\n", "\n")
    }

    fn has_unintended_control(text: &str) -> bool {
        text.chars().any(|ch| ch.is_control() && ch != '\n')
    }

    #[test]
    fn lyon_replay_cr_25_interior_cr_in_decoded_tool_args_stays_out_of_transcript() {
        let arguments = serde_json::json!({"command": "echo safe\rOVERWRITE"}).to_string();
        for color in [false, true] {
            let raw = render_history_with_tool_args(&arguments, color);
            let normalized = without_emitted_crlf(&raw);
            assert!(
                !normalized.contains('\r'),
                "interior CR in decoded tool arguments reached terminal output (color={color}): {raw:?}"
            );
            assert!(
                normalized.contains("Shell"),
                "historical tool name missing (color={color}): {normalized:?}"
            );
            if !color {
                assert!(
                    normalized.contains("echo safe") && normalized.contains("OVERWRITE"),
                    "decoded preview text lost: {normalized:?}"
                );
            }
        }
    }

    #[test]
    fn lyon_replay_cr_25_interior_cr_in_raw_tool_args_stays_out_of_transcript() {
        let arguments = "echo safe\rOVERWRITE";
        for color in [false, true] {
            let raw = render_history_with_tool_args(arguments, color);
            let normalized = without_emitted_crlf(&raw);
            assert!(
                !normalized.contains('\r'),
                "interior CR from raw fallback tool arguments reached terminal output (color={color}): {raw:?}"
            );
            assert!(
                normalized.contains("Shell"),
                "historical tool name missing (color={color}): {normalized:?}"
            );
            if !color {
                assert!(
                    normalized.contains("echo safe") && normalized.contains("OVERWRITE"),
                    "raw preview text lost: {normalized:?}"
                );
            }
        }
    }

    #[test]
    fn lyon_replay_cr_25_related_controls_are_removed_without_altering_text() {
        let dirty = "echo safe\u{7}\u{8}\u{1b}\u{0}\u{7f}\u{9b}中文🙂done";
        let decoded = serde_json::json!({"command": dirty}).to_string();
        for arguments in [decoded.as_str(), dirty] {
            let raw = render_history_with_tool_args(arguments, false);
            let normalized = without_emitted_crlf(&raw);
            assert!(
                !has_unintended_control(&normalized),
                "control character reached terminal output: {raw:?}"
            );
            assert!(
                normalized.contains("● Shell echo safe中文🙂done"),
                "normal preview text changed while removing controls: {normalized:?}"
            );
        }
    }

    #[test]
    fn lyon_replay_cr_25_control_keeps_emitted_crlf_and_ordinary_controls() {
        let decoded = serde_json::json!({"command": "echo safe"}).to_string();
        for color in [false, true] {
            for arguments in [decoded.as_str(), "echo safe"] {
                let raw = render_history_with_tool_args(arguments, color);
                assert!(
                    raw.contains("\r\n"),
                    "Screen must end rows with emitted CRLF: {raw:?}"
                );
                let normalized = without_emitted_crlf(&raw);
                assert!(
                    !normalized.contains('\r'),
                    "ordinary tool rendering produced a bare CR: {raw:?}"
                );
                assert!(
                    normalized.contains("Shell"),
                    "historical tool name missing: {normalized:?}"
                );
                if !color {
                    assert!(
                        normalized.contains("● Shell echo safe"),
                        "ordinary header rendering changed: {normalized:?}"
                    );
                }
            }
        }
        let tabbed = serde_json::json!({"command": "echo\tsafe"}).to_string();
        let raw = render_history_with_tool_args(&tabbed, false);
        let normalized = without_emitted_crlf(&raw);
        assert!(
            !has_unintended_control(&normalized),
            "tab produced an unintended control: {raw:?}"
        );
        assert!(
            normalized.contains("● Shell echo    safe"),
            "tab normalization changed: {normalized:?}"
        );
        let crlf = serde_json::json!({"command": "echo safe\r\nnext"}).to_string();
        let raw = render_history_with_tool_args(&crlf, false);
        let normalized = without_emitted_crlf(&raw);
        assert!(
            !has_unintended_control(&normalized),
            "argument CRLF produced an unintended control: {raw:?}"
        );
        assert!(
            normalized.contains("● Shell echo safe"),
            "first argument line changed: {normalized:?}"
        );
        assert!(
            !normalized.contains("next"),
            "later argument line leaked into the preview: {normalized:?}"
        );
        let path = serde_json::json!({"path": "文档/报告/总结/超长路径.md"}).to_string();
        let raw = render_history_with_tool_args_at(&path, false, 20);
        let normalized = without_emitted_crlf(&raw);
        assert!(
            !has_unintended_control(&normalized),
            "narrow replay produced an unintended control: {raw:?}"
        );
        for line in normalized.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= 20,
                "narrow replay overflowed width 20: {line:?}"
            );
        }
    }
}

#[cfg(test)]
mod r_ui_p0_1_qa {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[derive(Default)]
    struct TermView {
        visible: String,
        style_open: bool,
        link_open: bool,
    }

    fn parse_terminal(raw: &str) -> std::result::Result<TermView, String> {
        let b = raw.as_bytes();
        let mut i = 0usize;
        let mut view = TermView::default();
        while i < b.len() {
            match b[i] {
                0x1b => match b.get(i + 1).copied() {
                    Some(b'[') => {
                        let mut j = i + 2;
                        while j < b.len() && !(0x40..=0x7e).contains(&b[j]) {
                            if b[j] == 0x1b {
                                return Err(format!(
                                    "ESC interrupted CSI at byte {j} in {raw:?}"
                                ));
                            }
                            j += 1;
                        }
                        if j >= b.len() {
                            return Err(format!("unterminated CSI at end of {raw:?}"));
                        }
                        let params = &raw[i + 2..j];
                        if b[j] == b'm' {
                            let reset = params.is_empty()
                                || params
                                    .split(';')
                                    .all(|part| part.is_empty() || part == "0");
                            view.style_open = !reset;
                        }
                        i = j + 1;
                    }
                    Some(b']') => {
                        let mut j = i + 2;
                        let end = loop {
                            if j >= b.len() {
                                return Err(format!("unterminated OSC at end of {raw:?}"));
                            }
                            if b[j] == 0x07 {
                                break j + 1;
                            }
                            if b[j] == 0x1b {
                                if b.get(j + 1) == Some(&b'\\') {
                                    break j + 2;
                                }
                                return Err(format!(
                                    "ESC interrupted OSC before terminator in {raw:?}"
                                ));
                            }
                            j += 1;
                        };
                        let payload = &raw[i + 2..j];
                        if let Some(rest) = payload.strip_prefix("8;")
                            && let Some((_params, uri)) = rest.split_once(';')
                        {
                            view.link_open = !uri.is_empty();
                        }
                        i = end;
                    }
                    Some(b'7' | b'8' | b'=' | b'>' | b'\\') => {
                        i += 2;
                    }
                    other => {
                        return Err(format!("invalid ESC {other:?} at byte {i} in {raw:?}"));
                    }
                },
                0x0d => i += 1,
                0x0a => {
                    view.visible.push('\n');
                    i += 1;
                }
                c if c < 0x20 => {
                    return Err(format!(
                        "unexpected control 0x{c:02x} at byte {i} in {raw:?}"
                    ));
                }
                _ => {
                    let ch = raw[i..].chars().next().unwrap();
                    view.visible.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
        Ok(view)
    }

    fn parsed(raw: &str) -> TermView {
        parse_terminal(raw).unwrap_or_else(|error| panic!("malformed terminal stream: {error}"))
    }

    fn writer_prefix(out: &Screen<Vec<u8>>) -> String {
        String::from_utf8(out.writer.clone()).expect("writer output is UTF-8")
    }

    #[test]
    fn r_ui_p0_1_exact_width_reset_survives_chunk_boundary_without_naked_m() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 1;
        let mut reply = Reply::default();
        // Pending tail at the exact right margin from a colored reply chunk.
        reply.edge = "d\x1b[0m".to_owned();
        reply.write(&mut out, "").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert_eq!(first_view.visible, "\n", "naked text leaked: {first:?}");
        assert!(!first_view.style_open, "torn style left open: {first:?}");
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\nd\n", "naked m leaked: {raw:?}");
        assert!(raw.contains("d\x1b[0m"), "reset torn from glyph: {raw:?}");
    }

    #[test]
    fn r_ui_p0_1_exact_width_osc8_st_link_survives_chunk_boundary() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 10;
        let mut reply = Reply::default();
        reply.write(&mut out, "see [link](https://example.com)").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert!(!first_view.visible.contains('\\'));
        assert_eq!(first_view.visible, "\n  see lin");
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\n  see link\n");
        assert!(raw.contains("\x1b]8;;\x1b\\"), "OSC8 ST close torn: {raw:?}");
        assert!(raw.contains("k\x1b[0m"), "reset torn from link tail: {raw:?}");
        let line = view.visible.lines().find(|l| !l.is_empty()).unwrap();
        assert_eq!(UnicodeWidthStr::width(line), 10, "exact width drifted");
    }

    #[test]
    fn r_ui_p0_1_osc8_bel_pending_edge_survives_write_and_finish() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 1;
        let mut reply = Reply::default();
        let opener = "\x1b]8;;https://example.com\x07";
        let closer = "\x1b]8;;\x07";
        reply.edge = format!("{opener}l{closer}");
        reply.write(&mut out, "").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert_eq!(first_view.visible, "\n");
        assert!(
            !first_view.link_open && !first.contains("]8;"),
            "suspended output leaked an open OSC8 BEL link: {first:?}"
        );
        assert!(
            !first_view.style_open,
            "suspended output leaked open styling: {first:?}"
        );
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\nl\n");
        let resumed = &raw[first.len()..];
        let expected_link = format!("{opener}l{closer}");
        assert!(
            resumed.contains(&expected_link),
            "resume did not emit one complete untorn OSC8 BEL opener/l/closer with intended URL: resumed={resumed:?}, raw={raw:?}"
        );
        assert_eq!(
            raw.matches(opener).count(),
            1,
            "stray OSC8 BEL opener leaked: {raw:?}"
        );
        assert_eq!(
            raw.matches(closer).count(),
            1,
            "stray OSC8 BEL closer leaked: {raw:?}"
        );
        assert!(raw.contains("l\x1b]8;;\x07"), "OSC8 BEL close torn: {raw:?}");
    }

    #[test]
    fn r_ui_p0_1_exact_width_wide_and_combining_graphemes_survive_chunks() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 6;
        let mut reply = Reply::default();
        reply.write(&mut out, "[中文](https://example.com)").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert_eq!(first_view.visible, "\n  中", "wide grapheme split: {first:?}");
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\n  中文\n");
        assert!(raw.contains("文\x1b[0m"), "wide grapheme/reset torn: {raw:?}");
        assert!(raw.contains("\x1b]8;;\x1b\\"), "wide tail OSC torn: {raw:?}");
        let line = view.visible.lines().find(|l| !l.is_empty()).unwrap();
        assert_eq!(UnicodeWidthStr::width(line), 6, "{raw:?}");

        let mut out = Screen::new(Vec::new(), true);
        out.width = 5;
        let mut reply = Reply::default();
        reply.write(&mut out, "x [e\u{301}](https://example.com)").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert_eq!(first_view.visible, "\n  x ", "combining grapheme split: {first:?}");
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\n  x e\u{301}\n");
        assert!(
            raw.contains("e\u{301}\x1b[0m"),
            "combining grapheme/reset torn: {raw:?}"
        );
        assert!(raw.contains("\x1b]8;;\x1b\\"), "combining tail OSC torn: {raw:?}");
        let line = view.visible.lines().find(|l| !l.is_empty()).unwrap();
        assert_eq!(UnicodeWidthStr::width(line), 5, "{raw:?}");
    }

    #[test]
    fn r_ui_p0_1_streaming_holds_flush_once_at_width_neighbors() {
        let chunks = [
            "**粗体** ",
            "[👩\u{200d}💻](https://example.com) ",
            "`代码` e\u{301}",
        ];
        let full: String = chunks.concat();
        for width in [7usize, 8, 9] {
            let mut reference = Screen::new(Vec::new(), true);
            reference.width = width;
            let mut one = Reply::default();
            one.write(&mut reference, &full).unwrap();
            one.finish(&mut reference).unwrap();
            let reference_raw = writer_prefix(&reference);
            let reference_view = parsed(&reference_raw);
            assert!(!reference_view.style_open && !reference_view.link_open, "{reference_raw:?}");
            assert_eq!(reference_view.visible.matches("粗体").count(), 1);
            assert_eq!(reference_view.visible.matches("👩\u{200d}💻").count(), 1);
            assert_eq!(reference_view.visible.matches("代码").count(), 1);
            assert_eq!(reference_view.visible.matches("e\u{301}").count(), 1);

            let mut out = Screen::new(Vec::new(), true);
            out.set_mode(Mode::Inline);
            out.pinned_dock = false;
            out.width = width;
            out.rows = 24;
            let mut state = State::default();
            let mut reply = Reply::default();
            let mut reply_raw = String::new();
            let mut streamed = String::new();
            for chunk in chunks {
                let before = out.writer.len();
                reply.write(&mut out, chunk).unwrap();
                let slice = String::from_utf8(out.writer[before..].to_vec()).unwrap();
                let view = parsed(&slice);
                assert!(!view.style_open && !view.link_open, "width {width}: {slice:?}");
                streamed.push_str(&view.visible);
                reply_raw.push_str(&slice);
                draw_input_at(&mut out, &mut state, width as u16, 24).unwrap();
                assert!(out.inline_drawn);
                out.restore().unwrap();
            }
            let before = out.writer.len();
            reply.finish(&mut out).unwrap();
            let slice = String::from_utf8(out.writer[before..].to_vec()).unwrap();
            let view = parsed(&slice);
            assert!(!view.style_open && !view.link_open, "width {width}: {slice:?}");
            streamed.push_str(&view.visible);
            reply_raw.push_str(&slice);
            let before_second = out.writer.len();
            reply.finish(&mut out).unwrap();
            assert_eq!(out.writer.len(), before_second, "second finish re-emitted held tail");
            let combined = parsed(&reply_raw);
            assert!(!combined.style_open && !combined.link_open, "{reply_raw:?}");
            assert_eq!(combined.visible, reference_view.visible, "width {width} changed streamed output");
            assert_eq!(streamed, reference_view.visible, "width {width} chunk boundaries split visible text");
            for token in ["粗体", "👩\u{200d}💻", "代码", "e\u{301}"] {
                assert_eq!(streamed.matches(token).count(), 1, "width {width}: {token} duplicated");
            }
        }
        for width in [1usize, 2] {
            let mut out = Screen::new(Vec::new(), true);
            out.width = width;
            let mut reply = Reply::default();
            let opener = "\x1b]8;;https://example.com\x07";
            let closer = "\x1b]8;;\x07";
            reply.edge = format!("{opener}l{closer}");
            reply.write(&mut out, "").unwrap();
            let first = writer_prefix(&out);
            let first_view = parsed(&first);
            assert!(!first_view.style_open && !first_view.link_open, "{first:?}");
            assert_eq!(first_view.visible, if width == 1 { "\n" } else { "\nl" });
            reply.finish(&mut out).unwrap();
            let after = String::from_utf8(out.writer.clone()).unwrap();
            let view = parsed(&after);
            assert!(!view.style_open && !view.link_open, "{after:?}");
            assert_eq!(view.visible, "\nl\n", "width {width}: BEL edge leaked or duplicated");
            assert_eq!(after.matches(opener).count(), 1);
            assert_eq!(after.matches(closer).count(), 1);
            let len = out.writer.len();
            reply.finish(&mut out).unwrap();
            assert_eq!(out.writer.len(), len, "second finish duplicated BEL edge");
        }
    }

    #[test]
    fn r_ui_p0_1_plain_and_nonmargin_controls_keep_streaming_intact() {
        let mut out = Screen::new(Vec::new(), false);
        out.width = 14;
        let mut reply = Reply::default();
        reply.write(&mut out, "hello **world**!").unwrap();
        assert!(reply.edge.is_empty(), "plain edge held: {:?}", reply.edge);
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        assert!(!raw.contains('\x1b'), "plain output gained ANSI: {raw:?}");
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\n  hello world!\n");

        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        let mut reply = Reply::default();
        reply.write(&mut out, "hello **world**!").unwrap();
        let prefix = writer_prefix(&out);
        let view = parsed(&prefix);
        assert!(!view.style_open && !view.link_open, "{prefix:?}");
        assert_eq!(view.visible, "\n  hello world!");
        assert!(
            prefix.contains("world\x1b[0m!"),
            "nonmargin reset was delayed or torn: {prefix:?}"
        );
        assert!(reply.edge.is_empty(), "nonmargin edge held: {:?}", reply.edge);
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert_eq!(view.visible, "\n  hello world!\n");
        assert!(!view.style_open && !view.link_open, "{raw:?}");
    }
}

#[cfg(test)]
mod r_ui_p0_1_deep {
    use super::*;
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Sgr {
        bold: bool,
        dim: bool,
        italic: bool,
        underline: bool,
        fg: Option<String>,
    }

    impl Default for Sgr {
        fn default() -> Self {
            Self {
                bold: false,
                dim: false,
                italic: false,
                underline: false,
                fg: None,
            }
        }
    }

    #[derive(Clone, Debug)]
    struct Cell {
        text: String,
        width: usize,
        continuation: bool,
        style: Sgr,
        link: Option<String>,
    }

    impl Default for Cell {
        fn default() -> Self {
            Self {
                text: " ".to_owned(),
                width: 1,
                continuation: false,
                style: Sgr::default(),
                link: None,
            }
        }
    }

    /// Small ANSI/OSC terminal-cell model for R-UI-P0-1. It tracks printable
    /// grapheme cells, SGR pen, OSC 8 links, cursor motion, clear, autowrap and
    /// wraps. Printable clusters are buffered across SGR/OSC pen changes so a
    /// ZWJ sequence interrupted by style escapes is still one cell cluster when
    /// it arrives in the same write.
    struct TermEmu {
        width: usize,
        height: usize,
        grid: Vec<Vec<Cell>>,
        row: usize,
        col: usize,
        pen: Sgr,
        link: Option<String>,
        autowrap: bool,
        saved: Option<(usize, usize, Sgr, Option<String>)>,
        wraps: usize,
        pending: Vec<(char, Sgr, Option<String>)>,
    }

    impl TermEmu {
        fn new(width: usize, height: usize) -> Self {
            Self {
                width,
                height,
                grid: vec![vec![Cell::default(); width]; height],
                row: 0,
                col: 0,
                pen: Sgr::default(),
                link: None,
                autowrap: true,
                saved: None,
                wraps: 0,
                pending: Vec::new(),
            }
        }

        fn row_text(&self, row: usize) -> String {
            self.grid[row].iter().map(|c| c.text.as_str()).collect()
        }

        fn row_visible_width(&self, row: usize) -> usize {
            self.row_text(row).trim_end().width()
        }

        fn scroll_up(&mut self) {
            self.grid.remove(0);
            self.grid.push(vec![Cell::default(); self.width]);
        }

        fn line_wrap(&mut self) {
            if self.col >= self.width || self.row + 1 >= self.height {
                // The next printable row after a full margin row is the next line;
                // at the bottom the page scrolls.
            }
            if self.row + 1 >= self.height {
                self.scroll_up();
                self.row = self.height - 1;
            } else {
                self.row += 1;
            }
            self.col = 0;
        }

        fn put_grapheme(&mut self, text: &str, cells: usize, style: Sgr, link: Option<String>) {
            if cells == 0 {
                if let Some(row) = self.grid.get_mut(self.row) {
                    if let Some(prev) = self.col.checked_sub(1).and_then(|i| row.get_mut(i)) {
                        prev.text.push_str(text);
                    }
                }
                return;
            }
            if self.autowrap {
                if self.col >= self.width
                    || (self.col > 0 && self.col + cells > self.width)
                {
                    self.line_wrap();
                    self.wraps += 1;
                }
            } else if self.col + cells > self.width {
                self.col = self.width.saturating_sub(cells);
            }
            if self.col + cells > self.width {
                return;
            }
            let start = self.col;
            self.grid[self.row][start] = Cell {
                text: text.to_owned(),
                width: cells,
                continuation: false,
                style: style.clone(),
                link: link.clone(),
            };
            for offset in 1..cells {
                self.grid[self.row][start + offset] = Cell {
                    text: String::new(),
                    width: 0,
                    continuation: true,
                    style: style.clone(),
                    link: link.clone(),
                };
            }
            self.col += cells;
        }

        fn flush_pending(&mut self) {
            if self.pending.is_empty() {
                return;
            }
            let entries = std::mem::take(&mut self.pending);
            let plain: String = entries.iter().map(|(ch, _, _)| *ch).collect();
            let mut char_index = 0usize;
            for grapheme in plain.graphemes(true) {
                let count = grapheme.chars().count();
                let (style, link) = {
                    let (_, style, link) = &entries[char_index];
                    (style.clone(), link.clone())
                };
                let cells = UnicodeWidthStr::width(grapheme);
                self.put_grapheme(grapheme, cells, style, link);
                char_index += count;
            }
        }

        fn clear_grid_range(&mut self, from_row: usize, from_col: usize) {
            for r in from_row..self.height {
                let start = if r == from_row { from_col } else { 0 };
                for c in start..self.width {
                    self.grid[r][c] = Cell::default();
                }
            }
        }

        fn apply_sgr(&mut self, params: &str) {
            let mut nums = Vec::new();
            if params.is_empty() {
                nums.push(0);
            } else {
                for part in params.split(';') {
                    nums.push(part.parse::<u16>().unwrap_or(0));
                }
            }
            let mut i = 0usize;
            while i < nums.len() {
                match nums[i] {
                    0 => self.pen = Sgr::default(),
                    1 => self.pen.bold = true,
                    2 => self.pen.dim = true,
                    3 => self.pen.italic = true,
                    4 => self.pen.underline = true,
                    22 => {
                        self.pen.bold = false;
                        self.pen.dim = false;
                    }
                    23 => self.pen.italic = false,
                    24 => self.pen.underline = false,
                    30..=37 => self.pen.fg = Some(format!("ansi:{}", nums[i])),
                    39 => self.pen.fg = None,
                    38 => {
                        if i + 1 < nums.len() && nums[i + 1] == 5 {
                            if i + 2 < nums.len() {
                                self.pen.fg = Some(format!("256:{}", nums[i + 2]));
                            }
                            i += 2;
                        } else if i + 1 < nums.len() && nums[i + 1] == 2 {
                            if i + 4 < nums.len() {
                                self.pen.fg = Some(format!(
                                    "rgb:{}:{}:{}",
                                    nums[i + 2],
                                    nums[i + 3],
                                    nums[i + 4]
                                ));
                            }
                            i += 4;
                        }
                    }
                    90..=97 => self.pen.fg = Some(format!("ansi:{}", nums[i])),
                    _ => {}
                }
                i += 1;
            }
        }

        fn feed(&mut self, raw: &str) {
            let bytes = raw.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                let ch = raw[i..].chars().next().unwrap();
                match ch {
                    '\x1b' => {
                        match bytes.get(i + 1).copied() {
                            Some(b'[') => {
                                let mut j = i + 2;
                                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                                    j += 1;
                                }
                                if j >= bytes.len() {
                                    self.pending.push((ch, self.pen.clone(), self.link.clone()));
                                    i += 1;
                                    continue;
                                }
                                let params = &raw[i + 2..j];
                                let final_byte = bytes[j];
                                if final_byte == b'm' {
                                    // SGR is a pen change inside a printable cluster.
                                    self.apply_sgr(params);
                                } else {
                                    self.flush_pending();
                                    let private = params.strip_prefix('?').unwrap_or(params);
                                    match final_byte {
                                        b'h' | b'l' => {
                                            let on = final_byte == b'h';
                                            if private == "7" {
                                                self.autowrap = on;
                                            }
                                        }
                                        b'A' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.row = self.row.saturating_sub(n);
                                        }
                                        b'B' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.row = (self.row + n).min(self.height - 1);
                                        }
                                        b'C' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.col = (self.col + n).min(self.width - 1);
                                        }
                                        b'D' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.col = self.col.saturating_sub(n);
                                        }
                                        b'G' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.col = (n - 1).min(self.width - 1);
                                        }
                                        b'H' | b'f' => {
                                            let mut parts = params.split(';');
                                            let r = parts
                                                .next()
                                                .and_then(|p| p.parse::<usize>().ok())
                                                .unwrap_or(1)
                                                .max(1);
                                            let c = parts
                                                .next()
                                                .and_then(|p| p.parse::<usize>().ok())
                                                .unwrap_or(1)
                                                .max(1);
                                            self.row = (r - 1).min(self.height - 1);
                                            self.col = (c - 1).min(self.width - 1);
                                        }
                                        b'J' => {
                                            let n = params.parse::<u16>().unwrap_or(0);
                                            match n {
                                                0 => self.clear_grid_range(self.row, self.col),
                                                1 => {
                                                    for r in 0..self.row {
                                                        for c in 0..self.width {
                                                            self.grid[r][c] = Cell::default();
                                                        }
                                                    }
                                                    for c in 0..=self.col.min(self.width - 1) {
                                                        self.grid[self.row][c] = Cell::default();
                                                    }
                                                }
                                                2 => {
                                                    self.clear_grid_range(0, 0);
                                                }
                                                _ => {}
                                            }
                                        }
                                        b'K' => {
                                            let n = params.parse::<u16>().unwrap_or(0);
                                            match n {
                                                0 => {
                                                    for c in self.col.min(self.width)..self.width {
                                                        self.grid[self.row][c] = Cell::default();
                                                    }
                                                }
                                                1 => {
                                                    for c in 0..=self.col.min(self.width - 1) {
                                                        self.grid[self.row][c] = Cell::default();
                                                    }
                                                }
                                                2 => {
                                                    for c in 0..self.width {
                                                        self.grid[self.row][c] = Cell::default();
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                        b's' => {
                                            self.saved = Some((
                                                self.row,
                                                self.col,
                                                self.pen.clone(),
                                                self.link.clone(),
                                            ));
                                        }
                                        b'u' => {
                                            if let Some((r, c, pen, link)) = self.saved.clone() {
                                                self.row = r;
                                                self.col = c;
                                                self.pen = pen;
                                                self.link = link;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                i = j + 1;
                            }
                            Some(b']') => {
                                let mut j = i + 2;
                                let mut end = None;
                                while j < bytes.len() {
                                    if bytes[j] == 0x07 {
                                        end = Some((j, j + 1));
                                        break;
                                    }
                                    if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                                        end = Some((j, j + 0));
                                        break;
                                    }
                                    j += 1;
                                }
                                if let Some((payload_end, next)) = end {
                                    let payload = &raw[i + 2..payload_end];
                                    if let Some(rest) = payload.strip_prefix("8;")
                                        && let Some((_params, uri)) = rest.split_once(';')
                                    {
                                        self.link = (!uri.is_empty()).then(|| uri.to_owned());
                                    }
                                    i = if next == payload_end {
                                        payload_end + 2
                                    } else {
                                        next
                                    };
                                } else {
                                    i = bytes.len();
                                }
                            }
                            Some(b'7') => {
                                self.flush_pending();
                                self.saved = Some((
                                    self.row,
                                    self.col,
                                    self.pen.clone(),
                                    self.link.clone(),
                                ));
                                i += 2;
                            }
                            Some(b'8') => {
                                self.flush_pending();
                                if let Some((r, c, pen, link)) = self.saved.clone() {
                                    self.row = r;
                                    self.col = c;
                                    self.pen = pen;
                                    self.link = link;
                                }
                                i += 2;
                            }
                            Some(b'\\' | b'=' | b'>') => {
                                i += 2;
                            }
                            _ => {
                                self.flush_pending();
                                i += 2;
                            }
                        }
                    }
                    '\r' => {
                        self.flush_pending();
                        self.col = 0;
                        i += 1;
                    }
                    '\n' => {
                        self.flush_pending();
                        if self.row + 1 >= self.height {
                            self.scroll_up();
                            self.row = self.height - 1;
                        } else {
                            self.row += 1;
                        }
                        i += 1;
                    }
                    '\t' => {
                        self.flush_pending();
                        let next = ((self.col / 8) + 1) * 8;
                        self.col = next.min(self.width - 1);
                        i += 1;
                    }
                    c if c < ' ' => {
                        i += 1;
                    }
                    _ => {
                        self.pending.push((ch, self.pen.clone(), self.link.clone()));
                        i += ch.len_utf8();
                    }
                }
            }
            self.flush_pending();
        }

        fn feed_bytes(&mut self, bytes: &[u8]) {
            let text = std::str::from_utf8(bytes).expect("terminal output is UTF-8");
            self.feed(text);
        }
    }


    fn parse_stream(raw: &str) -> std::result::Result<(String, bool, bool), String> {
        let b = raw.as_bytes();
        let mut i = 0usize;
        let mut visible = String::new();
        let mut style_open = false;
        let mut link_open = false;
        while i < b.len() {
            match b[i] {
                0x1b => match b.get(i + 1).copied() {
                    Some(b'[') => {
                        let mut j = i + 2;
                        while j < b.len() && !(0x40..=0x7e).contains(&b[j]) {
                            if b[j] == 0x1b {
                                return Err(format!("ESC interrupted CSI at byte {j} in {raw:?}"));
                            }
                            j += 1;
                        }
                        if j >= b.len() {
                            return Err(format!("unterminated CSI at end of {raw:?}"));
                        }
                        let params = &raw[i + 2..j];
                        if b[j] == b'm' {
                            let reset = params.is_empty()
                                || params.split(';').all(|part| part.is_empty() || part == "0");
                            style_open = !reset;
                        }
                        i = j + 1;
                    }
                    Some(b']') => {
                        let mut j = i + 2;
                        let end = loop {
                            if j >= b.len() {
                                return Err(format!("unterminated OSC at end of {raw:?}"));
                            }
                            if b[j] == 0x07 {
                                break j + 1;
                            }
                            if b[j] == 0x1b {
                                if b.get(j + 1) == Some(&b'\\') {
                                    break j + 2;
                                }
                                return Err(format!("ESC interrupted OSC before terminator in {raw:?}"));
                            }
                            j += 1;
                        };
                        let payload = &raw[i + 2..j];
                        if let Some(rest) = payload.strip_prefix("8;")
                            && let Some((_params, uri)) = rest.split_once(';')
                        {
                            link_open = !uri.is_empty();
                        }
                        i = end;
                    }
                    Some(b'7' | b'8' | b'=' | b'>' | b'\\') => i += 2,
                    other => return Err(format!("invalid ESC {other:?} at byte {i} in {raw:?}")),
                },
                0x0d => i += 1,
                0x0a => {
                    visible.push('\n');
                    i += 1;
                }
                c if c < 0x20 => {
                    return Err(format!("unexpected control 0x{c:02x} at byte {i} in {raw:?}"));
                }
                _ => {
                    let ch = raw[i..].chars().next().unwrap();
                    visible.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
        Ok((visible, style_open, link_open))
    }

    fn parsed_local(raw: &str) -> (String, bool, bool) {
        parse_stream(raw).unwrap_or_else(|error| panic!("malformed terminal stream: {error}"))
    }

    fn feed_since(out: &Screen<Vec<u8>>, start: usize, term: &mut TermEmu) -> usize {
        term.feed_bytes(&out.writer[start..]);
        out.writer.len()
    }

    #[test]
    fn r_ui_p0_1_red_dock_redraw_keeps_link_style_and_wraps_bang_once() {
        let mut out = Screen::new(Vec::new(), true);
        out.set_mode(Mode::Inline);
        out.pinned_dock = false;
        out.width = 80;
        out.rows = 24;
        let mut state = State::default();
        let mut reply = Reply::default();
        let mut term = TermEmu::new(80, 24);
        let mut fed = 0usize;

        let chunk = format!("{} [link](https://example.com)", "x".repeat(73));
        reply.write(&mut out, &chunk).unwrap();
        fed = feed_since(&out, fed, &mut term);
        // Reachability: the production Markdown path emits OSC 8 with ST, not BEL.
        let first = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            first.contains("\x1b]8;;https://example.com\x1b\\"),
            "Markdown link did not reach production ST OSC8: {first:?}"
        );
        assert!(!first.contains('\x07'), "Markdown emitted BEL OSC8: {first:?}");

        // The real inline dock redraw starts at the saved transcript column and
        // repaints the bottom rows through production draw_input_at.
        draw_input_at(&mut out, &mut state, 80, 24).unwrap();
        fed = feed_since(&out, fed, &mut term);
        assert!(out.inline_drawn, "dock redraw did not arm inline_drawn");
        let dock_row = term.row_text(2);
        assert!(dock_row.contains('─'), "dock divider missing: {dock_row:?}");
        assert!(
            term.row_text(3).contains('›'),
            "dock prompt missing: {:?}",
            term.row_text(3)
        );
        for r in 2..24 {
            for (c, cell) in term.grid[r].iter().enumerate() {
                if cell.text.trim().is_empty() || cell.continuation {
                    continue;
                }
                assert!(
                    cell.link.is_none(),
                    "dock cell ({r},{c}) inherited transcript link {:?}: {:?}",
                    cell.link,
                    cell.text
                );
                assert!(
                    !(cell.style.underline && cell.style.fg.is_some()),
                    "dock cell ({r},{c}) inherited link styling {:?}: {:?}",
                    cell.style,
                    cell.text
                );
            }
        }

        // Restoring the transcript cursor is the production inline restore: it
        // erases the dock and moves back to the saved transcript column.
        out.restore().unwrap();
        fed = feed_since(&out, fed, &mut term);
        assert!(!out.inline_drawn, "restore did not disarm inline_drawn");
        assert!(
            term.row_text(2).trim().is_empty(),
            "restore did not clear the dock row: {:?}",
            term.row_text(2)
        );

        let wraps_before = term.wraps;
        reply.write(&mut out, "!\n").unwrap();
        let _ = feed_since(&out, fed, &mut term);
        reply.finish(&mut out).unwrap();

        let expected_row1 = format!("  {} link", "x".repeat(73));
        assert_eq!(
            term.row_text(1).trim_end(),
            expected_row1,
            "final transcript row drifted"
        );
        let link_style = term.grid[1][76].style.clone();
        assert!(
            link_style.underline && link_style.fg.is_some(),
            "link styling missing: {link_style:?}"
        );
        for (offset, letter) in "link".chars().enumerate() {
            let cell = &term.grid[1][76 + offset];
            assert_eq!(cell.text, letter.to_string(), "letter {letter} moved");
            assert_eq!(
                cell.link.as_deref(),
                Some("https://example.com"),
                "letter {letter} lost its OSC8 link"
            );
            assert_eq!(cell.style, link_style, "letter {letter} lost link styling");
        }
        assert_eq!(
            term.row_text(2).trim_end(),
            "!",
            "! did not land on the next row alone"
        );
        assert!(term.row_visible_width(3) == 0, "extra row after !: {:?}", term.row_text(3));
        assert_eq!(
            term.wraps - wraps_before,
            1,
            "! must wrap exactly once (row1={:?}, row2={:?})",
            term.row_text(1),
            term.row_text(2)
        );
    }

    #[test]
    fn r_ui_p0_1_red_ansi_interrupted_zwj_cluster_holds_whole_at_margin() {
        let mut out = Screen::new(Vec::new(), true);
        out.set_mode(Mode::Inline);
        out.pinned_dock = false;
        out.width = 80;
        out.rows = 24;
        let mut state = State::default();
        let mut reply = Reply::default();
        let mut term = TermEmu::new(80, 24);

        let chunk = format!("{} [👩**\u{200d}💻**](https://example.com)", "x".repeat(75));
        reply.write(&mut out, &chunk).unwrap();
        let mut fed = feed_since(&out, 0, &mut term);

        let held = strip_ansi_line(&reply.edge);
        assert_eq!(
            held, "👩\u{200d}💻",
            "margin hold split the ANSI-interrupted ZWJ grapheme: edge={:?}, emitted={:?}",
            reply.edge,
            String::from_utf8_lossy(&out.writer)
        );
        assert_eq!(
            held.graphemes(true).count(),
            1,
            "held edge is not one grapheme: {held:?}"
        );
        let expected_prefix = format!("  {} ", "x".repeat(75));
        let row1 = term.row_text(1);
        let first_raw = String::from_utf8(out.writer.clone()).unwrap();
        let (first_visible, first_style, first_link) =
            parse_stream(&first_raw).unwrap_or_else(|e| panic!("malformed first stream: {e}"));
        assert_eq!(
            first_visible,
            format!("\n{expected_prefix}"),
            "emitted prefix did not keep the exact trailing space: first={first_raw:?}"
        );
        assert!(
            !first_style && !first_link,
            "emitted prefix leaked open style/link before hold: first={first_raw:?}"
        );
        assert_eq!(
            row1,
            format!("{expected_prefix}  "),
            "row1 cells did not match exact emitted prefix including trailing space: row1={row1:?}"
        );
        assert_eq!(
            term.col,
            78,
            "pre-dock cursor column is not 78 after exact emitted prefix: row1={row1:?}"
        );
        assert!(
            !term.row_text(1).contains('👩') && !term.row_text(1).contains('💻'),
            "emoji leaked before the hold boundary: {:?}",
            term.row_text(1)
        );

        draw_input_at(&mut out, &mut state, 80, 24).unwrap();
        fed = feed_since(&out, fed, &mut term);
        assert!(term.row_text(2).contains('─'), "dock missing during ZWJ hold");
        for r in 2..24 {
            for (c, cell) in term.grid[r].iter().enumerate() {
                if cell.text.trim().is_empty() || cell.continuation {
                    continue;
                }
                assert!(
                    cell.link.is_none(),
                    "dock cell ({r},{c}) linked during held ZWJ: {:?}",
                    cell.link
                );
            }
        }

        out.restore().unwrap();
        fed = feed_since(&out, fed, &mut term);
        assert!(term.row_text(2).trim().is_empty(), "dock not erased: {:?}", term.row_text(2));

        let wraps_before = term.wraps;
        reply.write(&mut out, "!\n").unwrap();
        let _ = feed_since(&out, fed, &mut term);
        reply.finish(&mut out).unwrap();

        let expected = format!("  {} 👩\u{200d}💻", "x".repeat(75));
        assert_eq!(
            term.row_text(1).trim_end(),
            expected,
            "ZWJ cluster split or moved after hold release"
        );
        let emoji = &term.grid[1][78];
        assert_eq!(emoji.text, "👩\u{200d}💻", "emoji cluster was not kept whole");
        assert_eq!(emoji.width, 2, "emoji should occupy two cells");
        assert_eq!(
            emoji.link.as_deref(),
            Some("https://example.com"),
            "emoji lost its OSC8 link"
        );
        assert!(
            emoji.style.underline && emoji.style.fg.is_some(),
            "emoji lost link styling: {:?}",
            emoji.style
        );
        let tail = &term.grid[1][79];
        assert!(tail.continuation && tail.link.as_deref() == Some("https://example.com"));
        assert_eq!(term.row_text(2).trim_end(), "!", "! did not wrap once after emoji");
        assert!(term.row_visible_width(3) == 0, "extra row after !: {:?}", term.row_text(3));
        assert_eq!(term.wraps - wraps_before, 1, "! wrap count drifted");
    }

    #[test]
    fn r_ui_p0_1_accents_hold_whole_combining_cluster_independently() {
        let mut out = Screen::new(Vec::new(), true);
        out.set_mode(Mode::Inline);
        out.width = 5;
        out.rows = 24;
        let mut reply = Reply::default();
        reply.write(&mut out, "x [e\u{301}](https://example.com)").unwrap();
        let first = String::from_utf8(out.writer.clone()).unwrap();
        let (first_visible, _first_style, _first_link) = parsed_local(&first);
        assert_eq!(
            first_visible, "\n  x ",
            "combining accent was not held whole: {first:?}"
        );
        assert_eq!(
            strip_ansi_line(&reply.edge),
            "e\u{301}",
            "held accent cluster split: {:?}",
            reply.edge
        );
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let (visible, style_open, link_open) = parsed_local(&raw);
        assert!(!style_open && !link_open, "{raw:?}");
        assert_eq!(visible, "\n  x e\u{301}\n");
        let line = visible.lines().find(|l| !l.is_empty()).unwrap();
        assert_eq!(UnicodeWidthStr::width(line), 5, "{raw:?}");
    }

    #[test]
    fn r_ui_p0_1_reachability_documents_seeded_bel_csi_vs_production_st() {
        // Production Markdown links are the reachable ST OSC8 path.
        let mut out = Screen::new(Vec::new(), true);
        let mut reply = Reply::default();
        reply.write(&mut out, "[link](https://example.com)\n").unwrap();
        reply.finish(&mut out).unwrap();
        let link_raw = String::from_utf8(out.writer).unwrap();
        assert!(
            link_raw.contains("\x1b]8;;https://example.com\x1b\\"),
            "production Markdown did not emit OSC8 ST: {link_raw:?}"
        );
        assert!(!link_raw.contains('\x07'), "production link used BEL: {link_raw:?}");

        // Raw CSI and BEL are not reachable through Markdown text: clean strips
        // ESC/BEL before the renderer, so only the direct-seeded edge tests cover
        // those sequence shapes.
        let mut raw_out = Screen::new(Vec::new(), true);
        let mut raw_reply = Reply::default();
        raw_reply
            .write(&mut raw_out, "a\x1b[31mb\x1b]8;;x\x07c\n")
            .unwrap();
        raw_reply.finish(&mut raw_out).unwrap();
        let raw = String::from_utf8(raw_out.writer).unwrap();
        assert!(
            !raw.contains("\x1b[31m") && !raw.contains("\x07") && !raw.contains("\x1b]8;"),
            "raw control sequence survived production input: {raw:?}"
        );

        // Actual dock redraw + inline restore is reachable from the production
        // input functions, not only by setting Screen flags directly.
        let mut dock_out = Screen::new(Vec::new(), true);
        dock_out.set_mode(Mode::Inline);
        dock_out.width = 80;
        dock_out.rows = 24;
        let mut state = State::default();
        draw_input_at(&mut dock_out, &mut state, 80, 24).unwrap();
        let first_dock = String::from_utf8(dock_out.writer.clone()).unwrap();
        assert!(dock_out.inline_drawn, "dock draw did not mark inline_drawn");
        assert!(first_dock.contains('─'), "dock did not paint divider: {first_dock:?}");
        // A changed inline footer redraw uses the production synchronized frame.
        state.status = "probe".into();
        dock_out.writer.clear();
        draw_input_at(&mut dock_out, &mut state, 80, 24).unwrap();
        let dock_raw = String::from_utf8(dock_out.writer.clone()).unwrap();
        assert!(dock_raw.contains("\x1b[?2026h"), "dock redraw lacked sync frame: {dock_raw:?}");
        assert!(dock_raw.contains("\x1b[?2026l"), "dock redraw lacked sync close: {dock_raw:?}");
        assert!(dock_raw.contains("probe"), "dock redraw did not reflect status: {dock_raw:?}");
        dock_out.writer.clear();
        dock_out.restore().unwrap();
        let restore_raw = String::from_utf8(dock_out.writer).unwrap();
        assert!(!dock_out.inline_drawn, "restore did not clear inline_drawn");
        assert!(
            restore_raw.contains("\x1b[J") || restore_raw.contains("\x1b[0J"),
            "inline restore did not clear the dock: {restore_raw:?}"
        );
    }

    #[test]
    fn r_ui_p0_1_timing_probe_chunks_no_timing_assertions() {
        use std::hint::black_box;
        use std::time::{Duration, Instant};

        fn probe(label: &str, chunk: &str, expect_hold: bool, iterations: usize) -> String {
            let mut total = Duration::ZERO;
            for iter in 0..iterations + 10 {
                let mut out = Screen::new(Vec::new(), true);
                out.set_mode(Mode::Inline);
                out.width = 80;
                out.rows = 24;
                let mut reply = Reply::default();
                let start = Instant::now();
                reply.write(&mut out, black_box(chunk)).unwrap();
                let elapsed = start.elapsed();
                if iter >= 10 {
                    total += elapsed;
                }
                assert_eq!(
                    !reply.edge.is_empty(),
                    expect_hold,
                    "{label}: wrong hold path for chunk len {}",
                    chunk.len()
                );
                black_box(out.writer.len());
            }
            let avg_ns = total.as_nanos() / iterations as u128;
            format!("{label}: {avg_ns} ns/write over {iterations} iterations (input bytes {})\n", chunk.len())
        }

        let plain_exact = "x".repeat(78);
        let styled_exact = format!("{} [ab](https://example.com)", "x".repeat(75));
        let long_exact = "x".repeat(78 + 80 * 16);
        let one_short = "x".repeat(77);
        let cases = [
            ("plain exact-width", plain_exact.as_str(), true, 400usize),
            ("styled exact-width", styled_exact.as_str(), true, 400usize),
            ("long exact", long_exact.as_str(), true, 80usize),
            ("one-short control", one_short.as_str(), false, 400usize),
        ];
        let mut report = String::new();
        report.push_str("R-UI-P0-1 repeatable Reply::write timing probe (no timing assertions)\n");
        report.push_str("width=80 inline color=true; fresh Screen+Reply per write; avg excludes 10 warmups\n");
        for (label, chunk, expect_hold, iterations) in cases {
            report.push_str(&probe(label, chunk, expect_hold, iterations));
        }
        let path = std::env::temp_dir().join("r_ui_p0_1_timing_probe.txt");
        let _ = std::fs::write(&path, &report);
        print!("{report}");
    }
}
#[cfg(test)]
mod reply248 {
    use super::*;

    #[test]
    fn reply248_visible_ascii_prefix_before_trailing_resets() {
        assert_eq!(last_visible_start("d\x1b[0m"), Some(0));
        assert_eq!(last_visible_start("abc\x1b[31m\x1b[0m"), Some(2));
        assert_eq!(last_visible_start("ab\x1b[m"), Some(1));
    }

    #[test]
    fn reply248_escape_only_tail_is_none() {
        assert_eq!(last_visible_start("\x1b[0m"), None);
        assert_eq!(last_visible_start("\x1b[31m\x1b[0m"), None);
        assert_eq!(
            last_visible_start("\x1b]8;;https://example.com\x1b\\\x1b]8;;\x1b\\"),
            None
        );
    }

    #[test]
    fn reply248_incomplete_esc_progress() {
        assert_eq!(last_visible_start("\x1b["), Some(1));
        assert_eq!(last_visible_start("\x1b[31"), Some(3));
        assert_eq!(last_visible_start("x\x1b"), Some(1));
        assert_eq!(last_visible_start("x\x1b["), Some(2));
    }

    #[test]
    fn reply248_adjacent_spans_select_last_span() {
        assert_eq!(last_visible_start("a\x1b[31mb\x1b[32mc"), Some(7));
        assert_eq!(last_visible_start("a\x1b[31mb\x1b[32mcd\x1b[0m"), Some(13));
    }

    #[test]
    fn reply248_malformed_input_advances() {
        assert_eq!(last_visible_start("a\x1bZb\x1b[0m"), Some(3));
        assert_eq!(last_visible_start("a\x1b]8;;unterminated"), Some(17));
        assert_eq!(last_visible_start("a\x1b\x1b[0m"), Some(1));
        assert_eq!(last_visible_start("ab\x1bZcd\x1b[0m"), Some(5));
    }
}
#[cfg(test)]
mod reply254 {
    use super::*;

    fn assert_tail_column_matches(tail: &str, width: usize, col: usize) {
        let expected = measure(tail, width, col, |_| {}).1;
        let actual = reply_tail_column(tail, width, col);
        assert_eq!(
            actual, expected,
            "reply_tail_column mismatch: tail={tail:?} width={width} col={col}"
        );
    }

    fn probe_tails() -> Vec<String> {
        let long_ascii = "The quick brown fox jumps over the lazy dog. 0123456789 ".repeat(7);
        let long_plain = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".repeat(3);
        let long_styled = format!(
            "\x1b[31m{}\x1b[0m",
            "abcdefghijklmnopqrstuvwxyz0123456789".repeat(3)
        );
        let long_bel = format!(
            "\x1b]8;;https://example.com/a/very/long/path\x07{}\x1b]8;;\x07",
            "abcdefghijklmnopqrstuvwxyz0123456789".repeat(3)
        );
        let long_st = format!(
            "\x1b]8;;https://example.com/a/very/long/path\x1b\\{}\x1b]8;;\x1b\\",
            "abcdefghijklmnopqrstuvwxyz0123456789".repeat(3)
        );
        let mut tails = vec![
            String::new(),
            "a".into(),
            "ab".into(),
            "abcd".into(),
            "hello world".into(),
            long_ascii,
            long_plain,
            "\x1b[0m".into(),
            "\x1b[m".into(),
            "\x1b[31m".into(),
            "abc\x1b[0m".into(),
            "\x1b[31mabc\x1b[0m".into(),
            "\x1b[1;31mabcdefgh\x1b[0m".into(),
            long_styled,
            "\x1b]8;;https://example.com\x07".into(),
            "\x1b]8;;https://example.com\x07link\x1b]8;;\x07".into(),
            "\x1b]8;;https://example.com\x1b\\".into(),
            "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\".into(),
            long_bel,
            long_st,
            "\x1b[31m\x1b[0m".into(),
            "\x1b[0m\x1b[m\x1b[31m".into(),
            "\x1b]8;;u\x07\x1b]8;;\x07".into(),
            "\x1b]8;;u\x1b\\\x1b]8;;\x1b\\".into(),
            "\x1b".into(),
            "\x1b[".into(),
            "\x1b[31".into(),
            "\x1b[?25".into(),
            "\x1bZ".into(),
            "a\x1bZb\x1b[0m".into(),
            "\x1b\x1b[0m".into(),
            "\x1b]8;;unterminated".into(),
            "\x1b]8;;https://x\x1b".into(),
            "\t".into(),
            "a\tb".into(),
            "\t\t\t".into(),
            "1234567\tX".into(),
            "\x1b[31m\t\x1b[0m".into(),
            "\x00".into(),
            "\x01abc".into(),
            "abc\x7f".into(),
            "\x07".into(),
            "\r".into(),
            "a\nb".into(),
            "\x00\x01\x02\x1b[31mok\x1b[0m".into(),
            "👨‍👩‍👧‍👦".into(),
            "a👨‍👩‍👧‍👦b".into(),
            "👩‍💻".into(),
            "e\u{301}".into(),
            "中文abc".into(),
            "a\u{200d}b".into(),
            "\x1b[31m👨\u{200d}👩\u{200d}👧\x1b[0m".into(),
            "x\x1b]8;;https://example.com\x1b\\👨‍👩‍👧‍👦\x1b]8;;\x1b\\".into(),
            "a\u{301}b\x1b[0m".into(),
        ];
        tails.shrink_to_fit();
        tails
    }

    #[test]
    fn reply254_differential_widths_columns_and_categories() {
        let tails = probe_tails();
        for &width in &[0usize, 1, 2, 4, 80] {
            for col in (0..=width).chain([width + 1, width + 2, width + 8]) {
                for tail in &tails {
                    assert_tail_column_matches(tail, width, col);
                }
            }
        }
    }

    #[test]
    fn reply254_csi_and_osc8_bel_st_differential() {
        let cases = [
            "\x1b[0m",
            "\x1b[m",
            "\x1b[31;1m",
            "x\x1b[0m",
            "\x1b[31mbold\x1b[0m",
            "plain \x1b[32mgreen\x1b[0m tail",
            "\x1b[38;5;196mred\x1b[0m",
            "\x1b]8;;https://example.com\x07",
            "\x1b]8;;https://example.com\x07a\x1b]8;;\x07",
            "\x1b]8;;https://example.com\x07abcdefghij\x1b]8;;\x07",
            "\x1b]8;;https://example.com\x1b\\",
            "\x1b]8;;https://example.com\x1b\\a\x1b]8;;\x1b\\",
            "\x1b]8;;https://example.com\x1b\\abcdefghij\x1b]8;;\x1b\\",
            "\x1b[31m\x1b]8;;https://example.com\x1b\\linked bold\x1b[0m\x1b]8;;\x1b\\",
            "\x1b[31mab\x1b[0m\x1b]8;;u\x07cd\x1b]8;;\x07",
        ];
        for &width in &[0usize, 1, 2, 4, 80] {
            for col in (0..=width).chain([width + 1, width + 8]) {
                for tail in cases {
                    assert_tail_column_matches(tail, width, col);
                }
            }
        }
    }

    #[test]
    fn reply254_ascii_wraps_pending_and_above_margin() {
        let tails = [
            "",
            "a",
            "abcdefgh",
            "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
            "word1 word2 word3 word4 word5 word6 word7 word8 word9",
            "\x1b[0m",
            "\x1b[31m\x1b[0m",
            "\x1b[31mabcdefghijklmnopqrstuvwxyz\x1b[0m",
        ];
        for &width in &[0usize, 1, 2, 4, 80] {
            let columns: Vec<usize> = (0..=width).chain([width + 1, width + 2, width + 8]).collect();
            for &col in &columns {
                for tail in tails {
                    assert_tail_column_matches(tail, width, col);
                }
            }
        }
    }

    #[test]
    fn reply254_malformed_tabs_controls_and_unicode_zwj_differential() {
        let cases = [
            "\x1b",
            "\x1b[",
            "\x1b[31",
            "\x1b[?",
            "\x1bZ",
            "a\x1bZb",
            "\x1b\x1b[0m",
            "\x1b]8;;unterminated",
            "\x1b]8;;https://example.com\x1b",
            "\x1b]8;;https://example.com\x1b[0m",
            "\t",
            "\t\t",
            "a\tb\tc",
            "\x1b[31m\t\x1b[0m",
            "\x00",
            "\x01\x02",
            "\x7f",
            "\r",
            "a\rb",
            "\x07",
            "a\x07b",
            "\x1b[31m\x00abc\x1b[0m",
            "👨‍👩‍👧‍👦",
            "a👨‍👩‍👧‍👦b",
            "👩‍💻x",
            "中文",
            "e\u{301}",
            "a\u{200d}b",
            "\x1b[31m👨\u{200d}👩\u{200d}👧\u{200d}👦\x1b[0m",
            "\x1b]8;;https://example.com\x07👨‍👩‍👧‍👦\x1b]8;;\x07",
        ];
        for &width in &[0usize, 1, 2, 4, 80] {
            for col in (0..=width).chain([width + 1, width + 8]) {
                for tail in cases {
                    assert_tail_column_matches(tail, width, col);
                }
            }
        }
    }
}
