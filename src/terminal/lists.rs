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

/// Clips `text` to `width` cells without splitting a grapheme cluster.
fn clip_graphemes(text: &str, width: usize) -> &str {
    let mut left = width;
    for (i, cluster) in text.grapheme_indices(true) {
        let Some(next) = left.checked_sub(cluster.width()) else {
            return &text[..i];
        };
        left = next;
    }
    text
}

/// Keeps a single-line field from carrying raw tabs or newlines into a
/// DECAWM-off row, where they would not be counted by the clip width.
fn single_line(text: &str) -> String {
    safe(text).replace(['\n', '\t'], " ")
}

pub(super) fn clip_tail(text: &str, width: usize) -> &str {
    if text.width() <= width {
        return text;
    }
    let clusters: Vec<(usize, &str)> = text.grapheme_indices(true).collect();
    let mut used = 0;
    let mut start = text.len();
    for (i, cluster) in clusters.into_iter().rev() {
        let w = cluster.width();
        if used + w > width {
            break;
        }
        used += w;
        start = i;
    }
    &text[start..]
}

/// `clip_tail` for the fixed Inline status row: the same tail cut, counted in the
/// grapheme cells `inline_clip` budgets, so what this keeps is never cut again.
fn inline_tail(text: &str, width: usize) -> &str {
    let mut budget = width;
    let mut end = text.len();
    for cluster in text.graphemes(true).rev() {
        let cells = cluster.width_cjk().max(cluster.width());
        if cells > budget {
            break;
        }
        budget -= cells;
        end -= cluster.len();
    }
    &text[end..]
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

/// The footer of an Inline list prompt: `inline_clip` cuts the status row again
/// from the right in grapheme cells, so a pinned status is cut once here, with
/// the same cell rule, to keep its tail.
fn inline_footer(view: &ListView, width: usize) -> (String, String) {
    let mut hints = approval_cells(&view.hint, width, if view.pinned_status { 1 } else { 2 }).into_iter();
    let first = hints.next().unwrap_or_default();
    let status = if view.pinned_status { inline_tail(&view.status, width).to_owned() }
        else { hints.next().unwrap_or_else(|| view.status.clone()) };
    (first, status)
}

fn choice_row(label: &str, note: &str, selected: bool, color: bool, theme: Theme, width: usize, inline: bool) -> (String, usize) {
    let label = if selected { format!("[{label}]") } else { format!(" {label}") };
    let row = safe(&row_text(&label, note)).replace(['\n', '\t'], " ");
    let row = if inline { inline_clip(&row, width) } else { clip_graphemes(&row, width) };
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
        let page = single_line(&view.page);
        queue!(out, cursor::MoveTo(0, top))?;
        inline_line(out, &styled(clip_graphemes(&page, width), "1;33", color), false)?;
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
    let first = single_line(&first);
    let rest = single_line(&rest);
    if rows >= FOOTER {
        queue!(out, cursor::MoveTo(0, rows - FOOTER))?;
        inline_line(out, &styled(&"─".repeat(width), "2", color), false)?;
    }
    if rows >= 2 {
        queue!(out, cursor::MoveTo(0, rows - 2))?;
        inline_line(out, &styled(&first, "1", color), false)?;
    }
    if rows >= 1 {
        queue!(out, cursor::MoveTo(0, rows - 1))?;
        inline_line(out, &styled(clip_graphemes(&rest, width), "2", color), false)?;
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
    let (first, status) = inline_footer(view, width);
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
    for cluster in text.graphemes(true) {
        let w = cluster.width();
        if used + w > limit {
            break;
        }
        out.push_str(cluster);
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
        inline_line(out, &rendered, false)?;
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
        inline_line(out, &line, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRI19_INPUT: &str = "123456789·123456789Z";

    fn tri19_pinned_view(status: &str) -> ListView {
        ListView {
            actions: vec![],
            selected: 0,
            page: String::new(),
            hint: String::new(),
            status: status.to_owned(),
            pinned_status: true,
        }
    }

    fn tri19_alternate_frame(view: &ListView, width: usize) -> String {
        let mut out = Screen::new(Vec::new(), true);
        list_rows(&mut out, view, &view.actions, true, Theme::default(), 24, width).unwrap();
        String::from_utf8(out.writer).unwrap()
    }

    fn tri19_inline_frame(view: &ListView, width: usize) -> (String, Vec<usize>) {
        let mut out = Screen::new(Vec::new(), true);
        out.inline = true;
        list_inline(&mut out, view, &view.actions, true, Theme::default(), 24, width).unwrap();
        let frame = std::str::from_utf8(&out.writer).unwrap().to_owned();
        (frame, out.inline_row_widths.clone())
    }

    #[test]
    fn tri19_inline_pinned_status_keeps_tail_within_width() {
        let view = tri19_pinned_view(TRI19_INPUT);
        // 9 + 2 (ambiguous `·` counts as a CJK cell) + 9 + 1 = 21 cells: one leading digit must go, not `Z`.
        let (_, status) = inline_footer(&view, 20);
        assert_eq!(status, "23456789·123456789Z");
        assert!(status.ends_with('Z'));
        assert_eq!(status.width_cjk(), 20);
        assert_eq!(inline_clip(&status, 20), "23456789·123456789Z");

        let (frame, widths) = tri19_inline_frame(&view, 20);
        let status_row = widths.last().copied().unwrap_or(0);
        assert!(status_row <= 20, "status row {status_row} cells in {widths:?}");
        assert!(frame.contains('Z'), "tail lost in inline frame: {frame:?}");
    }

    #[test]
    fn tri19_inline_pinned_status_cuts_wide_clusters_from_the_tail() {
        let (_, status) = inline_footer(&tri19_pinned_view("a中b文c字d"), 5);
        assert_eq!(status, "c字d");
        assert!(status.ends_with('d'));
        assert_eq!(status.width_cjk(), 4);
        assert_eq!(inline_clip(&status, 5), "c字d");
    }

    #[test]
    fn tri19_alternate_pinned_status_keeps_clip_tail() {
        let view = tri19_pinned_view(TRI19_INPUT);
        let (_, status) = footer(&view, 8);
        assert_eq!(status, clip_tail(TRI19_INPUT, 8));
        assert!(status.ends_with('Z'));
    }

    #[test]
    fn tri19_wide_terminal_differs_only_in_inline_mode() {
        let view = tri19_pinned_view(TRI19_INPUT);
        // 20 plain cells fit the whole input, so Alternate keeps it as it was.
        let (_, status) = footer(&view, 20);
        assert_eq!(status, TRI19_INPUT, "Alternate mode must not lose its first digit");
        let frame = tri19_alternate_frame(&view, 20);
        assert!(frame.contains(&format!("\x1b[2m{TRI19_INPUT}\x1b[0m")), "Alternate status row: {frame:?}");

        // 21 grapheme cells do not: only Inline drops one leading digit and keeps `Z`.
        let (_, status) = inline_footer(&view, 20);
        assert_eq!(status, "23456789·123456789Z");
        assert_eq!(status.width_cjk(), 20);
        let (frame, widths) = tri19_inline_frame(&view, 20);
        let status_row = widths.last().copied().unwrap_or(0);
        assert!(status_row <= 20, "status row {status_row} cells in {widths:?}");
        assert!(frame.contains("23456789·123456789Z"), "tail lost in inline frame: {frame:?}");
        assert!(frame.ends_with("Z\x1b[0m\x1b[?7h\x1b[K"), "status row cut again: {frame:?}");
    }

    #[test]
    fn tri19_short_input_keeps_leading_whitespace_in_both_modes() {
        let view = tri19_pinned_view("  ab");
        let (_, status) = footer(&view, 20);
        assert_eq!(status, "  ab");
        let (_, status) = inline_footer(&view, 20);
        assert_eq!(status, "  ab");
    }

    #[test]
    fn fs_p1_010_list_clipping_keeps_grapheme_clusters_intact() {
        let family = "👨‍👩‍👧";
        let heart = "❤️";
        assert_eq!(family.width(), 2);
        assert_eq!(heart.width(), 2);

        // Tail clipping must not leave a trailing ZWJ or VS16 half a cluster.
        assert_eq!(clip_tail(&format!("x{family}"), 2), family);
        assert_eq!(clip_tail(&format!("ab{heart}"), 2), heart);
        assert_eq!(clip_tail("abcdef", 3), "def");
        assert_eq!(clip_tail("abc", 5), "abc");
        assert_eq!(clip_tail("abc", 0), "");

        // Ellipsis clipping must not split a cluster or exceed the cell budget.
        assert_eq!(clip_ellipsis(&format!("{family}!!"), 3), format!("{family}…"));
        assert_eq!(clip_ellipsis(&format!("x{family}!!"), 4), format!("x{family}…"));
        assert_eq!(clip_ellipsis("ab❤️c", 4), "ab…");
        assert_eq!(clip_ellipsis(&format!("x{family}"), 2), "x…");
        assert_eq!(clip_ellipsis("abc", 10), "abc");
        assert_eq!(clip_ellipsis("abc", 0), "");
        assert_eq!(clip_ellipsis("abc", 1), "…");
    }

    #[test]
    fn fs_p1_010_list_clipping_keycap_vs16_zwj_uses_display_width() {
        let keycap = "*\u{fe0f}\u{20e3}";
        let heart = "\u{2764}\u{fe0f}";
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        assert_eq!((keycap.width(), heart.width(), family.width()), (2, 2, 2));

        assert_eq!(clip_graphemes(&format!("{keycap}x"), 1), "");
        assert_eq!(clip_graphemes(&format!("{keycap}x"), 2), keycap);
        assert_eq!(clip_graphemes(&format!("{heart}x"), 1), "");
        assert_eq!(clip_graphemes(&format!("{heart}x"), 2), heart);
        assert_eq!(clip_graphemes(&format!("{family}x"), 1), "");
        assert_eq!(clip_graphemes(&format!("{family}x"), 2), family);

        assert_eq!(clip_tail(&format!("x{keycap}"), 2), keycap);
        assert_eq!(clip_tail(&format!("x{keycap}"), 1), "");
        assert_eq!(clip_ellipsis(&format!("{keycap}!!"), 3), format!("{keycap}…"));
        assert_eq!(clip_ellipsis(&format!("{keycap}!!"), 2), "…");
    }

    #[test]
    fn fs_p1_010_render_clip_counts_tabs_and_ansi_by_cells() {
        use crate::render::clip;

        // Printable ASCII keeps its one-byte-per-cell fast path.
        assert_eq!(clip("abcdef", 3), "abc");
        assert_eq!(clip("abc", 5), "abc");

        // A tab advances to the next 8-column stop instead of counting as one byte.
        assert_eq!(clip("a\tbc", 3), "a");
        assert_eq!(clip("a\tbc", 10), "a\tbc");
        assert_eq!(clip("\txyz", 7), "");
        assert_eq!(clip("\txyz", 8), "\t");
        assert_eq!(clip("ab\tc", 8), "ab\t");

        // ANSI SGR and OSC 8 sequences are zero-width and never split.
        let red = "\x1b[31mabc\x1b[0m";
        assert_eq!(clip(red, 3), red);
        assert_eq!(clip(red, 2), "\x1b[31mab");
        assert_eq!(clip("\x1b[1;36m中文\x1b[0m", 2), "\x1b[1;36m中");
        let link = "\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\";
        assert_eq!(clip(link, 2), "\x1b]8;;https://example.com\x1b\\cl");
    }

    fn list_view(page: &str, status: &str) -> ListView {
        ListView {
            actions: vec![("one".into(), String::new()), ("two".into(), String::new())],
            selected: 0,
            page: page.into(),
            hint: "hint".into(),
            status: status.into(),
            pinned_status: false,
        }
    }

    #[test]
    fn fs_p1_011_alternate_list_rows_disable_autowrap() {
        // A tab in the header or status is normalized first so it cannot expand
        // past the clip budget. Every row is written between DECAWM-off/on.
        let view = list_view("page\tx", "status\tx");
        let items = [("one", ""), ("two", "")];
        let mut out = Screen::new(Vec::new(), false);
        list_rows(&mut out, &view, &items, false, Theme::Default, 8, 12).unwrap();
        let text = String::from_utf8(out.writer).unwrap();
        assert!(!text.contains('\t'), "raw tab escaped into a list row: {text:?}");
        assert!(
            text.contains("\x1b[3;1H\r\x1b[?7lpage x\x1b[?7h\x1b[K")
                && text.contains("\x1b[4;1H\r\x1b[?7l[one]\x1b[?7h\x1b[K")
                && text.contains("\x1b[5;1H\r\x1b[?7l two\x1b[?7h\x1b[K")
                && text.contains("\x1b[6;1H\r\x1b[?7l────────────\x1b[?7h\x1b[K")
                && text.contains("\x1b[7;1H\r\x1b[?7lhint\x1b[?7h\x1b[K")
                && text.contains("\x1b[8;1H\r\x1b[?7lstatus x\x1b[?7h\x1b[K"),
            "all header, action, footer and status rows need DECAWM-off: {text:?}"
        );
        assert_eq!(text.matches("\x1b[?7l").count(), 6, "{text:?}");
        assert_eq!(
            text.matches("\x1b[?7h").count(),
            text.matches("\x1b[?7l").count(),
            "autowrap is restored after every row: {text:?}"
        );
    }

    #[test]
    fn fs_p1_011_draw_rows_and_profiles_disable_autowrap() {
        let mut rows = Vec::new();
        draw_rows(
            &mut rows,
            &[("中", ""), ("two", "")],
            2,
            0,
            false,
            Theme::Default,
            6,
        )
        .unwrap();
        let text = String::from_utf8(rows).unwrap();
        assert!(
            text.contains("\x1b[3;1H\r\x1b[?7l[中]\x1b[?7h\x1b[K")
                && text.contains("\x1b[4;1H\r\x1b[?7l two\x1b[?7h\x1b[K"),
            "draw_rows protects wide rows: {text:?}"
        );
        assert_eq!(text.matches("\x1b[?7l").count(), 2, "{text:?}");
        assert_eq!(text.matches("\x1b[?7h").count(), 2, "{text:?}");

        let mut profiles = Vec::new();
        draw_profile_rows(
            &mut profiles,
            &[("alpha", "meta"), ("beta", "")],
            2,
            0,
            5,
            false,
            Theme::Default,
            20,
        )
        .unwrap();
        let text = String::from_utf8(profiles).unwrap();
        assert!(
            text.contains("\x1b[3;1H\r\x1b[?7l› alpha  meta\x1b[?7h\x1b[K")
                && text.contains("\x1b[4;1H\r\x1b[?7l  beta\x1b[?7h\x1b[K"),
            "draw_profile_rows protects profile rows: {text:?}"
        );
        assert_eq!(text.matches("\x1b[?7l").count(), 2, "{text:?}");
        assert_eq!(text.matches("\x1b[?7h").count(), 2, "{text:?}");
    }
}
