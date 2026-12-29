#[allow(unused_imports)]
use super::*;

impl<W: Write> Screen<W> {
    pub(crate) fn new(writer: W, color: bool) -> Self {
        let (columns, rows) = terminal::size().unwrap_or((80, 24));
        Self {
            writer,
            density: Density::Rich,
            collapse_tools: false,
            verbose_tools: false,
            tool_history: Vec::new(),
            new_output: false,
            expanded: true,
            color,
            inline: false,
            pinned_dock: false,
            inline_drawn: false,
            inline_up: 0,
            inline_row_widths: Vec::new(),
            inline_cursor_col: 0,
            inline_footer: None,
            clips_initial_page: false,
            clips_inline_rows: false,
            inline_midline: false,
            inline_row: 0,
            lines: Default::default(),
            lines_bytes: 0,
            row_cache: Default::default(),
            evicted_rows: 0,
            history_loaded_from: 0,
            alternate: false,
            base: 0,
            banner: None,
            column: 0,
            width: usize::from(columns.max(1)),
            rows: rows.max(1),
            plain_draft: 0,
            held: false,
            hide_gutter: true,
            dirty: false,
        }
    }

    pub(crate) fn set_mode(&mut self, mode: Mode) {
        self.inline = mode == Mode::Inline;
        self.alternate = !self.inline;
        self.clips_initial_page = self.inline && std::env::var("TERM").is_ok_and(|t| t.starts_with("rxvt"));
        // xterm-256color alone is not an identifier: WT/VTE also advertise it.
        self.clips_inline_rows = self.clips_initial_page || std::env::var_os("TMUX").is_some()
            || std::env::var_os("XTERM_VERSION").is_some()
            || std::env::var("TERM").is_ok_and(|t| t.starts_with("screen") || t.starts_with("tmux"));
    }

    pub(crate) fn enforce_budget(&mut self) {
        while self.lines.len() > TRANSCRIPT_MAX_LINES || self.lines_bytes > TRANSCRIPT_MAX_BYTES {
            let line = self.lines.pop_front().unwrap();
            self.row_cache.pop_front();
            self.lines_bytes -= line.len();
            self.base += 1;
            if self.held {
                self.evicted_rows += line_row_count(&line, self.width);
                self.dirty = true;
            }
        }
    }

    pub(crate) fn row_count(&self, index: usize) -> usize {
        let cache = &self.row_cache[index];
        let (width, count) = cache.get();
        if width == self.width && width != 0 { return count; }
        let count = line_row_count(&self.lines[index], self.width);
        cache.set((self.width, count));
        count
    }

    pub(crate) fn hides_gutter(&self) -> bool { self.held && self.hide_gutter }

    pub(crate) fn append(&mut self, text: &str) -> io::Result<()> {
        if self.held && !text.is_empty() { self.new_output = true; }
        let expanded;
        let text = if text.contains('\t') {
            expanded = text.replace('\t', "    ");
            &expanded
        } else { text };
        let (rows_added, new_col) = measure(text, self.width, self.column, |_| {});
        self.column = new_col;
        if self.inline {
            let max_row = self.rows.saturating_sub(1);
            let added = u16::try_from(rows_added).unwrap_or(max_row);
            self.inline_row = self.inline_row.saturating_add(added).min(max_row);
        }
        if self.color || self.alternate {
            for part in text.split_inclusive('\n') {
                if self.lines.back().is_none_or(|line| line.ends_with('\n')) {
                    self.lines.push_back(String::new());
                    self.row_cache.push_back(Default::default());
                }
                self.lines.back_mut().unwrap().push_str(part);
                self.row_cache.back().unwrap().set((0, 0));
                self.lines_bytes += part.len();
                self.enforce_budget();
            }
            if self.held { return Ok(()); }
        }
        self.write_all(text.replace('\n', "\r\n").as_bytes())
    }

    pub(crate) fn uses_decstbm(&self) -> bool {
        !self.inline || self.pinned_dock
    }

    /// A screen too short for a DECSTBM region lets transcript rows overlap
    /// the pinned dock. At a fresh line, clear the overlapping dock rows before
    /// printing so dock residue never trails the notice: an ambiguously wide
    /// glyph can wrap the last punctuation onto the old prompt row, so the
    /// erase runs to the bottom of the screen rather than one row. It stays
    /// before the write, so it needs no guessed display width, cannot clip an
    /// exact-fit line and never touches earlier text. A held viewport writes
    /// nothing, so it clears nothing either.
    pub(crate) fn clear_overlapping_dock_before_line(&mut self) -> io::Result<()> {
        if self.color
            && self.inline
            && self.pinned_dock
            && !self.held
            && self.rows.saturating_sub(FOOTER) < 2
            && self.column == 0
        {
            queue!(self.writer, Clear(ClearType::FromCursorDown))?;
        }
        Ok(())
    }

    pub(crate) fn save(&mut self) -> io::Result<()> {
        if self.color && self.uses_decstbm() && !self.held {
            tty::note_saved_cursor_midline(self.column != 0);
            queue!(self.writer, cursor::SavePosition)?;
        }
        Ok(())
    }

    pub(crate) fn restore(&mut self) -> io::Result<()> {
        // A redraw can arrive before the resize event.
        let (width, rows) = if self.inline_drawn && !self.pinned_dock {
            terminal::size().map(|(w, h)| (usize::from(w.max(1)), h.max(1))).unwrap_or((self.width, self.rows))
        } else {
            (self.width, self.rows)
        };
        self.restore_at(width, rows)
    }

    pub(crate) fn restore_at(&mut self, width: usize, rows: u16) -> io::Result<()> {
        if self.color && self.inline && !self.pinned_dock {
            if self.inline_drawn {
                let width = width.max(1);
                let rows = rows.max(1);
                let clipped_banner = self.clips_initial_page && width != self.width
                    && self.banner.as_ref().is_some_and(|mark| {
                        mark.start == 0 && self.base == 0 && mark.lines == self.lines.len()
                            && mark.lines == usize::from(self.inline_row)
                            && mark.lines + self.inline_row_widths.len() <= usize::from(rows)
                    });
                let logical_up = self.inline_up;
                self.inline_row = self.inline_row.min(rows.saturating_sub(self.inline_row_widths.len() as u16));
                if width < self.width && !self.clips_inline_rows {
                    // The cursor is on the prompt (the status for a list). Only
                    // preceding rows and the cursor prefix add to MoveUp. ED
                    // clears the suffix and any wrapped status rows below it.
                    let cursor = usize::from(self.inline_up);
                    let wraps = |cells: usize| cells.saturating_sub(1) / width;
                    let mut physical = 0;
                    for (i, &cells) in self.inline_row_widths.iter().enumerate() {
                        if i == cursor {
                            let prefix = (self.inline_cursor_col / width).min(wraps(cells));
                            self.inline_up = (physical + prefix).min(usize::from(rows - 1)) as u16;
                        }
                        physical += 1 + wraps(cells);
                    }
                    let top = usize::from(rows).saturating_sub(physical) as u16;
                    self.inline_row = self.inline_row.min(top);
                }
                // A clipped initial banner is still entirely ours. Replace it
                // together with the prompt, never replay into user scrollback.
                if clipped_banner {
                    self.inline_up = logical_up + self.lines.len() as u16;
                }
                self.inline_up = self.inline_up.min(rows - 1);
                self.width = width;
                queue!(self.writer, cursor::Hide)?;
                if self.inline_up > 0 { queue!(self.writer, cursor::MoveUp(self.inline_up))?; }
                queue!(self.writer, cursor::MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
                if clipped_banner {
                    self.reflow_banner(width);
                    for line in &self.lines {
                        self.writer.write_all(line.replace('\n', "\r\n").as_bytes())?;
                    }
                    self.inline_row = self.lines.len() as u16;
                }
                // Hard breaks survive growth. Keep the actual cursor anchor;
                // jumping to a guessed bottom row can leave holes in the transcript.
                if self.inline_midline && self.inline_up + 1 < rows {
                    queue!(self.writer, cursor::MoveUp(1), cursor::MoveToColumn(self.column.min(self.width) as u16))?;
                }
                self.inline_drawn = false;
                self.inline_up = 0;
                self.inline_row_widths.clear();
                self.inline_cursor_col = 0;
                self.inline_footer = None;
                self.inline_midline = false;
            }
        } else if self.color {
            queue!(self.writer, cursor::RestorePosition)?;
        } else if self.plain_draft != 0 {
            write!(self.writer, "\r{}\r", " ".repeat(self.plain_draft))?;
            self.plain_draft = 0;
        }
        Ok(())
    }

    /// Forgets the cached transcript and the banner's place in it: the next repaint has
    /// nothing of the old page to replay.
    pub(crate) fn forget(&mut self) {
        self.lines.clear();
        self.row_cache.clear();
        self.lines_bytes = 0;
        self.evicted_rows = 0;
        self.base = 0;
        self.banner = None;
        self.column = 0;
        self.dirty = false;
        self.new_output = false;
        self.tool_history.clear();
    }

    /// Draws the cached banner again for `width`, its rows replaced in place by the new
    /// frame's; the rows after it keep their place. A banner the deque has evicted, in
    /// whole or in part, is left as it is: it is off the page anyway.
    pub(crate) fn reflow_banner(&mut self, width: usize) {
        let Some(mut mark) = self.banner.take() else {
            return;
        };
        if mark.width == width {
            self.banner = Some(mark);
            return;
        }
        let Some(offset) = mark.start.checked_sub(self.base) else {
            return;
        };
        let Some(end) = offset.checked_add(mark.lines) else {
            return;
        };
        if end > self.lines.len() { return; }
        let text = crate::render::banner(width, mark.sigil, mark.compact, self.color, &mark.path, &mark.model, &mark.mode);
        let fresh: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
        self.lines_bytes -= self.lines.drain(offset..end).map(|s| s.len()).sum::<usize>();
        self.row_cache.drain(offset..end);
        self.lines_bytes += text.len();
        for (index, line) in fresh.iter().enumerate() {
            self.lines.insert(offset + index, line.clone());
            self.row_cache.insert(offset + index, Default::default());
        }
        self.enforce_budget();
        mark.lines = fresh.len();
        mark.width = width;
        self.banner = Some(mark);
    }
}

impl State {
    pub(crate) fn set_running_agent_titles(&mut self, titles: Vec<String>) -> bool {
        if self.running_agent_titles == titles { return false; }
        self.running_agent_titles = titles;
        true
    }

    pub(crate) fn record_activity(&mut self, event: &crate::progress::Event) -> bool {
        match event {
            // Subagent tool calls are tracked authoritatively via `sync_agents`; a wrapper
            // row here would only duplicate the per-agent rows.
            crate::progress::Event::ToolStart { call_id, name, title }
                if name != "subagent" =>
            {
                self.activity.on_tool_start(call_id.as_deref(), name, title);
                true
            }
            crate::progress::Event::ToolEnd { call_id, name, status, elapsed, summary, .. }
                if name != "subagent" =>
            {
                self.activity.on_tool_done(call_id.as_deref(), Some(summary.as_str()), *status, *elapsed);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn restore_checklist(&mut self, _chat: &crate::Chat, _history: &[serde_json::Value]) {
        // AGY-style ephemeral checklist: never re-pin historical checklists onto an idle dock
        // after /resume or /fork. Full task history remains accessible anytime via `/tasks`.
        self.task_steps.clear();
        self.checklist.clear();
        self.turn_active = false;
    }

    pub(crate) fn task_progress(&mut self, event: &crate::progress::Event) -> bool {
        let crate::progress::Event::TasksUpdated { tasks, done } = event else { return false };
        let total = tasks.len();
        self.task_steps = tasks
            .iter()
            .filter_map(|t| {
                let text = safe(t["text"].as_str().unwrap_or_default())
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let status = t["status"].as_str().unwrap_or("pending").to_owned();
                if text.is_empty() && status.is_empty() {
                    None
                } else {
                    Some(TaskStep { text, status })
                }
            })
            .collect();
        self.turn_active = !self.task_steps.is_empty();
        self.checklist = if total == 0 {
            String::new()
        } else if *done == total {
            format!("[{done}/{total}] ✓")
        } else {
            let text = tasks.iter().find(|t| t["status"] == "in_progress")
                .or_else(|| tasks.iter().find(|t| t["status"] == "pending"))
                .and_then(|t| t["text"].as_str()).unwrap_or_default();
            if text.is_empty() {
                format!("[{done}/{total}] ⊘")
            } else {
                format!("[{done}/{total}] ▸ {}", safe(text).split_whitespace().collect::<Vec<_>>().join(" "))
            }
        };
        true
    }

    pub(crate) fn task_panel_lines(&self, width: usize, max_rows: usize, color: bool) -> Vec<String> {
        if self.task_steps.is_empty() || width < 12 || max_rows < 2 {
            return Vec::new();
        }
        let total = self.task_steps.len();
        let done = self.task_steps.iter().filter(|s| s.status == "completed").count();
        let mut out = Vec::new();
        let header_plain = if done == total {
            format!("  ✓ 任务清单 · {done}/{total}")
        } else {
            format!("  ▸ 任务清单 · {done}/{total}")
        };
        let header = styled(inline_clip(&header_plain, width), if done == total { "1;32" } else { "1;36" }, color);
        out.push(header);

        // Center sliding window on the active `in_progress` (or next `pending`) step so
        // short terminals NEVER truncate off the currently running task row.
        let avail = max_rows.saturating_sub(1);
        let max_visible = avail.min(5);
        let (start, end) = if total <= max_visible {
            (0, total)
        } else {
            let step_slots = if max_visible >= 2 { max_visible - 1 } else { max_visible };
            let focus = self
                .task_steps
                .iter()
                .position(|s| s.status == "in_progress")
                .or_else(|| self.task_steps.iter().position(|s| s.status == "pending"))
                .unwrap_or(total.saturating_sub(1));
            let s = if step_slots <= 1 {
                focus
            } else {
                focus.saturating_sub(1).min(total - step_slots)
            };
            (s, (s + step_slots).min(total))
        };
        for step in &self.task_steps[start..end] {
            let (glyph, g_style, t_style) = match step.status.as_str() {
                "completed" => ("✓", "32", "2"),
                "in_progress" => ("▸", "1;36", "1"),
                "failed" => ("✗", "1;31", "31"),
                "skipped" => ("–", "2", "2"),
                _ => ("○", "2", ""),
            };
            let title = inline_clip(&step.text, width.saturating_sub(6));
            let line = if color {
                let g = styled(glyph, g_style, true);
                let t = if t_style.is_empty() { title.to_owned() } else { styled(title, t_style, true) };
                format!("    {g} {t}")
            } else {
                format!("    {glyph} {title}")
            };
            out.push(line);
        }
        if end < total && out.len() < max_rows {
            let more = format!("    … +{} 项", total - end);
            out.push(styled(inline_clip(&more, width), "2", color));
        }
        out
    }

    /// Bottom status text with the persistent subagent badge appended, so the count stays
    /// visible regardless of terminal height or dock mode.
    pub(crate) fn status_text(&self) -> String {
        let badge = self.activity.subagent_summary_badge();
        match (badge, self.status.is_empty()) {
            (Some(badge), true) => badge,
            (Some(badge), false) if !self.status.contains(&badge) => {
                format!("{} · {badge}", self.status)
            }
            (Some(_), false) => self.status.clone(),
            (None, _) => self.status.clone(),
        }
    }
    pub(crate) fn input_divider(&self, width: usize, color: bool) -> String {
        const DOT: &str = " · ";
        const SEP: &str = "  /  ";
        let total = self.running_agent_titles.len();
        // Always prioritize live running subagents in the divider even when a task checklist is active.
        let (queued, completed) = self.agent_counts;
        let failed = self.activity.subagent_counts().3;
        let done_in_activity = self.activity.subagent_counts().2;
        let completed = completed.max(done_in_activity);
        if total == 0 {
            if queued + completed + failed == 0 {
                if !self.checklist.is_empty() {
                    return styled(clip(&self.checklist, width).trim_end(), "1", color);
                }
                return styled(&"─".repeat(width), "2", color);
            }
            // Nothing running, but the turn still has queued/finished agents to report.
            let dot = styled(DOT, "2", color);
            let mut parts = vec![format!("{}{dot}0 running", styled("Agents", "1", color))];
            if queued > 0 {
                parts.push(format!("{queued} queued"));
            }
            parts.push(format!("{completed} done"));
            if failed > 0 {
                parts.push(format!("{failed} failed"));
            }
            return styled(clip(&parts.join(DOT), width), "1", color);
        }
        let count = total.to_string();
        let mut header = "Agents ·  running".width() + count.len();
        if width < header {
            let mut line = styled(clip(&count, width), "1", color);
            if width >= count.len() + " running".len() { line.push_str(" running"); }
            return line;
        }
        let dot = styled(DOT, "2", color);
        let sep = styled(SEP, "2", color);
        let mut line = format!("Agents{dot}{} running", styled(&count, "1", color));
        let extra = {
            let mut extra = String::new();
            if queued > 0 {
                extra.push_str(&format!("{DOT}{queued} queued"));
            }
            extra.push_str(&format!("{DOT}{completed} done"));
            if failed > 0 {
                extra.push_str(&format!("{DOT}{failed} failed"));
            }
            extra
        };
        if queued + completed + failed > 0 && width >= header + extra.width() + 2 {
            header += extra.width();
            line.push_str(&extra);
        }
        let titles: Vec<_> = self
            .running_agent_titles
            .iter()
            .map(|s| safe(s).replace(['\n', '\t', '\u{2028}', '\u{2029}'], " "))
            .filter(|s| !s.trim().is_empty())
            .take(3)
            .collect();
        // Reserve the hidden count and separators before sharing cells among titles.
        for shown in (1..=titles.len()).rev() {
            let more = if shown < total { format!("+{}", total - shown) } else { String::new() };
            let fixed = header + DOT.width() + more.len() + SEP.width() * (shown - 1 + usize::from(!more.is_empty()));
            let mut left = width.saturating_sub(fixed);
            // Fit short titles first, leaving the rest for longer ones in queue order.
            let mut sizes = [0; 3];
            for (i, title) in titles[..shown].iter().enumerate() { sizes[i] = title.trim().width(); }
            let mut order = [0, 1, 2];
            order[..shown].sort_unstable_by_key(|&i| sizes[i]);
            let mut budgets = [0; 3];
            for (n, &i) in order[..shown].iter().enumerate() {
                budgets[i] = sizes[i].min(left / (shown - n));
                left -= budgets[i];
            }
            if (0..shown).any(|i| budgets[i] < sizes[i].min(3)) { continue; }
            line.push_str(&dot);
            for (i, title) in titles[..shown].iter().enumerate() {
                if i > 0 { line.push_str(&sep); }
                let title = title.trim();
                if sizes[i] > budgets[i] {
                    line.push_str(clip(title, budgets[i] - 1));
                    line.push('…');
                } else { line.push_str(title); }
            }
            if !more.is_empty() {
                line.push_str(&sep);
                line.push_str(&styled(&more, "1", color));
            }
            break;
        }
        line
    }
}
