use super::{Density, highlight, paint, styled};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
struct Fence {
    marker: u8,
    len: usize,
}

fn fence(line: &str) -> Option<(Fence, &str)> {
    let s = line.trim_start_matches(' ');
    if line.len() - s.len() > 3 {
        return None;
    }
    let marker = *s.as_bytes().first()?;
    let len = s.bytes().take_while(|&b| b == marker).count();
    (matches!(marker, b'`' | b'~') && len >= 3).then(|| (Fence { marker, len }, s[len..].trim()))
}

impl Fence {
    fn closes(self, line: &str) -> bool {
        fence(line).is_some_and(|(f, tail)| {
            f.marker == self.marker && f.len >= self.len && tail.is_empty()
        })
    }
}

pub fn last_code(text: &str) -> Option<&str> {
    let mut open: Option<(Fence, usize)> = None;
    let mut last = None;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        if let Some((f, start)) = open {
            if f.closes(line) {
                let body = &text[start..pos];
                last = Some(
                    body.strip_suffix("\r\n")
                        .or_else(|| body.strip_suffix('\n'))
                        .unwrap_or(body),
                );
                open = None;
            }
        } else if let Some((f, _)) = fence(line) {
            open = Some((f, pos + line.len()));
            last = None;
        }
        pos += line.len();
    }
    last
}

#[derive(Default)]
pub(super) struct Layout {
    pending: String,
    list_indents: Vec<usize>,
    streamed: bool,
    block: Option<(Fence, String)>,
    table_rows: Vec<(String, bool)>,
    color: bool,
    plain: bool,
}

/// Splits a Markdown table line `| a | b |` into trimmed cell strings, respecting
/// inline backtick spans (so `` `a|b` `` stays in one cell) and escaped `\|`.
fn cells(s: &str) -> Option<Vec<String>> {
    let body = s.trim().strip_prefix('|')?.strip_suffix('|')?;
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_code && chars.peek() == Some(&'|') => {
                chars.next();
                cur.push('|');
            }
            '`' => {
                in_code = !in_code;
                cur.push('`');
            }
            '|' if !in_code => {
                out.push(cur.trim().to_owned());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if in_code {
        return None;
    }
    out.push(cur.trim().to_owned());
    (!out.is_empty()).then_some(out)
}

fn is_table_divider(row: &[String]) -> bool {
    !row.is_empty()
        && row.iter().all(|cell| {
            let d = cell.strip_prefix(':').unwrap_or(cell);
            let d = d.strip_suffix(':').unwrap_or(d);
            d.len() >= 3 && d.bytes().all(|b| b == b'-')
        })
}

fn inline_code_in_bold(out: &mut String, mut s: &str, color: bool) {
    while let Some(i) = s.find('`') {
        let before = &s[..i];
        if !before.is_empty() {
            out.push_str(&styled(before, "1", color));
        }
        s = &s[i + 1..];
        if let Some((body, rest)) = s.split_once('`')
            && !body.is_empty()
            && body.trim() == body
        {
            out.push_str(&styled(&paint(body, 11, color), "1", color));
            s = rest;
        } else {
            out.push_str(&styled("`", "1", color));
        }
    }
    if !s.is_empty() {
        out.push_str(&styled(s, "1", color));
    }
}

fn parse_markdown_link(s: &str) -> Option<(&str, &str, &str)> {
    let rest = s.strip_prefix('[')?;
    let (label, after_bracket) = rest.split_once("](")?;
    if label.is_empty() || label.contains(['\n', '\r', '[']) {
        return None;
    }
    let (url, tail) = after_bracket.split_once(')')?;
    if url.is_empty()
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
        || !(url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("file://"))
    {
        return None;
    }
    Some((label, url, tail))
}

fn inline(out: &mut String, mut s: &str, color: bool) {
    while let Some(i) = s.find(['`', '*', '[']) {
        out.push_str(&s[..i]);
        s = &s[i..];
        if s.starts_with('[') {
            if let Some((label, url, tail)) = parse_markdown_link(s) {
                if color {
                    out.push_str("\x1b]8;;");
                    out.push_str(url);
                    out.push_str("\x1b\\");
                    out.push_str(&styled(&paint(label, 4, true), "4", true));
                    out.push_str("\x1b]8;;\x1b\\");
                } else {
                    out.push_str(label);
                }
                s = tail;
                continue;
            }
            out.push('[');
            s = &s[1..];
            continue;
        }
        let mark = if s.starts_with('`') {
            "`"
        } else if s.starts_with("**") {
            "**"
        } else {
            out.push('*');
            s = &s[1..];
            continue;
        };
        s = &s[mark.len()..];
        if let Some((body, rest)) = s.split_once(mark)
            && !body.is_empty()
            && body.trim() == body
        {
            if mark == "`" {
                out.push_str(&paint(body, 11, color));
            } else if body.contains('`') {
                inline_code_in_bold(out, body, color);
            } else {
                out.push_str(&styled(body, "1", color));
            }
            s = rest;
        } else {
            out.push_str(mark);
        }
    }
    out.push_str(s);
}

fn inline_str(s: &str, color: bool) -> String {
    let mut out = String::with_capacity(s.len());
    inline(&mut out, s, color);
    out
}

fn strip_inline_width(s: &str) -> usize {
    inline_str(s, false).width()
}

// Commit only spans whose interpretation can no longer change with the next token.
fn stable_prefix(s: &str) -> &str {
    let mut rest = s;
    while let Some(i) = rest.find(['*', '`', '[']) {
        rest = &rest[i..];
        if rest.len() == 1 {
            break;
        }
        let (skip, end) = if rest.starts_with('[') {
            if let Some((_, _, tail)) = parse_markdown_link(rest) {
                rest = tail;
                continue;
            }
            break;
        } else if rest.starts_with("**") {
            (2, "**")
        } else if rest.starts_with('`') {
            (1, "`")
        } else {
            rest = &rest[1..];
            continue;
        };
        let Some((body, tail)) = rest[skip..].split_once(end) else {
            break;
        };
        if body.trim().is_empty() || body.trim() != body {
            break;
        }
        rest = tail;
    }
    if rest.starts_with(['*', '`', '[']) {
        s[..s.len() - rest.len()].trim_end_matches([' ', '\t'])
    } else {
        s
    }
}

fn list_item(s: &str) -> Option<(&str, &str)> {
    let (mark, body) = s.split_once(' ')?;
    (matches!(mark, "-" | "*" | "+")
        || mark
            .strip_suffix('.')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())))
    .then(|| (mark, body.trim_start()))
}

// SGR and OSC 8 sequences consume no terminal cells; never split a grapheme or link target.
fn hanging(out: &mut String, mut s: &str, indent: usize, width: usize) {
    use unicode_segmentation::UnicodeSegmentation;
    if width < indent + 2 {
        out.push_str(s);
        return;
    }
    let mut col = indent;
    let mut spaces = 0;
    while !s.is_empty() {
        if s.starts_with('\x1b') {
            let end = if s.starts_with("\x1b]") {
                "\x1b\\"
            } else {
                "m"
            };
            let n = s.find(end).map_or(s.len(), |i| i + end.len());
            out.push_str(&s[..n]);
            s = &s[n..];
            continue;
        }
        let n = s.find('\x1b').unwrap_or(s.len());
        for g in s[..n].graphemes(true) {
            if g == " " {
                spaces += 1;
                continue;
            }
            if col > indent && col + spaces + g.width() > width {
                out.push('\n');
                col = indent;
                spaces = indent;
                out.push_str(&" ".repeat(spaces));
                spaces = 0;
            }
            out.extend(std::iter::repeat_n(' ', spaces));
            col += spaces + g.width();
            spaces = 0;
            out.push_str(g);
        }
        s = &s[n..];
    }
}

impl Layout {
    pub(super) fn push(
        &mut self,
        text: &str,
        width: usize,
        color: bool,
        density: Density,
    ) -> String {
        self.plain = density == Density::Plain;
        self.color = color && !self.plain;
        let mut out = String::new();
        for part in text.split_inclusive('\n') {
            self.pending.push_str(part.trim_end_matches('\n'));
            if part.ends_with('\n') {
                self.emit(&mut out, width, true);
            } else if self.block.is_none() && self.table_rows.is_empty() {
                let s = self.pending.trim_end_matches([' ', '\t']);
                if !self.plain
                    && !self.streamed
                    && (s.len() < 8
                        || s.starts_with([' ', '\t', '#', '|', '>', '~', '-', '*', '`', '+'])
                        || s.starts_with(|c: char| c.is_ascii_digit()))
                {
                    continue;
                }
                let ready = if self.plain { s } else { stable_prefix(s) };
                if ready.is_empty() {
                    continue;
                }
                if !self.streamed && !self.plain && width > 3 {
                    out += if self.color {
                        super::PROSE_GUTTER
                    } else {
                        "  "
                    };
                }
                let expanded = ready.replace('\t', "  ");
                if self.plain {
                    out += &expanded;
                } else {
                    inline(&mut out, &expanded, self.color);
                }
                self.streamed = true;
                self.pending.drain(..ready.len());
            }
        }
        out
    }

    pub(super) fn finish(mut self, width: usize) -> String {
        let mut out = String::new();
        if !self.pending.is_empty() {
            self.emit(&mut out, width, false);
        }
        self.flush_table(&mut out, width);
        if self.block.is_some() && width > 3 {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out += &self.rule(width, "");
        }
        out
    }

    fn flush_table(&mut self, out: &mut String, width: usize) {
        let raw_rows = std::mem::take(&mut self.table_rows);
        if raw_rows.is_empty() {
            return;
        }
        let parsed: Vec<Option<Vec<String>>> = raw_rows.iter().map(|(s, _)| cells(s)).collect();
        let valid = raw_rows.len() >= 2
            && parsed[0].is_some()
            && parsed[1].as_ref().is_some_and(|r| {
                r.len() == parsed[0].as_ref().unwrap().len() && is_table_divider(r)
            })
            && parsed.iter().skip(2).all(|r| {
                r.as_ref()
                    .is_some_and(|c| c.len() == parsed[0].as_ref().unwrap().len())
            });
        if !valid {
            for (s, eol) in raw_rows {
                inline(out, &s, self.color);
                if eol {
                    out.push('\n');
                }
            }
            return;
        }
        let n = parsed[0].as_ref().unwrap().len();
        let right: Vec<bool> = parsed[1]
            .as_ref()
            .unwrap()
            .iter()
            .map(|c| c.ends_with(':'))
            .collect();
        let mut col_widths = vec![0usize; n];
        for (i, row) in parsed.iter().enumerate() {
            if i == 1 {
                continue;
            }
            if let Some(cols) = row {
                for (j, cell) in cols.iter().enumerate() {
                    col_widths[j] = col_widths[j].max(strip_inline_width(cell));
                }
            }
        }
        let total_w = col_widths.iter().sum::<usize>() + n.saturating_sub(1) * 2;
        // Keep tiny two-column tables readable even on a narrow screen.
        let tiny = n <= 2 && total_w <= 18;
        if parsed.len() > 2 && (total_w > width.saturating_sub(2) || (width < 60 && !tiny)) {
            let headings = parsed[0].as_ref().unwrap();
            for (i, row) in parsed.iter().enumerate().skip(2) {
                if i > 2 {
                    out.push('\n');
                }
                for (j, (heading, cell)) in headings.iter().zip(row.as_ref().unwrap()).enumerate() {
                    out.push_str("  ");
                    inline(out, heading, self.color);
                    out.push(':');
                    if !cell.is_empty() {
                        out.push(' ');
                        inline(out, cell, self.color);
                    }
                    if j + 1 < n || raw_rows[i].1 {
                        out.push('\n');
                    }
                }
            }
            return;
        }
        for (i, row) in parsed.iter().enumerate() {
            let eol = raw_rows[i].1;
            if i == 1 {
                if width > 14 {
                    let rule_len = if width < 60 { total_w.max(14) } else { total_w };
                    let rule_len = rule_len.min(width.saturating_sub(1));
                    *out += &paint(&"─".repeat(rule_len), 0, self.color);
                    if eol {
                        out.push('\n');
                    }
                }
                continue;
            }
            let cols = row.as_ref().unwrap();
            let mut rendered = String::new();
            for (j, cell) in cols.iter().enumerate() {
                if j > 0 {
                    rendered.push_str("  ");
                }
                let cell_w = strip_inline_width(cell);
                let pad = col_widths[j].saturating_sub(cell_w);
                let formatted = if i == 0 {
                    if cell.contains('`') || cell.contains("**") || cell.contains('[') {
                        styled(&inline_str(cell, self.color), "1", self.color)
                    } else {
                        styled(&paint(cell, 2, self.color), "1", self.color)
                    }
                } else {
                    inline_str(cell, self.color)
                };
                if right[j] {
                    rendered.push_str(&" ".repeat(pad));
                    rendered.push_str(&formatted);
                } else {
                    rendered.push_str(&formatted);
                    if j + 1 < n {
                        rendered.push_str(&" ".repeat(pad));
                    }
                }
            }
            out.push_str(rendered.trim_end_matches(' '));
            if eol {
                out.push('\n');
            }
        }
    }

    fn rule(&self, width: usize, tag: &str) -> String {
        let n = width.saturating_sub(1).min(40);
        if n < 3 {
            return String::new();
        }
        let tag = if tag.width() <= n.saturating_sub(8) {
            tag
        } else {
            ""
        };
        if tag.is_empty() {
            paint(&"─".repeat(n), 0, self.color)
        } else {
            let lead = paint("─── ", 0, self.color);
            let label = paint(tag, 1, self.color);
            let tail_len = n.saturating_sub(tag.width() + 5).max(3);
            let tail = paint(&format!(" {}", "─".repeat(tail_len)), 0, self.color);
            format!("{lead}{label}{tail}")
        }
    }

    fn hr(&self, width: usize) -> String {
        let n = width.saturating_sub(3).min(6);
        if n < 3 {
            return String::new();
        }
        paint(&"─".repeat(n), 0, self.color)
    }

    fn emit(&mut self, out: &mut String, width: usize, eol: bool) {
        let mut line = std::mem::take(&mut self.pending);
        line.truncate(line.trim_end_matches([' ', '\t']).len());
        if self.block.is_none() && line.contains('\t') {
            line = line.replace('\t', "  ");
        }
        let s = line.as_str();
        let streamed = std::mem::take(&mut self.streamed);
        if self.plain {
            out.push_str(s);
        } else if streamed {
            inline(out, s, self.color);
        } else if let Some((f, lang)) = &self.block {
            if f.closes(s) {
                self.block = None;
                if width < 4 {
                    return;
                }
                *out += &self.rule(width, "");
            } else {
                *out += &highlight(s, lang, self.color);
            }
        } else {
            let trimmed = s.trim();
            if trimmed.len() >= 2
                && trimmed.starts_with('|')
                && trimmed.ends_with('|')
                && cells(s).is_some()
            {
                self.table_rows.push((line, eol));
                return;
            }
            self.flush_table(out, width);
            let start = out.len();
            if !trimmed.is_empty() && width > 3 && fence(s).is_none() {
                out.push_str(if self.color {
                    super::PROSE_GUTTER
                } else {
                    "  "
                });
            }
            if let Some((f, info)) = fence(s) {
                let tag = info.split_whitespace().next().unwrap_or_default();
                self.block = Some((f, tag.to_lowercase()));
                if width < 4 {
                    return;
                }
                *out += &self.rule(width, tag);
            } else if let Some(q) = s.strip_prefix('>') {
                let q = q.strip_prefix(' ').unwrap_or(q);
                if let Some((label, rest)) = q.strip_prefix("[!").and_then(|t| t.split_once(']')) {
                    let alert_color = match label {
                        "TIP" => 7,
                        "IMPORTANT" => 10,
                        "WARNING" => 8,
                        "CAUTION" => 9,
                        _ => 4,
                    };
                    if self.color {
                        *out += &paint("▎ ", alert_color, true);
                    }
                    *out += &styled(&paint(label, alert_color, self.color), "1", self.color);
                    let rest = rest.trim_start();
                    if !rest.is_empty() {
                        out.push(' ');
                        inline(out, rest, self.color);
                    }
                } else {
                    if self.color && !q.is_empty() {
                        *out += &paint("▎ ", 1, true);
                    }
                    let rendered = inline_str(q, self.color);
                    if self.color && !q.contains('`') && !q.contains("**") && !q.contains('[') {
                        *out += &paint(&rendered, 1, true);
                    } else {
                        *out += &rendered;
                    }
                }
            } else if let Some((prefix, title)) = s.split_once(' ')
                && (1..=6).contains(&prefix.len())
                && prefix.bytes().all(|b| b == b'#')
            {
                let palette_idx = match prefix.len() {
                    1 => 2,
                    2 => 4,
                    3 => 3,
                    _ => 12,
                };
                if title.contains('`') || title.contains("**") || title.contains('[') {
                    *out += &styled(&inline_str(title, self.color), "1", self.color);
                } else {
                    *out += &styled(&paint(title, palette_idx, self.color), "1", self.color);
                }
            } else if matches!(trimmed, "---" | "***") {
                out.truncate(start);
                let rule = self.hr(width);
                if !rule.is_empty() {
                    out.push_str("  ");
                    out.push_str(&rule);
                }
            } else if let Some((marker, item)) = list_item(trimmed) {
                out.truncate(start);
                let indent = s.len() - s.trim_start().len();
                while self.list_indents.last().is_some_and(|&v| v >= indent) {
                    self.list_indents.pop();
                }
                if indent > 0 && self.list_indents.is_empty() {
                    self.list_indents.push(0);
                }
                let depth = self.list_indents.len();
                self.list_indents.push(indent);
                let marker = if marker.ends_with('.') {
                    marker
                } else if depth >= 2 {
                    "◦"
                } else {
                    "•"
                };
                let pad = match depth {
                    0 => 2,
                    d => 4 + 2 * d,
                };
                let pad = pad.min(width.saturating_sub(marker.width() + 3));
                out.push_str(&" ".repeat(pad));
                out.push_str(&paint(&format!("{marker} "), 1, self.color));
                hanging(
                    out,
                    &inline_str(item, self.color),
                    pad + marker.width() + 1,
                    width,
                );
            } else {
                inline(out, s, self.color);
            }
            if out[start..]
                .strip_prefix(super::PROSE_GUTTER)
                .unwrap_or(&out[start..])
                .trim()
                .is_empty()
            {
                out.truncate(start);
            }
        }
        if eol {
            out.push('\n');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Markdown;
    use super::*;

    #[test]
    fn narrow_and_overflow_tables_preserve_values_and_final_newline() {
        let table = "| 名称 | 值 | 说明 |\n|---|---|---|\n| **甲** | `a|b` | |\n| 乙 | 2 | 末尾 |";
        for width in [20, 59, 80, 100] {
            let value = if width < 60 {
                "末尾".into()
            } else {
                "长".repeat(60)
            };
            let mut md = Markdown::default();
            let out = md.push(&table.replace("末尾", &value), false, width) + &md.finish(width);
            assert_eq!(
                out,
                format!("  名称: 甲\n  值: a|b\n  说明:\n\n  名称: 乙\n  值: 2\n  说明: {value}")
            );
        }
    }

    #[test]
    fn flowing_lists_and_safe_deltas() {
        let mut md = Markdown::default();
        let mut out = String::new();
        for ch in "正文流式 **bold** `code` [link](https://a)".chars() {
            out += &md.push(&ch.to_string(), false, 80);
            assert!(!out.contains(['*', '`', '[']));
        }
        assert_eq!(out, "  正文流式 bold code link");
        let s = "\n---\n1. 标题：\n    - 中文中文\n      - ok\n***\n";
        assert_eq!(
            md.push(s, false, 12),
            "\n  ──────\n  1. 标题：\n      • 中文\n        中文\n        ◦ ok\n  ──────\n"
        );
    }

    #[test]
    fn clean_stream_and_raw_fences() {
        let ansi = regex::Regex::new("\x1b\\[[0-9;]*m").unwrap();
        for prefix in [
            "curl https://example.org/",
            "powershell -Command Write-Output ",
        ] {
            let cmd = format!("{prefix}{}", "x".repeat(140 - prefix.len()));
            let text = format!("```sh\r\n{cmd}\r\n```\n");
            for width in [1, 20, 40, 80, 140] {
                let mut md = Markdown::default();
                let mut out = String::new();
                for c in text.chars() {
                    out += &md.push(&c.to_string(), true, width);
                }
                out += &md.finish(width);
                let body = ansi.replace_all(&out, "");
                assert!(body.lines().any(|s| s.as_bytes() == cmd.as_bytes()));
                assert!(
                    !body.contains(['│', '▎', '╭', '╰']) && !body.lines().any(|s| s.ends_with(' '))
                );
            }
            assert_eq!(last_code(&text), Some(cmd.as_str()));
        }
        let raw = "```\nold\n```\n ~~~~js\r\n  中  \r\n~~~\r\n\r\n~~~~";
        assert_eq!(last_code(raw), Some("  中  \r\n~~~\r\n"));
        assert_eq!(last_code(&format!("{raw}\n```sh\nunclosed")), None);
        let mut md = Markdown::default();
        let text = "## Title\n  - `curl`\n> quote  \n| a | b |\n|---|---|\n| X | Y |\nlast";
        assert_eq!(
            md.push(text, false, 20) + &md.finish(20),
            "  Title\n      • curl\n  quote\na  b\n──────────────\nX  Y\n  last"
        );

        // Tables with backticks, pipes inside code, bold, and right alignment must align cleanly.
        let mut md2 = Markdown::default();
        let table = "| 排名 | 目录 | 占用 | 说明 |\n| --- | --- | ---: | --- |\n| 1 | `.cache` | 48G | 各类缓存 |\n| **合计** | `/dev/nvme0n1p1` | **481G** | 包含 `a|b` |\n";
        let rendered = md2.push(table, false, 100) + &md2.finish(100);
        assert!(
            !rendered.contains("| 1 |"),
            "table broke on backticks:\n{rendered}"
        );
        assert!(
            !rendered.contains("**"),
            "raw bold markers leaked:\n{rendered}"
        );
        assert!(
            rendered.contains("a|b"),
            "pipe inside backticks broken:\n{rendered}"
        );
        assert!(
            !rendered.lines().any(|l| l.ends_with(' ')),
            "trailing space leaked:\n{rendered}"
        );

        // Blockquote inline formatting, clickable OSC 8 links, AGY bullets & nested bold + code.
        let mut md3 = Markdown::default();
        let rich = "> 包含 **加粗** 和 `code`。\n**粗体里的 `代码`**\n";
        let out3 = md3.push(rich, false, 80) + &md3.finish(80);
        assert_eq!(out3, "  包含 加粗 和 code。\n  粗体里的 代码\n");

        let mut md4 = Markdown::default();
        let agy = "- 见 [clean.rs](file:///tmp/clean.rs#L1)\n  - 子项\n    - 三级\n> [!TIP] 提示\n";
        let out4 = md4.push(agy, true, 80) + &md4.finish(80);
        assert!(
            out4.contains("\x1b]8;;file:///tmp/clean.rs#L1\x1b\\"),
            "missing OSC 8 link:\n{out4:?}"
        );
        assert!(
            out4.contains("• ") && out4.contains("◦ "),
            "missing AGY bullets:\n{out4:?}"
        );
        assert!(out4.contains("▎ "), "missing quote accent bar:\n{out4:?}");
    }
}
