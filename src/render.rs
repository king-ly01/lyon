use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn clip(text: &str, width: usize) -> &str {
    let mut left = width;
    for (i, c) in text.char_indices() {
        let Some(n) = left.checked_sub(c.width().unwrap_or(0)) else {
            return &text[..i];
        };
        left = n;
    }
    text
}

pub fn styled(text: &str, style: &str, color: bool) -> String {
    if color && !style.is_empty() && !text.is_empty() {
        format!("\x1b[{style}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

#[derive(Default)]
pub struct Markdown {
    pending: String,
    fenced: bool,
    body: Option<&'static str>,
    bold: bool,
    code: bool,
}

impl Markdown {
    pub fn push(&mut self, text: &str, color: bool, width: usize) -> String {
        let text = crate::clean(text);
        if !color {
            return text;
        }
        let mut out = String::new();
        for part in text.split_inclusive('\n') {
            let end = part.ends_with('\n');
            self.pending
                .push_str(&part.trim_end_matches('\n').replace('\t', "    "));
            self.emit(&mut out, end, width);
            if end {
                out.push('\n');
                self.body = None;
                self.code = false;
                self.bold = false;
            }
        }
        out
    }

    pub fn finish(&mut self, width: usize) -> String {
        let mut out = String::new();
        if !self.pending.is_empty() {
            self.emit(&mut out, true, width);
        }
        *self = Self::default();
        out
    }

    fn emit(&mut self, out: &mut String, end: bool, width: usize) {
        let mut text = self.pending.as_str();
        if self.body.is_none() {
            if !end
                && ("```".starts_with(text)
                    || text.starts_with("```")
                    || (!self.fenced && ambiguous(text)))
            {
                return;
            }
            if let Some(lang) = text.strip_prefix("```") {
                let tag = if self.fenced || lang.trim().is_empty() {
                    String::new()
                } else {
                    format!("─ {} ", lang.trim())
                };
                out.push_str(&rule(&tag, width));
                self.fenced = !self.fenced;
                self.pending.clear();
                return;
            }
            let style = if self.fenced {
                out.push_str("  ");
                "38;5;153"
            } else if text == "---" {
                out.push_str(&rule("", width));
                self.pending.clear();
                return;
            } else if let Some(rest) = ["# ", "## ", "### "]
                .iter()
                .find_map(|p| text.strip_prefix(p))
            {
                text = rest;
                "1;96"
            } else if let Some(rest) = text.strip_prefix("> ") {
                out.push_str(&styled("│ ", "2", true));
                text = rest;
                ""
            } else if let Some(rest) = text.strip_prefix("- ").or_else(|| text.strip_prefix("* ")) {
                out.push_str("  • ");
                text = rest;
                ""
            } else {
                if numbered(text) {
                    out.push_str("  ");
                }
                ""
            };
            self.body = Some(style);
        }
        let base = self.body.unwrap();
        if self.fenced {
            out.push_str(&styled(text, base, true));
            self.pending.clear();
            return;
        }
        while !text.is_empty() {
            if let Some(rest) = text.strip_prefix('`') {
                self.code = !self.code;
                text = rest;
            } else if !self.code && text.starts_with("**") {
                self.bold = !self.bold;
                text = &text[2..];
            } else if !end && !self.code && text == "*" {
                break;
            } else {
                let n = text
                    .char_indices()
                    .skip(1)
                    .find(|(_, c)| *c == '`' || (!self.code && *c == '*'))
                    .map_or(text.len(), |(i, _)| i);
                let style = if self.code {
                    "36"
                } else if self.bold && base.is_empty() {
                    "1"
                } else {
                    base
                };
                out.push_str(&styled(&text[..n], style, true));
                text = &text[n..];
            }
        }
        self.pending.drain(..self.pending.len() - text.len());
    }
}

fn ambiguous(s: &str) -> bool {
    ["# ", "## ", "### ", "- ", "* ", "> ", "---"]
        .iter()
        .any(|p| p.starts_with(s) && (p.len() > s.len() || s == "---"))
        || (s.len() <= 10
            && s.strip_suffix('.')
                .unwrap_or(s)
                .bytes()
                .all(|b| b.is_ascii_digit()))
}

fn numbered(s: &str) -> bool {
    s.split_once(". ")
        .is_some_and(|(n, _)| (1..=9).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

fn rule(tag: &str, width: usize) -> String {
    let width = width.saturating_sub(1);
    let tag = clip(tag, width);
    styled(
        &format!("{tag}{}", "─".repeat(width.saturating_sub(tag.width()))),
        "2",
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_markdown() {
        let mut md = Markdown::default();
        assert_eq!(md.push("hello *", true, 40), "hello ");
        assert_eq!(
            md.push("*bold** `code`\n#", true, 40),
            "\x1b[1mbold\x1b[0m \x1b[36mcode\x1b[0m\n"
        );
        let text = md.push("# Title\n- a\n* b\n1. c\n> quote\n---\n", true, 10);
        assert!(text.contains("\x1b[1;96mTitle\x1b[0m\n  • a\n  • b\n  1. c\n\x1b[2m│ "));
        assert!(text.contains("─────────"));
    }

    #[test]
    fn fences_keep_literal_code() {
        let mut md = Markdown::default();
        assert_eq!(md.push("``", true, 9), "");
        let text = md.push("`rs\n**x**\n```", true, 9);
        assert!(text.contains("─ rs ───"));
        assert!(text.contains("**x**"));
        assert_eq!(md.finish(9), "\x1b[2m────────\x1b[0m");
    }

    #[test]
    fn control_sequences_and_plain_text() {
        for color in [true, false] {
            let mut md = Markdown::default();
            let text = md.push("**ok**\x1b[2J\u{9b}\r\x07", color, 20);
            assert!(!text.contains("\x1b[2J"));
            assert!(!text.contains(['\r', '\x07', '\u{9b}']));
            if !color {
                assert_eq!(text, "**ok**[2J");
            }
        }
    }

    #[test]
    fn narrow_rules() {
        assert_eq!(clip("中a", 1), "");
        assert_eq!(clip("中a", 2), "中");
        for width in 0..10 {
            let line = rule("─ 中文 ", width);
            assert!(line.replace("\x1b[2m", "").replace("\x1b[0m", "").width() <= width);
        }
    }
}
