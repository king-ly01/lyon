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
    let trimmed = s.trim();
    if trimmed == "|" {
        return None;
    }
    let (body, leading_pipe) = match trimmed.strip_prefix('|') {
        Some(rest) => (rest, true),
        None => (trimmed, false),
    };
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut saw_separator = false;
    let mut ended_on_separator = false;
    let mut i = 0;
    while i < body.len() {
        let rest = &body[i..];
        let c = rest.chars().next()?;
        match c {
            '\\' if rest[1..].starts_with('|') => {
                cur.push('|');
                i += 2;
                ended_on_separator = false;
            }
            '`' => {
                if let Some((_, tail)) = code_span(rest) {
                    let consumed = rest.len() - tail.len();
                    cur.push_str(&rest[..consumed]);
                    i += consumed;
                } else {
                    let run = rest.bytes().take_while(|&b| b == b'`').count();
                    cur.push_str(&rest[..run]);
                    i += run;
                }
                ended_on_separator = false;
            }
            '|' => {
                out.push(cur.trim().to_owned());
                cur.clear();
                saw_separator = true;
                ended_on_separator = true;
                i += 1;
            }
            _ => {
                cur.push(c);
                i += c.len_utf8();
                ended_on_separator = false;
            }
        }
    }
    if !leading_pipe && !saw_separator {
        return None;
    }
    if !ended_on_separator {
        out.push(cur.trim().to_owned());
    }
    if out.is_empty() {
        return None;
    }
    Some(out)
}

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

fn is_table_divider(row: &[String]) -> bool {
    !row.is_empty()
        && row.iter().all(|cell| {
            let d = cell.strip_prefix(':').unwrap_or(cell);
            let d = d.strip_suffix(':').unwrap_or(d);
            !d.is_empty() && d.bytes().all(|b| b == b'-')
        })
}

#[derive(Clone, Copy, Default)]
struct Style {
    bold: bool,
    italic: bool,
    underline: bool,
    color: Option<usize>,
}

fn span(out: &mut String, text: &str, style: Style, color: bool) {
    if text.is_empty() {
        return;
    }
    if !color {
        out.push_str(text);
        return;
    }
    let mut attrs = String::new();
    for (on, code) in [
        (style.bold, "1"),
        (style.italic, "3"),
        (style.underline, "4"),
    ] {
        if on {
            if !attrs.is_empty() {
                attrs.push(';');
            }
            attrs.push_str(code);
        }
    }
    let body = match style.color {
        Some(i) => paint(text, i, true),
        None => text.to_owned(),
    };
    out.push_str(&styled(&body, &attrs, true));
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
            || url.starts_with("https://"))
    {
        return None;
    }
    Some((label, url, tail))
}

fn code_span(s: &str) -> Option<(&str, &str)> {
    let n = s.bytes().take_while(|&b| b == b'`').count();
    if n == 0 {
        return None;
    }
    let rest = &s[n..];
    let mut from = 0;
    while let Some(pos) = rest[from..].find('`') {
        let at = from + pos;
        let len = rest[at..].bytes().take_while(|&b| b == b'`').count();
        if len == n {
            let body = &rest[..at];
            return (!body.is_empty() && body.trim() == body).then_some((body, &rest[at + len..]));
        }
        from = at + len;
    }
    None
}

enum Closing<'a> {
    Found(&'a str, &'a str),
    Missing,
    Deferred,
}

fn link_may_complete(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('[') else {
        return false;
    };
    if rest.contains(['\n', '\r']) {
        return false;
    }
    let Some((label, after)) = rest.split_once("](") else {
        return !rest.contains('[');
    };
    if label.is_empty() || label.contains('[') || after.contains(')') {
        return false;
    }
    if after.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    ["http://", "https://"]
        .iter()
        .any(|scheme| scheme.starts_with(after) || after.starts_with(scheme))
}

fn find_closing<'a>(s: &'a str, mark: &str, defer: bool) -> Closing<'a> {
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        if let Some(tail) = rest.strip_prefix(mark) {
            let body = &s[..i];
            return if !body.is_empty() && body.trim() == body {
                Closing::Found(body, tail)
            } else {
                Closing::Missing
            };
        }
        if rest.starts_with('`') {
            if let Some((_, tail)) = code_span(rest) {
                i = s.len() - tail.len();
            } else if defer {
                return Closing::Deferred;
            } else {
                i += rest.bytes().take_while(|&b| b == b'`').count();
            }
            continue;
        }
        if rest.starts_with('[') {
            if let Some((_, _, tail)) = parse_markdown_link(rest) {
                i = s.len() - tail.len();
                continue;
            }
            if defer && link_may_complete(rest) {
                return Closing::Deferred;
            }
        }
        i += rest.chars().next().map_or(1, |c| c.len_utf8());
    }
    Closing::Missing
}

fn inline_span(out: &mut String, mut s: &str, style: Style, color: bool) {
    while let Some(i) = s.find(['`', '*', '[']) {
        span(out, &s[..i], style, color);
        s = &s[i..];
        if s.starts_with('[') {
            if let Some((label, url, tail)) = parse_markdown_link(s) {
                let link = Style {
                    underline: true,
                    color: Some(4),
                    ..style
                };
                if color {
                    out.push_str("\x1b]8;;");
                    out.push_str(url);
                    out.push_str("\x1b\\");
                }
                inline_span(out, label, link, color);
                if color {
                    out.push_str("\x1b]8;;\x1b\\");
                }
                s = tail;
                continue;
            }
            span(out, "[", style, color);
            s = &s[1..];
            continue;
        }
        if s.starts_with('`') {
            let n = s.bytes().take_while(|&b| b == b'`').count();
            if let Some((body, tail)) = code_span(s) {
                span(out, body, Style { color: Some(11), ..style }, color);
                s = tail;
            } else {
                span(out, &s[..n], style, color);
                s = &s[n..];
            }
            continue;
        }
        for (mark, extra) in [("***", (true, true)), ("**", (true, false))] {
            if s.starts_with(mark) {
                let rest = &s[mark.len()..];
                if let Closing::Found(body, tail) = find_closing(rest, mark, false) {
                    inline_span(
                        out,
                        body,
                        Style {
                            bold: true,
                            italic: style.italic || extra.1,
                            ..style
                        },
                        color,
                    );
                    s = tail;
                } else {
                    span(out, mark, style, color);
                    s = rest;
                }
                break;
            }
        }
        if s.starts_with('*') && !s.starts_with("**") {
            span(out, "*", style, color);
            s = &s[1..];
        }
    }
    span(out, s, style, color);
}

fn inline(out: &mut String, s: &str, color: bool) {
    inline_span(out, s, Style::default(), color);
}

fn inline_str(s: &str, color: bool) -> String {
    inline_str_style(s, Style::default(), color)
}

fn inline_str_style(s: &str, style: Style, color: bool) -> String {
    let mut out = String::with_capacity(s.len());
    inline_span(&mut out, s, style, color);
    out
}

fn strip_inline_width(s: &str) -> usize {
    inline_str(s, false).width()
}

// Commit only spans whose interpretation can no longer change with the next token.
fn stable_prefix(s: &str) -> &str {
    let mut limit = s.len();
    while limit > 0 && matches!(s.as_bytes()[limit - 1], b'`' | b'*') {
        limit -= 1;
    }
    if limit < s.len() {
        // A run at the chunk edge may still grow in the next chunk.
        return stable_prefix(&s[..limit]);
    }
    let mut rest = s;
    while let Some(i) = rest.find(['*', '`', '[']) {
        rest = &rest[i..];
        if rest.len() == 1 {
            break;
        }
        if rest.starts_with('[') {
            if let Some((_, _, tail)) = parse_markdown_link(rest) {
                rest = tail;
                continue;
            }
            break;
        }
        if rest.starts_with("***") || rest.starts_with("**") {
            let mark = if rest.starts_with("***") { "***" } else { "**" };
            let Closing::Found(_, tail) = find_closing(&rest[mark.len()..], mark, true) else {
                break;
            };
            rest = tail;
            continue;
        }
        if rest.starts_with('`') {
            let Some((_, tail)) = code_span(rest) else {
                break;
            };
            rest = tail;
            continue;
        }
        rest = &rest[1..];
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
                // A row may still become a table once its separator line arrives.
                if s.contains('|') {
                    continue;
                }
                // Any plain opening line may still become a table header cell,
                // regardless of capitalization or spaces, so hold it until a
                // newline or a markdown structural token disambiguates the line.
                let header_candidate = !s.is_empty()
                    && !s.contains(['*', '`', '[', ']', '|'])
                    && !s.starts_with(['#', '>', '~', '-', '+']);
                if !self.plain
                    && !self.streamed
                    && ((header_candidate && s.len() < 16)
                        || s.len() < 8
                        || s.starts_with([' ', '\t', '#', '|', '>', '~', '-', '*', '`', '+'])
                        || s.starts_with(|c: char| c.is_whitespace() || c.is_ascii_digit()))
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
                self.pending = s;
                self.streamed = false;
                self.emit_with(out, width, eol, false);
            }
            return;
        }
        let n = parsed[0].as_ref().unwrap().len();
        let align: Vec<Align> = parsed[1]
            .as_ref()
            .unwrap()
            .iter()
            .map(|c| match (c.starts_with(':'), c.ends_with(':')) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                _ => Align::Left,
            })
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
        if parsed.len() >= 2 && (total_w > width.saturating_sub(2) || (width < 60 && !tiny)) {
            let headings = parsed[0].as_ref().unwrap();
            if parsed.len() == 2 {
                for (j, heading) in headings.iter().enumerate() {
                    out.push_str("  ");
                    inline(out, heading, self.color);
                    out.push(':');
                    if j + 1 < n || raw_rows[0].1 {
                        out.push('\n');
                    }
                }
                return;
            }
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
                    inline_str_style(
                        cell,
                        Style {
                            bold: true,
                            color: Some(2),
                            ..Style::default()
                        },
                        self.color,
                    )
                } else {
                    inline_str(cell, self.color)
                };
                match align[j] {
                    Align::Right => {
                        rendered.push_str(&" ".repeat(pad));
                        rendered.push_str(&formatted);
                    }
                    Align::Center => {
                        let left = pad / 2;
                        rendered.push_str(&" ".repeat(left));
                        rendered.push_str(&formatted);
                        if j + 1 < n {
                            rendered.push_str(&" ".repeat(pad - left));
                        }
                    }
                    Align::Left => {
                        rendered.push_str(&formatted);
                        if j + 1 < n {
                            rendered.push_str(&" ".repeat(pad));
                        }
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
        let n = width.saturating_sub(2);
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
        self.emit_with(out, width, eol, true);
    }

    fn emit_with(&mut self, out: &mut String, width: usize, eol: bool, allow_table: bool) {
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
            if allow_table && cells(s).is_some() {
                self.table_rows.push((line, eol));
                return;
            }
            if allow_table {
                self.flush_table(out, width);
            }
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
                    *out += &inline_str_style(
                        q,
                        Style {
                            color: Some(1),
                            ..Style::default()
                        },
                        self.color,
                    );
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
                *out += &inline_str_style(
                    title,
                    Style {
                        bold: true,
                        color: Some(palette_idx),
                        ..Style::default()
                    },
                    self.color,
                );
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
                inline(out, item, self.color);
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
    fn tri39_fullwidth_indent_list_stream_matches_whole_line() {
        let line = "\u{3000}- hello\n";
        let mut whole = Markdown::default();
        let expected = whole.push(line, false, 80) + &whole.finish(80);
        assert_eq!(expected, "      • hello\n");
        for parts in [["\u{3000}- hello", "\n"], ["\u{3000}- hel", "lo\n"]] {
            let mut md = Markdown::default();
            let mut out = String::new();
            for p in parts {
                out += &md.push(p, false, 80);
            }
            out += &md.finish(80);
            assert_eq!(out, expected, "segments {parts:?}");
        }
        let mut md = Markdown::default();
        let mut out = String::new();
        for c in line.chars() {
            out += &md.push(&c.to_string(), false, 80);
        }
        out += &md.finish(80);
        assert_eq!(out, expected, "char-by-char");
    }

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
            "\n  ──────\n  1. 标题：\n      • 中文中文\n        ◦ ok\n  ──────\n"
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
        let agy = "- 见 [clean.rs](https://example.invalid/tmp/clean.rs#L1)\n  - 子项\n    - 三级\n> [!TIP] 提示\n";
        let out4 = md4.push(agy, true, 80) + &md4.finish(80);
        assert!(
            out4.contains("\x1b]8;;https://example.invalid/tmp/clean.rs#L1\x1b\\"),
            "missing OSC 8 link:\n{out4:?}"
        );
        assert!(
            out4.contains("• ") && out4.contains("◦ "),
            "missing AGY bullets:\n{out4:?}"
        );
        assert!(out4.contains("▎ "), "missing quote accent bar:\n{out4:?}");
    }

    fn styled_before(out: &str, needle_pos: usize) -> &str {
        let head = &out[..needle_pos];
        head.rsplit("\x1b[0m").next().unwrap_or(head)
    }

    fn plain(out: &str) -> String {
        let re = regex::Regex::new("\x1b\\[[0-9;]*m|\x1b\\]8;;[^\x1b]*\x1b\\\\").unwrap();
        re.replace_all(out, "").into_owned()
    }

    #[test]
    fn clean_inline_styles_survive_inner_spans_and_bold_links_nest() {
        let mut md = Markdown::default();
        let heading = md.push("# Hello `foo` world\n", true, 80) + &md.finish(80);
        assert_eq!(plain(&heading).trim(), "Hello foo world");
        let word = heading.find("world").unwrap();
        let seg = styled_before(&heading, word);
        assert!(
            seg.contains("\x1b[1m") && seg.matches("\x1b[").count() >= 2,
            "heading lost bold/colour after inline code: {heading:?}"
        );
        let foo = heading.find("foo").unwrap();
        assert!(
            styled_before(&heading, foo).contains("\x1b[1m"),
            "heading bold lost inside inline code: {heading:?}"
        );

        let mut md = Markdown::default();
        let table = md.push("| `col` name | other |\n| --- | --- |\n| x | y |\n", true, 80)
            + &md.finish(80);
        assert_eq!(plain(&table).lines().next().unwrap().trim(), "col name  other");
        let name = table.find("name").unwrap();
        let seg = styled_before(&table, name);
        assert!(
            seg.contains("\x1b[1m") && seg.matches("\x1b[").count() >= 2,
            "table header lost bold/colour after inline code: {table:?}"
        );

        let mut md = Markdown::default();
        let quote = md.push(
            "> 引用 `code` 和 **粗体** 和 [tag](https://example.com) [x]\n",
            true,
            120,
        ) + &md.finish(120);
        let stripped = plain(&quote);
        assert!(
            stripped.contains("引用 code 和 粗体 和 tag [x]"),
            "{stripped:?}"
        );
        let start = quote.find("引用").unwrap();
        assert!(
            styled_before(&quote, start).contains("\x1b["),
            "quote colour lost before markup: {quote:?}"
        );
        let code = quote.find("code").unwrap();
        let after = quote[code..].find(" 和 ").unwrap() + code;
        assert!(
            styled_before(&quote, after).contains("\x1b["),
            "quote colour not restored after inline code: {quote:?}"
        );
        let bold_at = quote.find("粗体").unwrap();
        let seg = styled_before(&quote, bold_at);
        assert!(
            seg.contains("\x1b[1m") && seg.matches("\x1b[").count() >= 2,
            "quote bold lost quote colour: {quote:?}"
        );
        let tag = quote.find("tag").unwrap();
        assert!(
            quote.contains("\x1b]8;;https://example.com\x1b\\")
                && styled_before(&quote, tag).contains("\x1b[4"),
            "quote link lost underline/link: {quote:?}"
        );

        for (src, word) in [
            ("**[link](https://example.com)**\n", "link"),
            ("[**bold**](https://example.com)\n", "bold"),
        ] {
            let mut md = Markdown::default();
            let out = md.push(src, true, 80) + &md.finish(80);
            assert_eq!(plain(&out).trim(), word);
            assert!(
                out.contains("\x1b]8;;https://example.com\x1b\\"),
                "nested link missing: {out:?}"
            );
            let pos = out.find(word).unwrap();
            assert!(
                styled_before(&out, pos).contains("\x1b[1;4m"),
                "bold/link nesting lost combined style: {out:?}"
            );
        }

        let mut md = Markdown::default();
        assert_eq!(
            md.push("***bold italic*** and ``a ` b``\n", false, 80) + &md.finish(80),
            "  bold italic and a ` b\n"
        );
    }

    #[test]
    fn gfm_table_short_dividers_center_alignment_and_two_row_downgrade() {
        let mut md = Markdown::default();
        let short = "|#|Name|\n|-|---|\n|1|Ada|\n";
        let out = md.push(short, false, 80) + &md.finish(80);
        assert!(!out.contains('|'), "{out:?}");
        assert_eq!(out, "#  Name\n───────\n1  Ada\n");

        let mut md = Markdown::default();
        let aligned = "| A | C | D |\n| - | :-: | -: |\n| x | wide | zzz |\n| y | z | q |\n";
        let out = md.push(aligned, false, 80) + &md.finish(80);
        assert!(!out.contains('|'), "{out:?}");
        assert_eq!(
            out,
            "A   C      D\n────────────\nx  wide  zzz\ny   z      q\n"
        );

        let header_only = "| 很长的表头一 | 很长的表头二 |\n| --- | --- |\n";
        for (width, fallback) in [(20, true), (100, false)] {
            let mut md = Markdown::default();
            let out = md.push(header_only, false, width) + &md.finish(width);
            assert!(!out.contains('|'), "{width}: {out:?}");
            assert!(
                out.contains("很长的表头一") && out.contains("很长的表头二"),
                "{width}: {out:?}"
            );
            assert!(out.lines().all(|line| line.width() <= width), "{width}: {out:?}");
            if fallback {
                assert!(
                    out.lines().any(|line| line.contains("表头一:")),
                    "{width}: {out:?}"
                );
            } else {
                assert!(out.contains('─'), "{width}: {out:?}");
            }
        }
    }

    #[test]
    fn optional_outer_pipes_malformed_tables_and_chunk_boundaries() {
        let explicit = "| 名称 | 值 |\n| :---: | ---: |\n| 甲 | 1 |\n| 乙 | 2 |\n";
        let mut base = Markdown::default();
        let expected = base.push(explicit, false, 80) + &base.finish(80);
        for src in [
            "名称 | 值\n:---: | ---:\n甲 | 1\n乙 | 2\n",
            "| 名称 | 值\n:---: | ---:\n| 甲 | 1\n乙 | 2 |\n",
        ] {
            let mut whole = Markdown::default();
            let out = whole.push(src, false, 80) + &whole.finish(80);
            assert_eq!(out, expected, "optional outer pipes changed layout: {out:?}");
            assert!(!out.contains('|'), "{out:?}");
            let mut chunked = Markdown::default();
            let mut streamed = String::new();
            for ch in src.chars() {
                streamed += &chunked.push(&ch.to_string(), false, 80);
            }
            streamed += &chunked.finish(80);
            assert_eq!(streamed, expected, "chunk boundary split optional-pipe table");
        }

        // A malformed table or an inline code pipe is ordinary prose, not a table.
        for prose in [
            "a | b\n--- | nope\nx | y\n",
            "run `a|b` now\n",
            "only | one\n",
        ] {
            let mut md = Markdown::default();
            let out = md.push(prose, false, 80) + &md.finish(80);
            let stripped = plain(&out);
            for needle in ["a | b", "--- | nope", "x | y", "`a|b`", "only | one"] {
                if prose.contains(needle) && !needle.contains('`') {
                    assert!(stripped.contains(needle), "prose misclassified: {out:?}");
                }
            }
            assert!(
                stripped.lines().all(|line| line.starts_with("  ") || line.is_empty()),
                "malformed table lost prose gutter: {out:?}"
            );
            let mut chunked = Markdown::default();
            let mut streamed = String::new();
            for ch in prose.chars() {
                streamed += &chunked.push(&ch.to_string(), false, 80);
            }
            streamed += &chunked.finish(80);
            assert_eq!(streamed, out, "malformed prose changed across chunk boundaries");
        }
    }

    #[test]
    fn streaming_pending_backtick_runs_match_whole_line() {
        for line in [
            "prefix `a` then `b`",
            "prefix ``a`` then ``b``",
            "prefix ``a ` b`` then `c`",
            "prefix `a` and ``b`` end",
            "prefix ``a``` then `b`",
            "prefix ``a```` then ``b``",
            "prefix **a** then **b**",
            "prefix **see [x](https://e.com/a**b) end**",
            "**see [x](https://e.com/a**b) end**",
            "prefix **see [x](https://e.com/a**b then ) end**",
        ] {
            for color in [false, true] {
                let mut whole = Markdown::default();
                let expected = whole.push(&format!("{line}\n"), color, 80) + &whole.finish(80);
                for split in 0..=line.len() {
                    if !line.is_char_boundary(split) {
                        continue;
                    }
                    let mut md = Markdown::default();
                    let second = format!("{}\n", &line[split..]);
                    let got = md.push(&line[..split], color, 80)
                        + &md.push(&second, color, 80)
                        + &md.finish(80);
                    assert_eq!(got, expected, "split {split} color {color} of {line:?}");
                }
            }
        }
    }

    #[test]
    fn streaming_table_header_split_before_first_pipe_matches_whole() {
        let source = "LongName | Value\n--- | ---\na | b\n";
        let mut whole = Markdown::default();
        let expected = whole.push(source, false, 80) + &whole.finish(80);
        let mut md = Markdown::default();
        let out = md.push("LongName", false, 80)
            + &md.push(" | Value\n--- | ---\na | b\n", false, 80)
            + &md.finish(80);
        assert_eq!(out, expected);
        assert!(!out.contains('|'), "{out:?}");
    }

    #[test]
    fn streaming_table_header_parity_independent_of_case_and_spaces() {
        for header in ["longname", "Long Name"] {
            let source = format!("{header} | Value\n--- | ---\na | b\n");
            let mut whole = Markdown::default();
            let expected = whole.push(&source, false, 80) + &whole.finish(80);
            assert!(expected.lines().next().unwrap().contains("Value"));

            let mut md = Markdown::default();
            let mut out = md.push(header, false, 80);
            out += &md.push(" | Value\n--- | ---\na | b\n", false, 80);
            out += &md.finish(80);
            assert_eq!(out, expected, "header {header:?}");
            assert!(!out.contains('|'), "{header:?}: {out:?}");
        }
    }

    #[test]
    fn table_cells_respect_multi_backtick_code_spans() {
        assert_eq!(
            cells("| ``a | b`` | c |"),
            Some(vec!["``a | b``".to_owned(), "c".to_owned()])
        );
        assert_eq!(
            cells("| ```x | y``` | c |"),
            Some(vec!["```x | y```".to_owned(), "c".to_owned()])
        );
        assert_eq!(
            cells("| `a | b` | ``c | d`` |"),
            Some(vec!["`a | b`".to_owned(), "``c | d``".to_owned()])
        );
        let mut md = Markdown::default();
        let out = md.push(
            "| A | B |\n| --- | --- |\n| ``a | b`` | c |\n",
            false,
            80,
        ) + &md.finish(80);
        assert!(!out.contains('`'), "{out:?}");
        assert!(out.lines().any(|line| line.contains("a | b") && line.contains('c')), "{out:?}");
    }

    #[test]
    fn clean_bold_closers_skip_links_and_code_and_keep_italic() {
        let mut md = Markdown::default();
        let out = md.push(
            "prefix **see [x](https://e.com/a**b) end**\n",
            true,
            120,
        ) + &md.finish(120);
        assert_eq!(plain(&out).trim(), "prefix see x end");
        assert!(out.contains("\x1b]8;;https://e.com/a**b\x1b\\"), "{out:?}");
        let end = out.find("end").unwrap();
        assert!(styled_before(&out, end).contains("\x1b[1m"), "{out:?}");

        let mut md = Markdown::default();
        let out = md.push("**bold `a ** b` end**\n", true, 80) + &md.finish(80);
        assert_eq!(plain(&out).trim(), "bold a ** b end");
        assert!(!plain(&out).contains('`'), "{out:?}");
        let end = out.find("end").unwrap();
        assert!(styled_before(&out, end).contains("\x1b[1m"), "{out:?}");

        let mut md = Markdown::default();
        let out = md.push("***alpha **beta** omega***\n", true, 80) + &md.finish(80);
        assert_eq!(plain(&out).trim(), "alpha beta omega");
        for needle in ["beta", "omega"] {
            let pos = out.find(needle).unwrap();
            assert!(
                styled_before(&out, pos).contains("\x1b[1;3m"),
                "{needle}: {out:?}"
            );
        }
    }
}
