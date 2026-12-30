use super::*;

pub(crate) fn draw_input_at(out: &mut Screen<impl Write>, state: &mut State, columns: u16, rows: u16) -> io::Result<()> {
    // Reserve the rightmost cell even for a selected menu row or a full hint:
    // ConPTY can wrap as soon as that cell is written.
    let width = usize::from(columns.saturating_sub(1));
    if out.inline && !out.pinned_dock {
        let width = usize::from(columns.saturating_sub(2));
        if try_draw_inline_footer_inplace(out, state, columns, rows, width)? {
            return Ok(());
        }
        let sync = out.inline_drawn;
        if sync {
            write!(out, "\x1b[?2026h")?;
        }
        out.restore_at(usize::from(columns), rows)?;
        out.width = usize::from(columns);
        out.rows = rows;
        let res = draw_input_row_inline(out, state, width, rows);
        if sync {
            let _ = write!(out, "\x1b[?2026l");
            let _ = out.flush();
        }
        return res;
    }
    if grid_changed(out, columns, rows) {
        resized(out, state, columns, rows, true)?;
    }
    let color = out.color;
    let approval = approval_view(state, width);
    let prompt = choice_view(state, width);
    let list = approval.is_some() || prompt.is_some();
    let entries = if list { Vec::new() } else { state.entries() };
    if !entries.is_empty() {
        state.selected = state.selected.min(entries.len() - 1);
    }
    let menu = if list { None } else { state.shown() };
    let size = page_size(rows);
    let start = state.selected / size * size;
    let end = (start + size).min(entries.len());
    let board = if !list && entries.is_empty() && state.board.open {
        state.board.lines(width, rows)
    } else {
        Vec::new()
    };
    let max_panel = usize::from(rows.saturating_sub(FOOTER + 3)).min(8);
    let has_subagents = state.turn_active && state.activity.has_subagents();
    let has_act = state.activity.has_live() || has_subagents;
    let mut dock_panel: Vec<String> = Vec::new();
    let mut rendered_subagents_in_dock = false;
    if !list && entries.is_empty() && board.is_empty() && max_panel >= 1 {
        let has_tasks = state.turn_active && !state.task_steps.is_empty();
        if has_tasks && has_act {
            if max_panel == 1 {
                // task_panel_lines requires >= 2 rows, so give the single row to
                // the live activity/subagent header instead of rendering neither.
                let act_lines = state.activity.lines(width, 1, color);
                rendered_subagents_in_dock = !act_lines.is_empty();
                dock_panel.extend(act_lines);
            } else {
                // Subagent header + live progress are never starved by the task checklist:
                // reserve at least 2 rows when the panel can afford it, else the single header.
                let min_act = if max_panel >= 4 { 2 } else { 1 };
                let task_budget = if max_panel >= 5 { 3 } else { 2 }.min(max_panel);
                let task_budget = task_budget.min(max_panel.saturating_sub(min_act));
                let act_budget = max_panel.saturating_sub(task_budget);
                dock_panel.extend(state.task_panel_lines(width, task_budget, color));
                if act_budget > 0 {
                    let act_lines = state.activity.lines(width, act_budget, color);
                    rendered_subagents_in_dock = !act_lines.is_empty();
                    dock_panel.extend(act_lines);
                }
            }
        } else if has_tasks && max_panel >= 2 {
            dock_panel.extend(state.task_panel_lines(width, max_panel.min(6), color));
        } else if has_act {
            let act_lines = state.activity.lines(width, max_panel.min(6), color);
            rendered_subagents_in_dock = !act_lines.is_empty();
            dock_panel.extend(act_lines);
        } else if state.board.active() {
            let b_lines = state.board.lines(width, rows);
            rendered_subagents_in_dock = !b_lines.is_empty();
            dock_panel.extend(b_lines);
        }
        if dock_panel.len() > max_panel {
            dock_panel.truncate(max_panel);
        }
    }
    let interactive_menu = list || !entries.is_empty();
    let height = match (&approval, &prompt) {
        _ if !board.is_empty() => board.len() as u16,
        _ if !dock_panel.is_empty() => dock_panel.len() as u16,
        (Some(view), _) => list_height(view.actions.len(), rows),
        (_, Some((_, items))) => list_height(items.len(), rows),
        _ => (end.saturating_sub(start) as u16).min(rows.saturating_sub(FOOTER + 2)),
    };
    let (text, cursor) = state.prompt();
    let max_prompt_rows = usize::from(rows.saturating_sub(FOOTER + height + 2)).clamp(1, 6);
    let wrapped = wrap_prompt_lines(
        &text,
        cursor,
        width,
        max_prompt_rows,
        state.display_theme().prompt(color),
        color,
    );
    let prompt_rows = wrapped.lines.len() as u16;
    let extra_prompt = if list { 0 } else { prompt_rows.saturating_sub(1) };
    let reserved_above = height + extra_prompt;

    write!(out, "\x1b[?2026h")?;
    let draw_result = (|| -> io::Result<()> {
        if state.menu_rows != reserved_above {
            let old_reserved = state.menu_rows;
            if old_reserved != 0 && !interactive_menu && mouse_enabled() && !state.scrollable {
                queue_disable_mouse_capture(out)?;
            }
            if reserved_above > old_reserved {
                let grow = reserved_above - old_reserved;
                if interactive_menu && mouse_enabled() {
                    queue_enable_mouse_capture(out)?;
                }
                // Make room below the saved transcript cursor without overwriting native scrollback.
                queue!(out, cursor::RestorePosition)?;
                for _ in 0..grow {
                    writeln!(out)?;
                }
                queue!(out, cursor::MoveUp(grow), cursor::SavePosition)?;
                set_scroll_bottom(out, rows.saturating_sub(FOOTER + reserved_above))?;
            } else {
                // Reclaim rows freed by any overlay, including a wrapped draft
                // or closed menu. Bounded redraw stays inside the scroll region,
                // so native scrollback and the saved cursor survive; manual
                // review keeps its own viewport.
                let old_top = rows.saturating_sub(FOOTER + old_reserved);
                queue!(out, cursor::MoveTo(0, old_top), Clear(ClearType::FromCursorDown))?;
                let dock_shrunk = !interactive_menu && state.last_dock_panel_rows > dock_panel.len() as u16;
                if (!out.inline || dock_shrunk) && state.scroll.is_none() {
                    repaint_scroll_region(out, columns, rows, reserved_above)?;
                } else {
                    set_scroll_bottom(out, rows.saturating_sub(FOOTER + reserved_above))?;
                }
            }
            state.menu_rows = reserved_above;
        }
        state.last_dock_panel_rows = if interactive_menu { 0 } else { dock_panel.len() as u16 };
        let top = rows.saturating_sub(FOOTER + reserved_above);
        state.prompt_top = Some(top);
        queue!(
            out,
            cursor::Hide,
            cursor::MoveTo(0, top),
            Clear(ClearType::FromCursorDown)
        )?;
        if let Some(view) = &approval {
            return approval_rows(out, view, color, state.display_theme(), rows, width);
        }
        if let Some((view, items)) = &prompt {
            return list_rows(out, view, items, color, state.display_theme(), rows, width);
        }
        if !board.is_empty() {
            for (i, line) in board.iter().enumerate() {
                queue!(out, cursor::MoveTo(0, top + i as u16))?;
                inline_line(out, line, false)?;
            }
        } else if !dock_panel.is_empty() {
            for (i, line) in dock_panel.iter().enumerate() {
                queue!(out, cursor::MoveTo(0, top + i as u16))?;
                inline_line(out, line, false)?;
            }
        } else if state.search.is_none() && height > 0 {
            if let Some(picker) = &state.picker
                && picker.kind == Pick::Profile
            {
                let col = profile_label_col(picker, width);
                draw_profile_rows(
                    out,
                    &entries[start..end],
                    top,
                    state.selected - start,
                    col,
                    color,
                    state.display_theme(),
                    width,
                )?;
            } else {
                draw_rows(
                    out,
                    &entries[start..end],
                    top,
                    state.selected - start,
                    color,
                    state.display_theme(),
                    width,
                )?;
            }
        }
        let (mut hint, mut right) = footer_hint(state, &entries, start, end, height, width, menu);
        if state.scroll.is_some() {
            let review = crate::i18n::text(SCROLL_HINT);
            right = if out.new_output || out.dirty {
                hint = review.to_owned();
                "↓ 新输出 · End 回到底部"
            } else {
                review
            };
        }
        if !right.is_empty() {
            hint = status_line(&hint, right, width);
        }
        if rows >= FOOTER + extra_prompt {
            queue!(
                out,
                cursor::MoveTo(0, rows - FOOTER - extra_prompt),
                Clear(ClearType::CurrentLine)
            )?;
            // Keep the agent indicator (counts / running titles) whenever subagents exist
            // and the dock did not actually render a subagent/activity block (e.g. task-only dock).
            let divider = if !dock_panel.is_empty() && !(has_subagents && !rendered_subagents_in_dock) {
                styled(&"─".repeat(width), "2", color)
            } else {
                state.input_divider(width, color)
            };
            inline_line(out, &divider, false)?;
        }
        if rows >= 2 {
            queue!(
                out,
                cursor::MoveTo(0, rows - 1),
                Clear(ClearType::CurrentLine)
            )?;
            let status_rendered = styled(
                clip(&safe(&hint).replace(['\n', '\t'], " "), width),
                "2",
                color,
            );
            inline_line(out, &status_rendered, false)?;
        }
        let prompt_start_row = rows.saturating_sub(1 + prompt_rows);
        for (i, line_str) in wrapped.lines.iter().enumerate() {
            queue!(
                out,
                cursor::MoveTo(0, prompt_start_row + i as u16),
                Clear(ClearType::CurrentLine)
            )?;
            inline_line(out, line_str, false)?;
        }
        execute!(
            out,
            cursor::MoveTo(
                wrapped.cursor_col.min(width) as u16,
                prompt_start_row + wrapped.cursor_row as u16
            ),
            cursor::Show
        )
    })();
    let _ = write!(out, "\x1b[?2026l");
    let _ = out.flush();
    draw_result
}

pub(crate) struct WrappedPrompt {
    pub(crate) lines: Vec<String>,
    pub(crate) widths: Vec<usize>,
    pub(crate) cursor_row: usize,
    pub(crate) cursor_col: usize,
}

/// Soft-wraps the prompt draft across multiple terminal rows instead of scrolling
/// horizontally on a single line. Row 0 begins with `› `, continuation rows with `  `.
pub(crate) fn wrap_prompt_lines(
    text: &str,
    cursor: usize,
    width: usize,
    max_rows: usize,
    prompt_color: Option<&str>,
    color: bool,
) -> WrappedPrompt {
    let cursor = cursor.min(text.len());
    let avail = width.saturating_sub(2).max(1);
    let prefix_w = 2.min(width);
    let max_rows = max_rows.max(1);

    let mut plain_rows: Vec<(String, usize)> = vec![(String::new(), 0)];
    let mut cursor_row = 0usize;
    let mut cursor_col = prefix_w;
    let mut cursor_placed = false;

    for (idx, ch) in text.grapheme_indices(true) {
        let inside_grapheme = cursor > idx && cursor < idx + ch.len();
        // `\r\n` comes out of `grapheme_indices` as one cluster and a lone `\r` as its
        // own: neither equals `"\n"`, so both must end the row here, or the raw
        // carriage return reaches the terminal and pushes the dock down.
        if ch == "\n" || ch == "\r\n" || ch == "\r" {
            if idx == cursor {
                cursor_row = plain_rows.len() - 1;
                cursor_col = (prefix_w + plain_rows[cursor_row].1).min(width);
                cursor_placed = true;
            }
            plain_rows.push((String::new(), 0));
            continue;
        }
        let disp = if ch == "\t" { " " } else { ch };
        let cw = disp.width();
        let last = plain_rows.last_mut().unwrap();
        if last.1 > 0 && last.1 + cw > avail {
            plain_rows.push((String::new(), 0));
        }
        let row_idx = plain_rows.len() - 1;
        let last = plain_rows.last_mut().unwrap();
        if idx == cursor {
            cursor_row = row_idx;
            cursor_col = (prefix_w + last.1).min(width);
            cursor_placed = true;
        }
        if last.1 + cw <= avail || last.1 == 0 {
            last.0.push_str(disp);
            last.1 += cw;
        }
        if inside_grapheme {
            cursor_row = plain_rows.len() - 1;
            cursor_col = (prefix_w + plain_rows[cursor_row].1).min(width);
            cursor_placed = true;
        }
    }
    if !cursor_placed {
        cursor_row = plain_rows.len() - 1;
        cursor_col = (prefix_w + plain_rows[cursor_row].1).min(width);
    }

    let total = plain_rows.len();
    let (win_start, win_end) = if total <= max_rows {
        (0, total)
    } else {
        let start = cursor_row
            .saturating_add(1)
            .saturating_sub(max_rows)
            .min(total - max_rows);
        (start, start + max_rows)
    };
    let cursor_row = cursor_row.saturating_sub(win_start);

    let mut lines = Vec::with_capacity(win_end - win_start);
    let mut widths = Vec::with_capacity(win_end - win_start);
    for (vis_idx, (body, body_w)) in plain_rows[win_start..win_end].iter().enumerate() {
        let mut rendered = String::new();
        if win_start + vis_idx == 0 {
            if let Some(code) = prompt_color {
                rendered.push_str(code);
            }
            rendered.push_str(clip("› ", width));
            if color {
                rendered.push_str("\x1b[0m");
            }
        } else {
            rendered.push_str(clip("  ", width));
        }
        rendered.push_str(body);
        lines.push(rendered);
        widths.push((prefix_w + *body_w).min(width));
    }

    WrappedPrompt {
        lines,
        widths,
        cursor_row,
        cursor_col,
    }
}

#[cfg(test)]
mod tri11_tests {
    use super::wrap_prompt_lines;

    #[test]
    fn tri11_cursor_inside_grapheme_snaps_to_grapheme_end() {
        let text = "e\u{0301}abc\nxyz";
        let wrapped = wrap_prompt_lines(text, 1, 20, 6, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (0, 3));
        assert_ne!((wrapped.cursor_row, wrapped.cursor_col), (1, 5));
        assert_eq!(wrapped.lines, ["› e\u{0301}abc", "  xyz"]);
    }

    #[test]
    fn tri11_cursor_on_grapheme_boundary_is_unchanged() {
        let text = "e\u{0301}abc\nxyz";
        let wrapped = wrap_prompt_lines(text, 3, 20, 6, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (0, 3));
    }
}

// Hard row boundaries belong outside DECAWM-off. In particular, never leave
// autowrap disabled while returning to the streaming transcript.
pub(crate) fn inline_line(out: &mut impl Write, text: &str, newline: bool) -> io::Result<()> {
    write!(out, "\r\x1b[?7l{text}\x1b[?7h")?;
    if newline { write!(out, "\r\n") } else { queue!(out, Clear(ClearType::UntilNewLine)) }
}

pub(crate) fn inline_clip(text: &str, mut budget: usize) -> &str {
    for (i, cluster) in text.grapheme_indices(true) {
        let cells = cluster.width_cjk().max(cluster.width());
        if cells > budget { return text[..i].trim_end(); }
        budget -= cells;
    }
    text.trim_end()
}

// Keep the rule short even on a wide display: a terminal can reflow old
// cells on resize independently of its autowrap setting at write time.
pub(crate) fn inline_rule_width(width: usize) -> usize {
    width.min(40) / "─".width_cjk()
}

pub(crate) fn inline_hint_text(label: &str, right: &str, width: usize) -> String {
    let label = safe(label).replace(['\n', '\t'], " ");
    let right = safe(right).replace(['\n', '\t'], " ");
    let right = inline_clip(&right, width);
    if right.is_empty() { return inline_clip(&label, width).to_owned(); }
    const SEP: &str = "  ·  ";
    let budget = width.saturating_sub(right.width_cjk() + SEP.width_cjk());
    let left = inline_clip(&label, budget);
    if left.is_empty() { right.to_owned() } else { format!("{left}{SEP}{right}") }
}

pub(crate) fn build_inline_plain_footer(
    state: &State,
    color: bool,
    width: usize,
    rows: u16,
    hint_label: &str,
    hint_right: &str,
) -> (InlineFooterCache, Vec<usize>) {
    let divider = if !state.running_agent_titles.is_empty() {
        let line = state.input_divider(width, false);
        styled(inline_clip(&line, width), "1", color)
    } else if !state.checklist.is_empty() {
        styled(inline_clip(&state.checklist, width), "1", color)
    } else if state.board.active() {
        styled(&"─".repeat(inline_rule_width(width)), "2", color)
    } else {
        state.input_divider(inline_rule_width(width), color)
    };
    let divider_w = measure(&divider, usize::MAX, 0, |_| {}).1;

    let (text, cursor) = state.prompt();
    let max_prompt_rows = usize::from(rows.saturating_sub(FOOTER + 2)).clamp(1, 6);
    let wrapped = wrap_prompt_lines(
        &text,
        cursor,
        width,
        max_prompt_rows,
        state.display_theme().prompt(color),
        color,
    );

    let hint_plain = inline_hint_text(hint_label, hint_right, width);
    let hint_w = hint_plain.width();
    let hint = styled(&hint_plain, "2", color);

    let mut widths = Vec::with_capacity(wrapped.widths.len() + 2);
    widths.push(divider_w);
    widths.extend_from_slice(&wrapped.widths);
    widths.push(hint_w);

    (
        InlineFooterCache {
            width,
            rows,
            divider,
            prompt_lines: wrapped.lines,
            hint,
            cursor_row: wrapped.cursor_row,
            cursor_col: wrapped.cursor_col,
        },
        widths,
    )
}

pub(crate) fn try_draw_inline_footer_inplace(
    out: &mut Screen<impl Write>,
    state: &mut State,
    columns: u16,
    rows: u16,
    width: usize,
) -> io::Result<bool> {
    if state.board.active()
        || !out.inline_drawn
        || out.inline_midline
        || state.menu_rows != 0
        || out.width != usize::from(columns)
        || out.rows != rows
        || out.inline_footer.is_none()
    {
        return Ok(false);
    }
    let list = state.approval.is_some() || state.question.is_some() || state.update.prompting();
    if list {
        return Ok(false);
    }
    let entries = state.entries();
    if !entries.is_empty() {
        state.selected = state.selected.min(entries.len() - 1);
    }
    let size = page_size(rows);
    let start = state.selected / size * size;
    let end = (start + size).min(entries.len());
    let height = (end.saturating_sub(start) as u16).min(rows.saturating_sub(FOOTER + 2));
    if height != 0 {
        return Ok(false);
    }

    let (hint_label, hint_right) = footer_hint(state, &entries, start, end, height, width, None);
    let (next, widths) =
        build_inline_plain_footer(state, out.color, width, rows, &hint_label, hint_right);
    let Some(prev) = out.inline_footer.as_ref() else {
        return Ok(false);
    };
    if prev.prompt_lines.len() != next.prompt_lines.len() {
        return Ok(false);
    }
    if prev == &next {
        return Ok(true);
    }
    let divider_changed = prev.divider != next.divider;
    let prompt_changed: Vec<bool> = next
        .prompt_lines
        .iter()
        .enumerate()
        .map(|(i, line_str)| prev.prompt_lines[i] != *line_str)
        .collect();
    let hint_changed = prev.hint != next.hint;
    let mut cur_row: isize = prev.cursor_row as isize; // 0 = first prompt row, -1 = divider, N = hint
    let move_to_rel = |out: &mut Screen<_>, cur: &mut isize, target: isize| -> io::Result<()> {
        if target < *cur {
            queue!(out, cursor::MoveUp((*cur - target) as u16))?;
        } else if target > *cur {
            queue!(out, cursor::MoveDown((target - *cur) as u16))?;
        }
        *cur = target;
        Ok(())
    };

    write!(out, "\x1b[?2026h")?;
    queue!(out, cursor::Hide)?;
    if divider_changed {
        move_to_rel(out, &mut cur_row, -1)?;
        inline_line(out, &next.divider, false)?;
    }
    for (i, line_str) in next.prompt_lines.iter().enumerate() {
        if prompt_changed[i] {
            move_to_rel(out, &mut cur_row, i as isize)?;
            inline_line(out, line_str, false)?;
        }
    }
    if hint_changed {
        move_to_rel(out, &mut cur_row, next.prompt_lines.len() as isize)?;
        inline_line(out, &next.hint, false)?;
    }
    move_to_rel(out, &mut cur_row, next.cursor_row as isize)?;
    queue!(
        out,
        cursor::MoveToColumn(next.cursor_col as u16),
        cursor::Show
    )?;
    write!(out, "\x1b[?2026l")?;
    out.flush()?;
    out.inline_row_widths.clear();
    out.inline_row_widths.extend_from_slice(&widths);
    out.inline_up = 1 + next.cursor_row as u16;
    out.inline_cursor_col = next.cursor_col;
    out.inline_footer = Some(next);
    Ok(true)
}

pub(crate) fn draw_input_row_inline(
    out: &mut Screen<impl Write>, state: &mut State, width: usize, rows: u16,
) -> io::Result<()> {
    let color = out.color;
    let list = state.approval.is_some() || state.question.is_some() || state.update.prompting();
    let entries = if list { Vec::new() } else { state.entries() };
    if !entries.is_empty() {
        state.selected = state.selected.min(entries.len() - 1);
    }
    let menu = if list { None } else { state.shown() };
    let size = page_size(rows);
    let start = state.selected / size * size;
    let end = (start + size).min(entries.len());
    let height = (end.saturating_sub(start) as u16).min(rows.saturating_sub(FOOTER + 2));
    if height > 0 && state.menu_rows == 0 && mouse_enabled() {
        queue_enable_mouse_capture(out)?;
    } else if height == 0 && state.menu_rows != 0 && mouse_enabled() {
        queue_disable_mouse_capture(out)?;
    }
    state.menu_rows = height;
    queue!(out, cursor::Hide)?;
    if out.column != 0 {
        write!(out, "\r\n")?;
        out.inline_midline = true;
    }
    if let Some(view) = &approval_view(state, width) {
        let height = list_height(view.actions.len(), rows);
        out.inline_row = out.inline_row.min(rows.saturating_sub(height + FOOTER));
        return approval_inline(out, view, color, state.display_theme(), rows, width);
    }
    if let Some((view, items)) = choice_view(state, width) {
        let height = list_height(items.len(), rows);
        out.inline_row = out.inline_row.min(rows.saturating_sub(height + FOOTER));
        return list_inline(
            out,
            &view,
            &items,
            color,
            state.display_theme(),
            rows,
            width,
        );
    }
    if height > 0 {
        let selected_idx = state.selected - start;
        let theme = state.display_theme();
        if let Some(picker) = &state.picker
            && picker.kind == Pick::Profile
        {
            let col = profile_label_col(picker, width);
            for (offset, (name, description)) in entries[start..end].iter().enumerate() {
                let selected = offset == selected_idx;
                let (rendered, row_width) =
                    format_profile_row(name, description, selected, col, color, theme, width);
                queue!(out, Clear(ClearType::CurrentLine))?;
                out.inline_row_widths.push(row_width);
                inline_line(out, &rendered, true)?;
            }
        } else {
            for (offset, (name, description)) in entries[start..end].iter().enumerate() {
                let selected = offset == selected_idx;
                let label = if selected {
                    format!("[{name}]")
                } else {
                    format!(" {name}")
                };
                queue!(out, Clear(ClearType::CurrentLine))?;
                let row = safe(&row_text(&label, description)).replace(['\n', '\t'], " ");
                let row = inline_clip(&row, width);
                out.inline_row_widths.push(row.width());
                if selected && let Some(code) = theme.highlight(color) {
                    inline_line(out, &format!("{code}{row}\x1b[0m"), true)?;
                } else {
                    inline_line(out, row, true)?;
                }
            }
        }
    }
    let board: Vec<String> = if height == 0 {
        if state.board.open {
            state.board.lines(width, rows)
        } else if state.activity.has_subagents() {
            let budget = usize::from(rows.saturating_sub(FOOTER + 3)).min(4);
            let mut lines = state.activity.lines(width, budget, color);
            if lines.is_empty() {
                lines = state.board.lines(width, rows);
            }
            lines
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    for row in &board {
        queue!(out, Clear(ClearType::CurrentLine))?;
        out.inline_row_widths.push(layout::strip_ansi_line(row).width());
        inline_line(out, row, true)?;
    }
    let (hint, right) = footer_hint(state, &entries, start, end, height, width, menu);
    let height = height + board.len() as u16;
    let (footer, widths) = build_inline_plain_footer(
        state,
        color,
        width,
        rows.saturating_sub(height),
        &hint,
        right,
    );
    queue!(out, Clear(ClearType::CurrentLine))?;
    out.inline_row_widths.push(widths[0]);
    inline_line(out, &footer.divider, true)?;
    for (i, line_str) in footer.prompt_lines.iter().enumerate() {
        queue!(out, Clear(ClearType::CurrentLine))?;
        out.inline_row_widths.push(widths[1 + i]);
        inline_line(out, line_str, true)?;
    }
    out.inline_row_widths.push(*widths.last().unwrap_or(&0));
    queue!(out, Clear(ClearType::CurrentLine))?;
    inline_line(out, &footer.hint, false)?;
    out.inline_cursor_col = footer.cursor_col;
    let prompt_rows = footer.prompt_lines.len() as u16;
    let move_up_from_hint = prompt_rows.saturating_sub(footer.cursor_row as u16);
    execute!(
        out,
        cursor::MoveUp(move_up_from_hint),
        cursor::MoveToColumn(footer.cursor_col as u16),
        cursor::Show
    )?;
    out.inline_up = height + 1 + footer.cursor_row as u16;
    out.inline_drawn = true;
    out.inline_footer = if height == 0 && !out.inline_midline {
        Some(footer)
    } else {
        None
    };
    out.inline_row = out.inline_row.min(rows.saturating_sub(height + FOOTER));
    if height > 0 {
        let total = height + FOOTER;
        let max_top = rows.saturating_sub(total);
        let top = out
            .inline_row
            .saturating_add(u16::from(out.inline_midline))
            .min(max_top);
        state.prompt_top = Some(top);
    } else {
        state.prompt_top = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_p1_001_soft_wrap_boundary_cursor_stays_on_next_row() {
        // width 8 leaves 6 usable cells after the 2-cell prompt prefix.
        // "abcde" fills 5 cells; the wide "中" (2 cells) wraps to the next row.
        let wrapped = wrap_prompt_lines("abcde中", 5, 8, 4, None, false);
        assert_eq!(wrapped.lines, ["› abcde", "  中"]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (1, 2));

        // Same boundary with an ASCII grapheme that no longer fits.
        let wrapped = wrap_prompt_lines("abcdefg", 6, 8, 4, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (1, 2));

        // Cursor before a newline, mid-row and at end of draft stay unchanged.
        let wrapped = wrap_prompt_lines("abc\ndef", 3, 8, 4, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (0, 5));
        let wrapped = wrap_prompt_lines("abcde中", 2, 8, 4, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (0, 4));
        let text = "abcde中";
        let wrapped = wrap_prompt_lines(text, text.len(), 8, 4, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (1, 4));
    }

    #[test]
    fn r_ui_p0_002_crlf_breaks_row_like_lf() {
        // "\r\n" is one grapheme cluster: it must end the row like "\n" does, instead
        // of reaching the terminal raw and pushing the dock down.
        let wrapped = wrap_prompt_lines("abc\r\ndef", 3, 8, 4, None, false);
        assert_eq!(wrapped.lines, ["› abc", "  def"]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (0, 5));

        // The cursor just past the cluster opens the next row.
        let wrapped = wrap_prompt_lines("abc\r\ndef", 5, 8, 4, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (1, 2));

        // A lone carriage return ends the row the same way.
        let wrapped = wrap_prompt_lines("abc\rdef", 7, 8, 4, None, false);
        assert_eq!(wrapped.lines, ["› abc", "  def"]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (1, 5));
    }
}

#[cfg(test)]
mod editor235_qa {
    use super::*;

    #[test]
    fn editor235_wrap_prompt_lines_crlf_matches_lf_and_cursor() {
        let cases: &[(usize, usize, (usize, usize))] = &[
            (0, 0, (0, 2)),
            (1, 1, (0, 3)),
            (2, 2, (0, 4)),
            (3, 3, (0, 5)),
            (4, 5, (1, 2)),
            (6, 7, (1, 4)),
            (7, 8, (1, 5)),
        ];
        for &(lf_cursor, crlf_cursor, expected) in cases {
            let lf_wrapped = wrap_prompt_lines("abc\ndef", lf_cursor, 8, 4, None, false);
            let crlf_wrapped = wrap_prompt_lines("abc\r\ndef", crlf_cursor, 8, 4, None, false);
            assert_eq!(lf_wrapped.lines, ["› abc", "  def"], "LF lines at {lf_cursor}");
            assert_eq!(
                crlf_wrapped.lines, lf_wrapped.lines,
                "CRLF lines at {crlf_cursor}"
            );
            assert_eq!(
                (lf_wrapped.cursor_row, lf_wrapped.cursor_col),
                expected,
                "LF cursor at {lf_cursor}"
            );
            assert_eq!(
                (crlf_wrapped.cursor_row, crlf_wrapped.cursor_col),
                expected,
                "CRLF cursor at {crlf_cursor} equals LF {lf_cursor}"
            );
        }
    }

    #[test]
    fn editor235_wrap_prompt_lines_lone_cr_matches_lf_and_cursor() {
        let cases: &[(usize, (usize, usize))] = &[
            (0, (0, 2)),
            (1, (0, 3)),
            (2, (0, 4)),
            (3, (0, 5)),
            (4, (1, 2)),
            (6, (1, 4)),
            (7, (1, 5)),
        ];
        for &(cursor, expected) in cases {
            let lf_wrapped = wrap_prompt_lines("abc\ndef", cursor, 8, 4, None, false);
            let cr_wrapped = wrap_prompt_lines("abc\rdef", cursor, 8, 4, None, false);
            assert_eq!(lf_wrapped.lines, ["› abc", "  def"]);
            assert_eq!(
                cr_wrapped.lines, lf_wrapped.lines,
                "lone CR lines at {cursor}"
            );
            assert_eq!(
                (lf_wrapped.cursor_row, lf_wrapped.cursor_col),
                expected
            );
            assert_eq!(
                (cr_wrapped.cursor_row, cr_wrapped.cursor_col),
                expected,
                "lone CR cursor at {cursor}"
            );
        }
    }

    #[test]
    fn editor235_wrap_prompt_lines_trailing_crlf_and_cr_cursor() {
        let lf = wrap_prompt_lines("abc\n", 3, 8, 4, None, false);
        assert_eq!(lf.lines, ["› abc", "  "]);
        assert_eq!((lf.cursor_row, lf.cursor_col), (0, 5));
        let lf_end = wrap_prompt_lines("abc\n", 4, 8, 4, None, false);
        assert_eq!((lf_end.cursor_row, lf_end.cursor_col), (1, 2));

        let crlf = wrap_prompt_lines("abc\r\n", 3, 8, 4, None, false);
        assert_eq!(crlf.lines, lf.lines, "trailing CRLF ends the row");
        assert_eq!((crlf.cursor_row, crlf.cursor_col), (0, 5));
        let crlf_end = wrap_prompt_lines("abc\r\n", 5, 8, 4, None, false);
        assert_eq!(crlf_end.lines, lf.lines);
        assert_eq!(
            (crlf_end.cursor_row, crlf_end.cursor_col),
            (1, 2),
            "cursor after CRLF opens the next row"
        );

        let cr = wrap_prompt_lines("abc\r", 3, 8, 4, None, false);
        assert_eq!(cr.lines, lf.lines, "trailing lone CR ends the row");
        assert_eq!((cr.cursor_row, cr.cursor_col), (0, 5));
        let cr_end = wrap_prompt_lines("abc\r", 4, 8, 4, None, false);
        assert_eq!(cr_end.lines, lf.lines);
        assert_eq!(
            (cr_end.cursor_row, cr_end.cursor_col),
            (1, 2),
            "cursor after lone CR opens the next row"
        );
    }
}
