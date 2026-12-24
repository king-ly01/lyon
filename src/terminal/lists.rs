use super::*;

/// The rows a list prompt of `len` rows takes above the footer on a terminal of
/// `rows` rows: the header and every row, or what fits above the footer and the
/// two footer rows the scroll region keeps free.
pub(super) fn list_height(len: usize, rows: u16) -> u16 {
    (len as u16 + 1).min(rows.saturating_sub(FOOTER + 2))
}

/// Shared visible window `(height, start, shown)` for both Alternate and Inline list prompts.
pub(super) fn list_window(len: usize, selected: usize, rows: u16) -> (u16, usize, usize) {
    let height = list_height(len, rows);
    if height == 0 {
        return (0, 0, 0);
    }
    let shown = usize::from(height - 1).min(len);
    let start = selected
        .saturating_add(1)
        .saturating_sub(shown)
        .min(len.saturating_sub(shown));
    (height, start, shown)
}

pub(super) fn clip_tail(text: &str, width: usize) -> &str {
    if text.width() <= width {
        return text;
    }
    let mut used = 0;
    let mut start = text.len();
    for (i, c) in text.char_indices().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        start = i;
    }
    &text[start..]
}

/// A list prompt (the approval or the question) in Alternate mode: the header page
/// and a window of the rows in the menu area above the footer, cut to what fits on
/// a small screen and scrolled so the highlighted row stays visible, then the
/// separator, the hint on the input row and the status. Every key answers whether
/// or not a row is visible.
fn footer(view: &ListView, width: usize) -> (String, String) {
    let mut hints = approval_cells(&view.hint, width, if view.pinned_status { 1 } else { 2 }).into_iter();
    let first = hints.next().unwrap_or_default();
    let status = if view.pinned_status { clip_tail(&view.status, width).to_owned() }
        else { hints.next().unwrap_or_else(|| view.status.clone()) };
    (first, status)
}

fn choice_row(label: &str, note: &str, selected: bool, color: bool, theme: Theme, width: usize, inline: bool) -> (String, usize) {
    let label = if selected { format!("[{label}]") } else { format!(" {label}") };
    let row = safe(&row_text(&label, note)).replace(['\n', '\t'], " ");
    let row = if inline { inline_clip(&row, width) } else { clip(&row, width) };
    let line = if selected && let Some(code) = theme.highlight(color) {
        format!("{code}{row}\x1b[0m")
    } else { row.to_owned() };
    (line, row.width())
}

pub(super) fn list_rows(
    out: &mut Screen<impl Write>,
    view: &ListView,
    items: &[(impl AsRef<str>, impl AsRef<str>)],
    color: bool,
    theme: Theme,
    rows: u16,
    width: usize,
) -> io::Result<()> {
    let (height, start, shown) = list_window(items.len(), view.selected, rows);
    if height > 0 {
        let top = rows.saturating_sub(FOOTER + height);
        queue!(out, cursor::MoveTo(0, top))?;
        write!(out, "{}", styled(clip(&view.page, width), "1;33", color))?;
        draw_rows(
            out,
            &items[start..start + shown],
            top + 1,
            view.selected.saturating_sub(start),
            color,
            theme,
            width,
        )?;
    }
    let (first, rest) = footer(view, width);
    if rows >= FOOTER {
        queue!(out, cursor::MoveTo(0, rows - FOOTER))?;
        write!(out, "{}", styled(&"─".repeat(width), "2", color))?;
    }
    if rows >= 2 {
        queue!(out, cursor::MoveTo(0, rows - 2))?;
        write!(
            out,
            "{}",
            styled(&first, "1", color)
        )?;
    }
    if rows >= 1 {
        queue!(out, cursor::MoveTo(0, rows - 1))?;
        write!(out, "{}", styled(clip(&rest, width), "2", color))?;
    }
    execute!(out, cursor::Hide)
}

pub(super) fn global_auto_sandbox_note() -> &'static str {
    rule_book::local(
        "（全局自动批准保留可用沙箱，仍遵守 deny、ask、计划和网络限制）",
        " (Global auto keeps available sandboxes. Deny, ask, plan and network rules still apply.)",
    )
}

pub(super) fn approval_hint(rule: Option<&str>, once_only: bool, sandbox_choice: SandboxChoice) -> Cow<'static, str> {
    let hint = match sandbox_choice {
        SandboxChoice::Required { allow_session: true } => rule_book::local(
            "↑↓ 选择 · Enter 确认 · 5 仅本次 · 6 本会话无沙箱 · Esc 拒绝",
            "↑↓ select · Enter confirm · 5 once · 6 session · Esc deny",
        ),
        SandboxChoice::Required { .. } | SandboxChoice::Optional => rule_book::local(
            "↑↓ 选择 · Enter 确认 · 5 仅本次 · Esc 拒绝",
            "↑↓ select · Enter confirm · 5 once · Esc deny",
        ),
        SandboxChoice::None if once_only => rule_book::local("规则要求每次询问 · 1 允许一次 · 3/Esc 拒绝", "Ask rule · 1 once · 3/Esc deny"),
        SandboxChoice::None if rule.is_some() => rule_book::local("↑↓ 选择 · Enter 确认 · 4 全局记住此目标 · Esc 拒绝", "↑↓ select · Enter confirm · 4 remember globally · Esc deny"),
        SandboxChoice::None => crate::i18n::text(APPROVAL_HINT),
    };
    if sandbox_choice.is_required() && crate::permissions::global_auto() {
        Cow::Owned(format!("{hint}{}", global_auto_sandbox_note()))
    } else {
        Cow::Borrowed(hint)
    }
}

pub(super) fn approval_choices<'a>(mcp: bool, rule: Option<&'a str>, once_only: bool, sandbox_choice: SandboxChoice) -> Vec<(&'static str, &'a str)> {
    use crate::engine::Decision::*;
    approval_decisions(once_only, rule, sandbox_choice).into_iter().map(|decision| match decision {
        Once => (crate::t!("1. 允许一次"), crate::t!("本次放行该工具调用")),
        Session if mcp => {
            let label = match crate::i18n::current() {
                crate::i18n::Lang::ZhCn => "2. 仅允许此 MCP 工具",
                crate::i18n::Lang::ZhTw => "2. 僅允許此 MCP 工具",
                _ => "2. Allow this MCP tool only",
            };
            (label, crate::t!("仅本次会话，不写入文件"))
        }
        Session => (crate::t!("2. 本会话允许同类"), crate::t!("本会话内自动放行同类工具")),
        Deny => (crate::t!("3. 拒绝"), crate::t!("拒绝本次调用")),
        Always => {
            let label = if mcp {
                rule_book::local("4. 始终允许（全局）· 此工具所有参数", "4. Always allow globally · any arguments")
            } else {
                rule_book::local("4. 始终允许（全局）", "4. Always allow globally")
            };
            (label, rule.expect("Always requires a rule"))
        }
        UnsandboxedOnce => (
            rule_book::local("5. 无沙箱运行一次", "5. Run once unsandboxed"),
            rule_book::local("可访问工作区外文件", "Can access files outside workspace"),
        ),
        UnsandboxedSession => (
            rule_book::local("6. 本会话无沙箱自动允许", "6. Allow unsandboxed this session"),
            rule_book::local("本会话后续命令免逐条确认 · 仍遵守 deny/ask/plan", "Skip later prompts · deny/ask/plan still apply"),
        ),
    }).collect()
}

pub(super) fn approval_rows(
    out: &mut Screen<impl Write>,
    view: &ListView,
    color: bool,
    theme: Theme,
    rows: u16,
    width: usize,
) -> io::Result<()> {
    list_rows(out, view, &view.actions, color, theme, rows, width)
}

/// A list prompt in Inline mode: the same rows as Alternate mode written one after
/// another, so the next redraw erases exactly them. Only SGR codes are emitted;
/// nothing positions the cursor.
pub(super) fn list_inline(
    out: &mut Screen<impl Write>,
    view: &ListView,
    items: &[(impl AsRef<str>, impl AsRef<str>)],
    color: bool,
    theme: Theme,
    rows: u16,
    width: usize,
) -> io::Result<()> {
    let (height, start, shown) = list_window(items.len(), view.selected, rows);
    if height > 0 {
        let header = inline_clip(&view.page, width);
        out.inline_row_widths.push(header.width());
        inline_line(out, &styled(header, "1;33", color), true)?;
        for (offset, (label, note)) in items[start..start + shown].iter().enumerate() {
            let (line, cells) = choice_row(label.as_ref(), note.as_ref(), start + offset == view.selected, color, theme, width, true);
            out.inline_row_widths.push(cells);
            inline_line(out, &line, true)?;
        }
    }
    let rule = inline_rule_width(width);
    out.inline_row_widths.push(rule);
    inline_line(out, &styled(&"─".repeat(rule), "2", color), true)?;
    let (first, status) = footer(view, width);
    let rest = inline_clip(&status, width);
    let first = inline_clip(&first, width);
    out.inline_row_widths.push(first.width());
    out.inline_row_widths.push(rest.width());
    out.inline_cursor_col = rest.width();
    inline_line(out, &styled(first, "1", color), true)?;
    inline_line(out, &styled(rest, "2", color), false)?;
    out.inline_up = if height > 0 { shown as u16 + 3 } else { 2 };
    out.inline_drawn = true;
    out.flush()
}

pub(super) fn approval_inline(
    out: &mut Screen<impl Write>,
    view: &ListView,
    color: bool,
    theme: Theme,
    rows: u16,
    width: usize,
) -> io::Result<()> {
    list_inline(out, view, &view.actions, color, theme, rows, width)
}

pub(super) fn clip_ellipsis(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let limit = max_width - 1;
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > limit {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

pub(super) fn profile_label_col(picker: &Picker, width: usize) -> usize {
    let max_item = picker
        .items
        .iter()
        .map(|item| safe(&item.label).replace(['\n', '\t'], " ").width())
        .max()
        .unwrap_or(16);
    let upper = (width / 2).clamp(16, 36).min(width.saturating_sub(4));
    max_item.clamp(16.min(upper), upper)
}

/// Codex-style row for `/model`: fixed `› ` cursor, aligned model column, dim secondary metadata,
/// and red highlight for unavailable entries. Returns `(styled_row, visible_width)`.
pub(super) fn format_profile_row(
    label: &str,
    description: &str,
    selected: bool,
    label_col: usize,
    color: bool,
    theme: Theme,
    width: usize,
) -> (String, usize) {
    let prefix = if selected { "› " } else { "  " };
    let clean_label = safe(label).replace(['\n', '\t'], " ");
    let clean_note = safe(description).replace(['\n', '\t'], " ");
    let avail_label = label_col.min(width.saturating_sub(2));
    let shown_label = clip_ellipsis(&clean_label, avail_label);
    let pad = avail_label.saturating_sub(shown_label.width()) + 2;
    let left_vis = 2 + shown_label.width();
    let rem = width.saturating_sub(left_vis + pad);
    if clean_note.is_empty() || rem == 0 {
        let full = clip_ellipsis(&format!("{prefix}{clean_label}"), width);
        let vis_w = full.width();
        let rendered = if selected && let Some(code) = theme.highlight(color) {
            format!("{code}{full}\x1b[0m")
        } else {
            full
        };
        return (rendered, vis_w);
    }
    let shown_note = clip_ellipsis(&clean_note, rem);
    let vis_w = left_vis + pad + shown_note.width();
    if !color {
        return (
            format!("{prefix}{shown_label}{}{shown_note}", " ".repeat(pad)),
            vis_w,
        );
    }
    let left_part = if selected && let Some(code) = theme.highlight(true) {
        format!("{code}{prefix}{shown_label}\x1b[0m")
    } else {
        format!("{prefix}{shown_label}")
    };
    let note_style = if shown_note.contains('✗') {
        "\x1b[31m"
    } else {
        "\x1b[2m"
    };
    (
        format!("{left_part}{}{note_style}{shown_note}\x1b[0m", " ".repeat(pad)),
        vis_w,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_profile_rows(
    out: &mut impl Write,
    entries: &[(impl AsRef<str>, impl AsRef<str>)],
    top: u16,
    selected: usize,
    label_col: usize,
    color: bool,
    theme: Theme,
    width: usize,
) -> io::Result<()> {
    for (offset, (label, description)) in entries.iter().enumerate() {
        let selected_row = offset == selected;
        let (rendered, _) = format_profile_row(
            label.as_ref(),
            description.as_ref(),
            selected_row,
            label_col,
            color,
            theme,
            width,
        );
        queue!(out, cursor::MoveTo(0, top + offset as u16))?;
        write!(out, "{rendered}")?;
    }
    Ok(())
}

pub(super) fn row_text(label: &str, description: &str) -> String {
    if description.is_empty() {
        return label.to_owned();
    }
    let used = label.width();
    let padding = 14usize.saturating_sub(used).max(1);
    format!("{label}{}{description}", " ".repeat(padding))
}

pub(super) fn draw_rows(
    out: &mut impl Write,
    entries: &[(impl AsRef<str>, impl AsRef<str>)],
    top: u16,
    selected: usize,
    color: bool,
    theme: Theme,
    width: usize,
) -> io::Result<()> {
    for (offset, (label, description)) in entries.iter().enumerate() {
        queue!(out, cursor::MoveTo(0, top + offset as u16))?;
        let (line, _) = choice_row(label.as_ref(), description.as_ref(), offset == selected, color, theme, width, false);
        write!(out, "{line}")?;
    }
    Ok(())
}
