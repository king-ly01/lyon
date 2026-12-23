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
    streamed: bool,
    block: Option<(Fence, String)>,
    header: Option<String>,
    columns: usize,
    color: bool,
    plain: bool,
}

fn cells(s: &str) -> Option<Vec<&str>> {
    let body = s.trim().strip_prefix('|')?.strip_suffix('|')?;
    if body.contains("\\|") || body.contains('`') {
        return None;
    }
    Some(body.split('|').map(str::trim).collect())
}

fn inline(out: &mut String, mut s: &str, color: bool) {
    while let Some(i) = s.find(['`', '*']) {
        out.push_str(&s[..i]);
        s = &s[i..];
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
            out.push_str(&if mark == "`" {
                paint(body, 11, color)
            } else {
                styled(body, "1", color)
            });
            s = rest;
        } else {
            out.push_str(mark);
        }
    }
    out.push_str(s);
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
            } else if self.block.is_none() && self.header.is_none() && self.columns == 0 {
                let s = self.pending.trim_end_matches([' ', '\t']);
                if self.plain
                    || ((self.streamed
                        || (s.len() >= 8
                            && !s.trim_start().starts_with(['#', '|', '>', '~', '-'])))
                        && !s.contains(['`', '*']))
                {
                    out.push_str(&s.replace('\t', "    "));
                    self.streamed |= !s.is_empty();
                    self.pending.drain(..s.len());
                }
            }
        }
        out
    }

    pub(super) fn finish(mut self, width: usize) -> String {
        let mut out = String::new();
        if !self.pending.is_empty() {
            self.emit(&mut out, width, false);
        }
        if let Some(header) = self.header.take() {
            out.push_str(&header);
            out.push('\n');
        }
        if self.block.is_some() && width > 3 {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out += &self.rule(width, "");
        }
        out
    }

    fn rule(&self, width: usize, tag: &str) -> String {
        let n = width.saturating_sub(1).min(14);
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
            paint(&format!("─── {tag} ───"), 4, self.color)
        }
    }

    fn emit(&mut self, out: &mut String, width: usize, eol: bool) {
        let line = std::mem::take(&mut self.pending);
        let line = line.trim_end_matches([' ', '\t']).replace('\t', "    ");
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
            let row = cells(s);
            if let Some(header) = self.header.take() {
                let names = cells(&header).unwrap();
                if row.as_ref().is_some_and(|r| {
                    r.len() == names.len()
                        && r.iter().all(|cell| {
                            let d = cell.strip_prefix(':').unwrap_or(cell);
                            let d = d.strip_suffix(':').unwrap_or(d);
                            d.len() >= 3 && d.bytes().all(|b| b == b'-')
                        })
                }) {
                    self.columns = names.len();
                    *out += &styled(names.join("  ").trim(), "1", self.color);
                    out.push('\n');
                    if width > 14 {
                        *out += &self.rule(width, "");
                        if eol {
                            out.push('\n');
                        }
                    }
                    return;
                }
                out.push_str(&header);
                out.push('\n');
            }
            if let Some(row) = row {
                if self.columns == row.len() {
                    out.push_str(row.join("  ").trim());
                } else if eol {
                    self.columns = 0;
                    self.header = Some(line);
                    return;
                } else {
                    out.push_str(s);
                }
            } else {
                self.columns = 0;
                if let Some((f, info)) = fence(s) {
                    let tag = info.split_whitespace().next().unwrap_or_default();
                    self.block = Some((f, tag.to_lowercase()));
                    if width < 4 {
                        return;
                    }
                    *out += &self.rule(width, tag);
                } else if let Some(q) = s.strip_prefix('>') {
                    let q = q.strip_prefix(' ').unwrap_or(q);
                    if let Some((label, rest)) =
                        q.strip_prefix("[!").and_then(|t| t.split_once(']'))
                    {
                        *out += &paint(label, 4, self.color);
                        *out += &paint(rest, 1, self.color);
                    } else {
                        *out += &paint(q, 1, self.color);
                    }
                } else if let Some((prefix, title)) = s.split_once(' ')
                    && (1..=6).contains(&prefix.len())
                    && prefix.bytes().all(|b| b == b'#')
                {
                    *out += &styled(&paint(title, 4, self.color), "1", self.color);
                } else if s == "---" && width > 3 {
                    *out += &self.rule(width, "");
                } else {
                    inline(out, s, self.color);
                }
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
            "Title\n  - curl\nquote\na  b\n──────────────\nX  Y\nlast"
        );
    }
}
