use super::*;

mod part2;
#[allow(unused_imports)]
pub(crate) use part2::*;
mod part3;
#[allow(unused_imports)]
pub(crate) use part3::*;

pub(crate) struct ToolDetail {
    pub(crate) title: Option<String>,
    pub(crate) summary: String,
    pub(crate) status: crate::progress::ToolStatus,
    pub(crate) elapsed: std::time::Duration,
    pub(crate) preview: Vec<String>,
}

pub(crate) fn tool_time(elapsed: std::time::Duration) -> String {
    if elapsed.as_secs() > 0 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else {
        format!("{}ms", elapsed.as_millis())
    }
}

pub(crate) fn format_tool_title(title: &str, width: usize, verbose: bool) -> String {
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
    pub(crate) fn show_marquee(&self, out: &mut Screen<impl Write>, name: &str) -> io::Result<()> {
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

    pub(crate) fn show(&self, out: &mut Screen<impl Write>) -> io::Result<()> {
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
pub(crate) struct ToolBatch {
    pub(crate) count: usize,
    pub(crate) partial: usize,
    pub(crate) elapsed: std::time::Duration,
}

pub(crate) const SPOKEN_CAP: usize = 1600;

#[derive(Default)]
pub(crate) struct Reply {
    pub(crate) tools: ToolBatch,
    pub(crate) usage:crate::model::Usage,
    pub(crate) md: Markdown,
    pub(crate) started: bool,
    pub(crate) newline: bool,
    pub(crate) thought_text: String,
    pub(crate) thought_shown: bool,
    pub(crate) thought_continues: bool,
    pub(crate) edge: String,
    pub(crate) active_tools: Vec<(Option<String>, String)>,
    pub(crate) spoken_buf: String,
    // Set once a write was clipped by SPOKEN_CAP; cleared only by take_spoken().
    pub(crate) spoken_capped: bool,
}

impl Reply {
    pub(crate) fn flush_thought(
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

    pub(crate) fn write(&mut self, out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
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

    pub(crate) fn active_tool_status(&self, width: usize) -> String {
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

    pub(crate) fn clear_pending_tools(&mut self) {
        self.thought_shown = false;
        self.thought_continues = false;
        self.active_tools.clear();
    }

    pub(crate) fn flush_pending_tools(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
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

    pub(crate) fn flush_tools(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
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

    pub(crate) fn finish(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
        self.flush_tools(out)?;
        self.finish_text(out)
    }

    pub(crate) fn take_spoken(&mut self) -> String {
        self.spoken_capped = false;
        std::mem::take(&mut self.spoken_buf)
    }

    pub(crate) fn finish_text(&mut self, out: &mut Screen<impl Write>) -> io::Result<()> {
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
pub(crate) fn reply_tail_column(tail: &str, width: usize, col: usize) -> usize {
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
pub(crate) fn last_visible_start(tail: &str) -> Option<usize> {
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
pub(crate) fn stripped(text: &str) -> (String, Vec<usize>) {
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
pub(crate) fn detach_style(line: &mut String, split: usize) -> String {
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

pub(crate) fn extract_message_text(content: &serde_json::Value) -> String {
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

pub(crate) fn format_replayed_tool_output(raw: &str, avail_w: usize) -> (bool, Vec<String>) {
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

pub(crate) fn replayed_tool_output_is_error(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(status) = val.get("status").and_then(serde_json::Value::as_i64)
    {
        return status != 0;
    }
    trimmed.starts_with("error:") || trimmed.starts_with("tool error")
}

pub(crate) fn show_messages(out: &mut Screen<impl Write>, messages: &[serde_json::Value]) -> io::Result<()> {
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

pub(crate) fn compact_tool_args(raw: &str, max_w: usize) -> String {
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

pub(crate) fn progress(out: &mut Screen<impl Write>, item: &str) -> io::Result<()> {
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
    pub(crate) fn update(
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

pub(crate) fn start_job(chat: &crate::Chat, job: Job) -> Running {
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
