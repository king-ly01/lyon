use super::{Tools, office_write::col, read_up_to};

use crate::Result;

use serde_json::Value;

use std::{
    io::{Cursor, Read, Write},
    process::{Command, Stdio},
};

use zip::ZipArchive;

mod part2;
#[allow(unused_imports)]
pub(crate) use part2::*;
mod part3;
#[allow(unused_imports)]
pub(crate) use part3::*;
mod part4;
#[allow(unused_imports)]
pub(crate) use part4::*;

// Parse only XML parts inside the archive. No DTDs, entity expansion or external targets.
#[derive(Default)]
pub(crate) struct Node {
    pub(crate) tag: String,
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) children: Vec<Node>,
    pub(crate) value: String,
}

pub(crate) fn decode(s: &str) -> Result<String> {
    let mut parts = s.split('&');
    let mut out = parts.next().unwrap_or("").to_owned();
    for part in parts {
        let (name, tail) = part.split_once(';').ok_or("invalid XML entity")?;
        out.push(match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let n = if let Some(h) = name.strip_prefix("#x") {
                    u32::from_str_radix(h, 16)?
                } else {
                    name.strip_prefix('#')
                        .ok_or("unknown XML entity")?
                        .parse()?
                };
                char::from_u32(n).ok_or("invalid character")?
            }
        });
        out += tail;
    }
    Ok(out)
}

pub(crate) fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

pub(crate) fn parse(mut xml: &str) -> Result<Node> {
    let mut stack = vec![Node::default()];
    let mut count = 0;
    let mut spaces = 0usize;
    while let Some((value, rest)) = xml.split_once('<') {
        count += 1;
        if count > 500000 || stack.len() > 96 {
            return Err("XML complexity limit".into());
        }
        if !value.is_empty() {
            let decoded = decode(value)?;
            if stack.len() == 1 && decoded.trim().is_empty() {
                // formatting whitespace around the document element
            } else {
                stack.last_mut().unwrap().children.push(Node {
                    value: decoded,
                    ..Node::default()
                });
            }
        }
        if rest.starts_with("!--") {
            xml = rest.split_once("-->").ok_or("bad comment")?.1;
            continue;
        }
        if rest.starts_with('?') {
            xml = rest.split_once("?>").ok_or("bad XML header")?.1;
            continue;
        }
        if let Some(data) = rest.strip_prefix("![CDATA[") {
            let (data, tail) = data.split_once("]]>").ok_or("bad CDATA")?;
            stack.last_mut().unwrap().children.push(Node {
                value: data.into(),
                ..Node::default()
            });
            xml = tail;
            continue;
        }
        if rest.starts_with('!') {
            return Err("external XML declarations unsupported".into());
        }
        let mut quote = None;
        let end = rest
            .find(|c| {
                if quote == Some(c) {
                    quote = None;
                } else if quote.is_none() {
                    if c == '>' {
                        return true;
                    }
                    if matches!(c, '\'' | '"') {
                        quote = Some(c)
                    }
                }
                false
            })
            .ok_or("unclosed tag")?;
        xml = &rest[end + 1..];
        let raw = rest[..end].trim();
        if let Some(close) = raw.strip_prefix('/') {
            if stack.len() < 2 {
                return Err("unexpected closing tag".into());
            }
            let node = stack.pop().unwrap();
            if node.tag != local(close) {
                return Err("mismatched tag".into());
            }
            stack.last_mut().unwrap().children.push(node);
            continue;
        }
        let raw_tag = raw.trim_end_matches('/');
        let (tag, mut attrs) = raw_tag
            .split_once(char::is_whitespace)
            .unwrap_or((raw_tag, ""));
        if tag.is_empty() || tag.starts_with('!') || tag.contains('<') {
            return Err("bad XML tag".into());
        }
        let mut node = Node {
            tag: local(tag).into(),
            ..Node::default()
        };
        while let Some((key, tail)) = attrs.trim_start().split_once('=') {
            let tail = tail.trim_start();
            let q = tail
                .chars()
                .next()
                .filter(|c| matches!(c, '\'' | '"'))
                .ok_or("bad XML attribute")?;
            let (value, rest) = tail[1..].split_once(q).ok_or("unterminated attribute")?;
            let name = local(key.trim());
            let key = if name == "id" && key.contains(':') {
                "rel_id"
            } else {
                name
            };
            node.attrs.push((key.into(), decode(value)?));
            attrs = rest;
        }
        if node.tag == "s" && !node.attr("c").is_empty() {
            let n = node.attr("c").parse::<usize>()?;
            if n == 0 || n > (1 << 20) - spaces {
                return Err("ODF space limit".into());
            }
            spaces += n;
        }
        if raw.ends_with('/') {
            stack.last_mut().unwrap().children.push(node)
        } else {
            stack.push(node)
        }
    }
    if stack.len() != 1 {
        return Err("incomplete XML".into());
    }
    if !xml.trim().is_empty() {
        return Err("trailing content after XML document".into());
    }
    let root = stack.pop().unwrap();
    let mut elements = root.children.iter().filter(|n| !n.tag.is_empty());
    elements.next().ok_or("empty XML document")?;
    if elements.next().is_some()
        || root.children.iter().any(|n| n.tag.is_empty() && !n.value.trim().is_empty())
    {
        return Err("XML document must have one root element".into());
    }
    Ok(root)
}

impl Node {
    pub(crate) fn root(&self) -> Option<&Node> {
        self.children.iter().find(|n| !n.tag.is_empty())
    }
    pub(crate) fn attr(&self, k: &str) -> &str {
        self.attrs
            .iter()
            .find(|(key, _)| key == k)
            .map_or("", |(_, v)| v)
    }
    pub(crate) fn collect<'a>(&'a self, k: &str, out: &mut Vec<&'a Node>) {
        for c in &self.children {
            if c.tag == k {
                out.push(c)
            } else {
                c.collect(k, out)
            }
        }
    }
    pub(crate) fn all(&self, k: &str) -> Vec<&Node> {
        let mut v = vec![];
        self.collect(k, &mut v);
        v
    }
    pub(crate) fn first(&self, k: &str) -> Option<&Node> {
        self.children
            .iter()
            .find_map(|c| if c.tag == k { Some(c) } else { c.first(k) })
    }
    pub(crate) fn content(&self) -> String {
        let mut out = self.value.clone();
        for c in &self.children {
            match c.tag.as_str() {
                "tab" => out.push('\t'),
                "line-break" | "br" => out.push('\n'),
                "s" => out += &" ".repeat(c.attr("c").parse().unwrap_or(1)),
                _ => out += &c.content(),
            }
        }
        out
    }
    pub(crate) fn runs(&self) -> String {
        let mut out = String::new();
        self.append_runs(&mut out);
        out
    }
    pub(crate) fn append_runs(&self, out: &mut String) {
        match self.tag.as_str() {
            "t" => *out += &self.content(),
            "br" | "cr" => out.push('\n'),
            "tab" => out.push('\t'),
            "rPh" => (),
            _ => {
                for c in &self.children {
                    c.append_runs(out)
                }
            }
        }
    }
}

pub(crate) struct Parts<'a> {
    pub(crate) zip: ZipArchive<Cursor<&'a [u8]>>,
    pub(crate) left: usize,
}

impl Parts<'_> {
    pub(crate) fn xml(&mut self, name: &str) -> Result<Node> {
        let f = self.zip.by_name(name)?;
        let mut s = String::new();
        f.take(self.left as u64 + 1).read_to_string(&mut s)?;
        self.left = self
            .left
            .checked_sub(s.len())
            .ok_or("archive decompression limit")?;
        parse(&s)
    }
    pub(crate) fn xml_root(&mut self, name: &str, expected: &str) -> Result<Node> {
        let node = self.xml(name)?;
        if node.root().map(|root| root.tag.as_str()) != Some(expected) {
            return Err(format!("{name}: expected XML root <{expected}>").into());
        }
        Ok(node)
    }
    pub(crate) fn text(&mut self, name: &str, cap: usize) -> Result<String> {
        let file = self.zip.by_name(name).map_err(|_| format!("missing {name}"))?;
        let mut s = String::new();
        file.take(cap as u64 + 1).read_to_string(&mut s)?;
        if s.len() > cap {
            return Err(format!("{name}: package entry too large").into());
        }
        Ok(s)
    }
}

pub(crate) fn repeat_count(node: &Node, key: &str, max: usize) -> Result<usize> {
    let raw = node.attr(key);
    if raw.is_empty() {
        return Ok(1);
    }
    let n = raw.parse()?;
    if n == 0 || n > max {
        return Err("invalid ODF repeat count".into());
    }
    Ok(n)
}

pub(crate) fn table(node: &Node, odf: bool, out: &mut String) -> Result<()> {
    let (tr, tc, para) = if odf {
        ("table-row", "table-cell", "p")
    } else {
        ("tr", "tc", "p")
    };
    for (i, row) in node.all(tr).into_iter().enumerate() {
        let cells = if odf {
            row.children
                .iter()
                .filter(|c| c.tag == tc || c.tag == "covered-table-cell")
                .collect()
        } else {
            row.all(tc)
        };
        if cells.is_empty() {
            continue;
        }
        let mut line = String::from("|");
        let mut columns = 0;
        let rows = repeat_count(row, "number-rows-repeated", 1048576)?;
        for cell in &cells {
            let mut value = cell
                .all(para)
                .iter()
                .map(|p| if odf { p.content() } else { p.runs() })
                .collect::<Vec<_>>()
                .join(" ");
            if value.is_empty() {
                value = cell.attr("value").into()
            }
            let count = repeat_count(cell, "number-columns-repeated", 16384 - columns)?;
            columns += count;
            let field = format!(
                " {} |",
                value
                    .replace('\\', "\\\\")
                    .replace('|', "\\|")
                    .replace(['\r', '\n'], " ")
            );
            if field.len().saturating_mul(count) + line.len() > 4 << 20 {
                return Err("table width limit".into());
            }
            line += &field.repeat(count);
        }
        line.push('\n');
        if line.len().saturating_mul(rows) > (4usize << 20).saturating_sub(out.len()) {
            return Err("table output limit".into());
        }
        *out += &line;
        if i == 0 {
            *out += &("| --- ".repeat(columns) + "|\n");
        }
        *out += &line.repeat(rows - 1);
    }
    Ok(())
}

pub(crate) fn blocks(node: &Node, out: &mut String, odf: bool, bullet: bool) -> Result<()> {
    match node.tag.as_str() {
        "tbl" | "table" => {
            if !node.attr("name").is_empty() {
                *out += &format!("## {}\n", node.attr("name"))
            }
            return table(node, odf, out);
        }
        "page" => *out += &format!("## {}\n", node.attr("name")),
        "notes" => *out += "Notes:\n",
        "sp" if node
            .first("ph")
            .is_some_and(|p| matches!(p.attr("type"), "title" | "ctrTitle")) =>
        {
            *out += "# "
        }
        "h" | "p" => {
            let content = if odf { node.content() } else { node.runs() };
            if content.trim().is_empty() {
                return Ok(());
            }
            let style = node
                .first("pStyle")
                .map_or("", |s| s.attr("val"))
                .to_lowercase();
            let level = if node.tag == "h" {
                node.attr("outline-level").parse().unwrap_or(1)
            } else if style == "title" {
                1
            } else {
                style
                    .strip_prefix("heading")
                    .and_then(|n| n.trim().parse().ok())
                    .unwrap_or(0usize)
            };
            if level > 0 {
                *out += &"#".repeat(level.min(6));
                out.push(' ')
            } else if bullet || node.first("numPr").is_some() || node.first("buChar").is_some() {
                *out += "- "
            }
            *out += &content;
            out.push('\n');
            return Ok(());
        }
        _ => (),
    }
    for c in &node.children {
        blocks(c, out, odf, bullet || node.tag == "list-item")?;
    }
    Ok(())
}

pub(crate) fn cell(s: &str) -> Result<(usize, usize)> {
    let s = s.trim().to_ascii_uppercase();
    // Only one optional `$` before the column letters and one before the row digits.
    let a = s.strip_prefix('$').unwrap_or(&s);
    let i = a
        .find(|c: char| c.is_ascii_digit())
        .ok_or("bad A1 coordinate")?;
    let (a, b) = a.split_at(i);
    let a = a.strip_suffix('$').unwrap_or(a);
    let row = b.parse::<usize>()?;
    if a.is_empty()
        || a.len() > 3
        || !a.bytes().all(|x| x.is_ascii_uppercase())
        || !(1..=1048576).contains(&row)
    {
        return Err("bad A1 coordinate".into());
    }
    let col = a.bytes().fold(0, |n, c| n * 26 + (c - b'A' + 1) as usize);
    if col > 16384 {
        return Err("column out of range".into());
    }
    Ok((col, row))
}

pub(crate) fn layer(v: &Value, name: &str) -> bool {
    v["content_layers"]
        .as_array()
        .is_some_and(|a| a.iter().any(|x| x == name))
}

/// Whether the first bytes of an unknown-extension file are text: valid UTF-8 and no
/// NUL. A multi-byte character cut by the 4096-byte head is only tolerated when the
/// file continues past the head (`truncated`); at the real end of the file an
/// incomplete sequence is invalid UTF-8 like any other, so a binary tail is refused
/// instead of garbled into text. A legitimate U+FFFD in a file is text, not a sign of
/// a bad decode.
pub(crate) fn is_text_head(head: &[u8], truncated: bool) -> bool {
    if head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(error) => truncated && error.error_len().is_none() && error.valid_up_to() + 4 > head.len(),
    }
}

/// Validated `start_seconds`/`end_seconds` clipping window. Non-negative, ordered,
/// and bounded by the same ceiling `validate` enforces, so a bad pair is refused
/// before any converter runs.
pub(crate) fn clip_bounds(v: &Value) -> Result<(Option<u64>, Option<u64>)> {
    let start = v["start_seconds"].as_u64();
    let end = v["end_seconds"].as_u64();
    if !v["start_seconds"].is_null() && start.is_none()
        || !v["end_seconds"].is_null() && end.is_none()
    {
        return Err("invalid clip bounds".into());
    }
    let max = crate::tools::MAX_MEDIA_SECONDS;
    if start.is_some_and(|s| s > max) || end.is_some_and(|e| e > max) {
        return Err(format!("clip bounds must be at most {max} seconds").into());
    }
    if let (Some(start), Some(end)) = (start, end)
        && end < start {
            return Err("end_seconds must not precede start_seconds".into());
        }
    Ok((start, end))
}

pub(crate) fn target(dir: &str, r: &Node) -> Result<String> {
    let raw = r.attr("Target");
    if !matches!(r.attr("TargetMode"), "" | "Internal")
        || raw.is_empty()
        || raw.starts_with("//")
        || raw.contains([':', '\\', '?', '#'])
    {
        return Err("invalid internal Office relationship".into());
    }
    let mut parts = Vec::new();
    if !raw.starts_with('/') {
        parts.extend(dir.split('/').filter(|s| !s.is_empty()));
    }
    for part in raw.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                parts.pop().ok_or("invalid Office path")?;
            }
            _ => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

/// The two OOXML relationship-type namespaces (transitional and strict).
pub(crate) const REL_NAMESPACES: [&str; 2] = [
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/",
    "http://purl.oclc.org/ooxml/officeDocument/relationships/",
];

/// Only a full relationship-type URI in a supported OOXML namespace names a part type;
/// suffix matching would accept an unrelated `http://evil.invalid/relationships/slide`.
pub(crate) fn relation_type(rel: &Node, kind: &str) -> bool {
    let value = rel.attr("Type");
    REL_NAMESPACES
        .iter()
        .any(|namespace| value.strip_prefix(namespace).is_some_and(|rest| rest == kind))
}

pub(crate) fn related(rels: &Node, node: &Node, dir: &str, expected_type: &str) -> Result<String> {
    let id = node.attr("rel_id");
    if id.is_empty() {
        return Err("unresolved Office relationship".into());
    }
    let mut matches = rels.all("Relationship").into_iter().filter(|r| r.attr("Id") == id);
    let r = matches.next().ok_or("unresolved Office relationship")?;
    if matches.next().is_some() {
        return Err(format!("ambiguous Office relationship id: {id}").into());
    }
    if !relation_type(r, expected_type) {
        return Err(format!("invalid Office relationship type for {id}: expected {expected_type}").into());
    }
    target(dir, r)
}

pub(crate) fn xlsx(p: &mut Parts, v: &Value, out: &mut String) -> Result<()> {
    let book = p.xml_root("xl/workbook.xml", "workbook")?;
    let rels = if p.zip.file_names().any(|n| n == "xl/_rels/workbook.xml.rels") {
        p.xml_root("xl/_rels/workbook.xml.rels", "Relationships")?
    } else {
        Node::default()
    };
    // Style and header metadata are read back, not silently dropped: fonts, fills,
    // number formats and bold headers survive a read/edit/write round trip.
    let styles = if p.zip.file_names().any(|n| n == "xl/styles.xml") {
        p.xml_root("xl/styles.xml", "styleSheet")?
    } else {
        Node::default()
    };
    let num_fmts: Vec<String> = styles
        .all("numFmts")
        .iter()
        .flat_map(|n| n.all("numFmt"))
        .map(|n| n.attr("formatCode"))
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
        .collect();
    let bold: usize = styles
        .all("fonts")
        .iter()
        .flat_map(|n| n.all("font"))
        .filter(|font| font.first("b").is_some())
        .count();
    let styled = !num_fmts.is_empty() || bold > 0;
    let strings = if p.zip.file_names().any(|n| n == "xl/sharedStrings.xml") {
        p.xml_root("xl/sharedStrings.xml", "sst")?
    } else {
        Node::default()
    }
        .all("si")
        .iter()
        .map(|n| n.runs())
        .collect::<Vec<_>>();
    if !v["visible_cells"].is_null() && !v["visible_cells"].is_string() {
        return Err("invalid visible_cells".into());
    }
    let (lo, hi) = if let Some(s) = v["visible_cells"].as_str() {
        let (a, b) = s.split_once(':').unwrap_or((s, s));
        (cell(a)?, cell(b)?)
    } else {
        ((1, 1), (16384, 1048576))
    };
    if lo.0 > hi.0 || lo.1 > hi.1 {
        return Err("reversed range".into());
    }
    let sheets = book.all("sheet");
    let index = v["sheet_index"].as_u64();
    if !v["sheet_index"].is_null() && index.is_none()
        || index.is_some_and(|n| n == 0 || n > sheets.len() as u64)
    {
        return Err("sheet_index out of range".into());
    }
    *out += &format!(
        "Sheets: {}{}\n",
        sheets.len(),
        if styled {
            format!(" (styled: {} number formats, {bold} bold fonts)", num_fmts.len())
        } else {
            String::new()
        }
    );
    for (i, sheet) in sheets.iter().enumerate() {
        let n = i + 1;
        *out += &format!("Sheet {n}: {}\n", sheet.attr("name"));
        if index.is_some_and(|id| id != n as u64) {
            continue;
        }
        let path = if sheet.attr("rel_id").is_empty() || rels.children.is_empty() {
            format!("xl/worksheets/sheet{n}.xml")
        } else {
            related(&rels, sheet, "xl", "worksheet")?
        };
        let data = p.xml_root(&path, "worksheet")?;
        let Some(grid) = data
            .root()
            .and_then(|w| w.children.iter().find(|c| c.tag == "sheetData"))
        else {
            return Err(format!("{path}: worksheet has no sheetData").into());
        };
        let mut y = 0usize;
        for row in grid.children.iter().filter(|n| n.tag == "row") {
            y = if row.attr("r").is_empty() {
                y + 1
            } else {
                row.attr("r").parse()?
            };
            if !(1..=1048576).contains(&y) {
                return Err("invalid row".into());
            }
            let mut x = 0;
            for c in row.children.iter().filter(|n| n.tag == "c") {
                if c.attr("r").is_empty() {
                    x += 1;
                    if x > 16384 {
                        return Err("column out of range".into());
                    }
                } else {
                    (x, y) = cell(c.attr("r"))?;
                }
                if x < lo.0 || x > hi.0 || y < lo.1 || y > hi.1 {
                    continue;
                }
                let cached = c.first("v").map(Node::content).unwrap_or_default();
                let has_cached = c.first("v").is_some();
                let value = cached;
                let mut value = match c.attr("t") {
                    "inlineStr" => c.runs(),
                    "s" | "b" if value.trim().is_empty() => String::new(),
                    "s" => strings
                        .get(value.trim().parse::<usize>()?)
                        .ok_or("bad shared string index")?
                        .clone(),
                    "b" => match value.trim() {
                        "1" | "true" => "TRUE".into(),
                        "0" | "false" => "FALSE".into(),
                        _ => return Err("invalid boolean cell".into()),
                    },
                    _ => value,
                };
                // `f` holds the expression exactly as authored; `v` is the value the
                // writer last cached. A workbook saved without a cached `<v>` is
                // reported as uncached rather than shown as an empty cell, so the
                // model never mistakes "not stored" for "blank".
                let formula = c
                    .first("f")
                    .map(|f| f.content())
                    .filter(|f| !f.trim().is_empty());
                let want_formula = layer(v, "formulas");
                let want_data = layer(v, "data");
                if let Some(formula) = formula.filter(|_| want_formula) {
                    let cached_text = if want_data && !value.is_empty() {
                        value
                    } else if want_data && !has_cached {
                        // The expression is present but no cached result exists.
                        format!("[uncached {}{y}]", col(x))
                    } else {
                        String::new()
                    };
                    value = format!("={formula}");
                    if !cached_text.is_empty() {
                        value.push_str(&format!(" → {cached_text}"));
                    }
                } else if want_formula && !want_data {
                    // Data was not requested: the cell is the expression alone.
                    value.clear();
                }
                if !value.is_empty() {
                    *out += &format!("{}{y}: {value}\n", col(x));
                }
                if out.len() > 1024 * 1024 {
                    return Err("use a smaller visible_cells range".into());
                }
            }
        }
        // Header metadata: a first row whose every cell is style-marked and carries
        // a value is reported as the header row, so header styling survives the
        // read instead of blurring into the data. Plain inline strings are data.
        if let Some(first) = grid.children.iter().find(|n| n.tag == "row") {
            let cells: Vec<&Node> = first.children.iter().filter(|n| n.tag == "c").collect();
            if cells.len() >= 2
                && cells.iter().all(|c| {
                    let styled = !c.attr("s").is_empty();
                    let present = c.first("v").is_some() || !c.runs().is_empty();
                    styled && present
                })
            {
                let header = first.attr("r");
                let header = if header.is_empty() { "1" } else { header };
                *out += &format!("Header row: {header}\n");
            }
        }
    }
    *out += PROVENANCE;
    Ok(())
}

/// Readback provenance. XML parts come from this parser (`native_xml`); rendered
/// pages, when requested, come from `pdftoppm`. A native Word/Excel renderer is
/// never claimed, so the model cannot over-trust the readback.
pub(crate) const PROVENANCE: &str = "Renderer: native_xml\n";

pub(crate) fn package_manifest(p: &mut Parts, ext: &str, main: &str) -> Result<()> {
    let expected_type = match ext {
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
        _ => return Err(format!("unsupported office format: {ext}").into()),
    };
    let names: std::collections::HashSet<String> =
        p.zip.file_names().map(str::to_owned).collect();
    let types = p.xml_root("[Content_Types].xml", "Types")?;
    let mut overrides = std::collections::HashSet::new();
    let mut main_type = None;
    for node in types.all("Override") {
        let part = node.attr("PartName").trim_start_matches('/');
        let content_type = node.attr("ContentType");
        if part.is_empty() || !overrides.insert(part.to_owned()) || content_type.is_empty() {
            return Err(format!("invalid {ext} package: malformed content-type override").into());
        }
        if !names.contains(part) {
            return Err(format!("invalid {ext} package: content-type names missing part {part}").into());
        }
        if part == main {
            main_type = Some(content_type);
        }
    }
    if main_type != Some(expected_type) {
        return Err(format!("invalid {ext} package: wrong main content type").into());
    }
    let rels = p.xml_root("_rels/.rels", "Relationships")?;
    let mut ids = std::collections::HashSet::new();
    let mut office = 0;
    for rel in rels.all("Relationship") {
        let id = rel.attr("Id");
        if id.is_empty() || !ids.insert(id.to_owned()) {
            return Err(format!("invalid {ext} package: duplicate or empty relationship id").into());
        }
        let kind = rel.attr("Type");
        if kind.is_empty() {
            return Err(format!("invalid {ext} package: relationship without a type").into());
        }
        if rel.attr("TargetMode") == "External" {
            continue;
        }
        let target = target("", rel)?;
        if !names.contains(&target) {
            return Err(format!("invalid {ext} package: relationship target {target} is missing").into());
        }
        if relation_type(rel, "officeDocument") {
            office += 1;
            if target != main {
                return Err(format!("invalid {ext} package: officeDocument relationship does not name {main}").into());
            }
        }
    }
    if office != 1 {
        return Err(format!("invalid {ext} package: missing officeDocument relationship").into());
    }
    Ok(())
}

pub(crate) fn office(bytes: &[u8], ext: &str, v: &Value) -> Result<String> {
    let mut p = Parts {
        // A truncated or corrupt archive is reported as damaged, not as a
        // misleading per-part failure, so the caller can re-save the source.
        zip: ZipArchive::new(Cursor::new(bytes))
            .map_err(|e| format!("corrupt or truncated {ext} archive: {e}"))?,
        left: 32 << 20,
    };
    // An unrelated ZIP is not an Office/ODF document just because a same-named part was
    // dropped into it: require the package family's own container entries.
    let names: Vec<String> = p.zip.file_names().map(str::to_owned).collect();
    let mut unique = std::collections::HashSet::new();
    if names.len() != p.zip.len() || names.iter().any(|name| !unique.insert(name.as_str())) {
        return Err(format!("invalid {ext} package: duplicate ZIP entries").into());
    }
    let owned = match ext {
        "docx" => names.iter().any(|n| n.starts_with("word/")),
        "xlsx" => names.iter().any(|n| n.starts_with("xl/")),
        "pptx" => names.iter().any(|n| n == "ppt/presentation.xml" || n.starts_with("ppt/slides/")),
        _ => names.iter().any(|n| n == "content.xml")
            && (names.iter().any(|n| n == "mimetype") || names.iter().any(|n| n.starts_with("META-INF/"))),
    };
    if !owned {
        return Err(format!("not a valid {ext} package: required package entries are missing").into());
    }
    match ext {
        "docx" | "xlsx" | "pptx" => {
            let main = match ext {
                "docx" => "word/document.xml",
                "xlsx" => "xl/workbook.xml",
                _ => "ppt/presentation.xml",
            };
            package_manifest(&mut p, ext, main)?;
        }
        "odt" | "ods" | "odp" => {
            let expected = match ext {
                "odt" => "application/vnd.oasis.opendocument.text",
                "ods" => "application/vnd.oasis.opendocument.spreadsheet",
                _ => "application/vnd.oasis.opendocument.presentation",
            };
            let mime = p.text("mimetype", 128)?;
            if mime != expected {
                return Err(format!("not a valid {ext} package: mimetype must be {expected}").into());
            }
        }
        _ => return Err(format!("unsupported office format: {ext}").into()),
    }
    let mut out = String::new();
    match ext {
        "docx" => blocks(&p.xml_root("word/document.xml", "document")?, &mut out, false, false)?,
        "xlsx" => xlsx(&mut p, v, &mut out)?,
        "pptx" => {
            let mut slides = Vec::new();
            let main = p.xml_root("ppt/presentation.xml", "presentation")?;
            let rels = p.xml_root("ppt/_rels/presentation.xml.rels", "Relationships")?;
            let list = main
                .first("sldIdLst")
                .ok_or("not a valid pptx package: missing sldIdLst")?;
            for slide in list.children.iter().filter(|s| s.tag == "sldId") {
                slides.push(related(&rels, slide, "ppt", "slide")?);
            }
            if slides.is_empty() {
                return Err("not a valid pptx package: presentation has no slides".into());
            }
            for (i, path) in slides.iter().enumerate() {
                out += &format!("## Slide {}\n", i + 1);
                blocks(&p.xml_root(path, "sld")?, &mut out, false, false)?;
                let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
                let rel_path = format!("{dir}/_rels/{file}.rels").trim_start_matches('/').to_owned();
                let rels = if p.zip.file_names().any(|n| n == rel_path) {
                    p.xml_root(&rel_path, "Relationships")?
                } else {
                    Node::default()
                };
                let notes = if let Some(r) = rels
                    .all("Relationship")
                    .into_iter()
                    .find(|r| relation_type(r, "notesSlide"))
                {
                    p.xml_root(&target(dir, r)?, "notes")?
                } else {
                    continue;
                };
                blocks(&notes, &mut out, false, false)?;
            }
        }
        _ => blocks(&p.xml_root("content.xml", "document-content")?, &mut out, true, false)?,
    }
    Ok(out)
}

/// The first 4 KiB of a converter's stderr, drained to EOF so the writer never
/// blocks on a full pipe; everything past the head is discarded.
pub(crate) fn stderr_head(pipe: impl Read) -> Option<Vec<u8>> {
    const HEAD: usize = 4096;
    let mut kept = Vec::new();
    let mut pipe = pipe;
    let mut buf = [0u8; 8192];
    let mut skipped = 0usize;
    let mut total = 0usize;
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                let room = HEAD.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
                skipped += n.saturating_sub(room);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let _ = (skipped, total);
    Some(kept)
}

/// A safe, fixed phrase for a converter's stderr: a known reason by substring, never
/// the raw text, which can carry file names, codec dumps or copies of the input.
pub(crate) fn safe_media_reason(stderr: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    [
        ("invalid data", "invalid data"),
        ("unknown", "unsupported input"),
        ("not found", "missing codec or helper"),
        ("permission denied", "permission denied"),
        ("unauthorized", "permission denied"),
        ("memory", "out of memory"),
        ("timed out", "timed out"),
        ("truncated", "truncated input"),
        ("corrupt", "corrupt input"),
    ]
    .into_iter()
    .find(|(needle, _)| text.contains(needle))
    .map(|(_, reason)| reason)
}

// Feed the already-authorized bytes via stdin, never reopen a path by name.
pub(crate) fn convert(program: &str, args: &[&str], bytes: &[u8]) -> Result<Vec<u8>> {
    convert_limited(program, args, bytes, 4 << 20)
}

pub(crate) fn unescape_pdf_literal(s: &[u8]) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] != b'\\' || i + 1 >= s.len() {
            out.push(s[i]);
            i += 1;
            continue;
        }
        i += 1;
        match s[i] {
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'(' | b')' | b'\\' => out.push(s[i]),
            b'\r' => {
                if i + 1 < s.len() && s[i + 1] == b'\n' { i += 1; }
            }
            b'\n' => {}
            c if (b'0'..=b'7').contains(&c) => {
                let mut value = c - b'0';
                for _ in 0..2 {
                    if i + 1 < s.len() && (b'0'..=b'7').contains(&s[i + 1]) {
                        i += 1;
                        value = value.wrapping_mul(8).wrapping_add(s[i] - b'0');
                    } else {
                        break;
                    }
                }
                out.push(value);
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Literal-string fallback for simple PDFs when `pdftotext` is absent.
pub(crate) fn pdf_literals(data: &[u8], start: u64, end: u64) -> String {
    use std::sync::LazyLock;
    static BLOCKS: LazyLock<regex::bytes::Regex> =
        LazyLock::new(|| regex::bytes::Regex::new(r"(?s)\bBT\b(.*?)\bET\b").unwrap());
    const BUDGET: usize = 64 * 1024;
    let mut out = String::new();
    let mut truncated = false;
    fn append(out: &mut String, truncated: &mut bool, text: &str) -> bool {
        if *truncated { return false; }
        let room = BUDGET.saturating_sub(out.len());
        if text.len() > room {
            let mut cut = room.min(text.len());
            while cut > 0 && !text.is_char_boundary(cut) { cut -= 1; }
            out.push_str(&text[..cut]);
            out.push_str("\n... (truncated)");
            *truncated = true;
            false
        } else {
            out.push_str(text);
            true
        }
    }
    let mut page = 0u64;
    let mut rest = data;
    loop {
        let (stream, tail) = match rest.windows(b"endstream".len()).position(|w| w == b"endstream") {
            Some(i) => (&rest[..i], Some(&rest[i + b"endstream".len()..])),
            None => (rest, None),
        };
        if !BLOCKS.is_match(stream) {
            // A stream contributes a page only when it has a text block.
        } else {
            page += 1;
            if page >= start && (end == 0 || page <= end) {
                for block in BLOCKS.captures_iter(stream) {
                    let content = &block[1];
                    let mut i = 0;
                    while i < content.len() {
                        if content[i] != b'(' { i += 1; continue; }
                        let mut end = i + 1;
                        while end < content.len() {
                            if content[end] == b'\\' {
                                end += 2;
                            } else if content[end] == b')' || content[end] == b'(' {
                                break;
                            } else {
                                end += 1;
                            }
                        }
                        if end >= content.len() || content[end] != b')' {
                            i = end.max(i + 1);
                            continue;
                        }
                        if !append(&mut out, &mut truncated, &unescape_pdf_literal(&content[i + 1..end])) { break; }
                        if !append(&mut out, &mut truncated, " ") { break; }
                        i = end + 1;
                    }
                    if truncated || !append(&mut out, &mut truncated, "\n") { break; }
                }
            }
        }
        match tail {
            Some(tail) if !truncated => rest = tail,
            _ => break,
        }
    }
    out.trim().to_owned()
}

/// A missing `ffmpeg`/`ffprobe` (or one that cannot be executed) is reported as an
/// install problem, not as a raw OS error the model cannot act on.
#[derive(Debug)]
pub(crate) struct SpawnError {
    pub(crate) program: String,
    pub(crate) kind: std::io::ErrorKind,
    pub(crate) error: std::io::Error,
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            std::io::ErrorKind::NotFound => write!(f, "{} is not installed; media conversion is unavailable", self.program),
            std::io::ErrorKind::PermissionDenied => write!(f, "{} is not executable", self.program),
            _ => write!(f, "{}: {}", self.program, self.error),
        }
    }
}

impl std::error::Error for SpawnError {}

pub(crate) fn convert_spawn_error(program: &str, error: std::io::Error) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(SpawnError { program: program.to_owned(), kind: error.kind(), error })
}

pub(crate) fn convert_limited(program: &str, args: &[&str], bytes: &[u8], limit: usize) -> Result<Vec<u8>> {
    convert_before(program, args, bytes, limit, CONVERT_TIMEOUT)
}

pub(crate) const CONVERT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Runs `program` with `args`, feeding it `bytes` through a pipe, under a deadline
/// that stays active until every holder of the pipes has ended. The child leads its
/// own process group so a codec helper that keeps the output or error pipe open
/// cannot extend the wait past the deadline: the whole group is killed then, and
/// the stderr drain is joined under the same deadline instead of unbounded.
pub(crate) fn convert_before(program: &str, args: &[&str], bytes: &[u8], limit: usize, timeout: std::time::Duration) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    // A codec can leave helpers holding both pipe ends after its own exit.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.args(args)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| convert_spawn_error(program, e))?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    // The converter's stderr is drained on its own thread so a chatty codec never
    // blocks on a full pipe; only a bounded head is kept and only a known phrase of
    // it is ever reported, since the raw text can echo file names and request bodies.
    let err = child.stderr.take().unwrap();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let payload = bytes.to_vec();
    // Detached threads, not scoped ones: a descendant that left the killed group can
    // keep a pipe open forever, and timing out must return without joining it.
    let writer_done = done_tx.clone();
    std::thread::spawn(move || {
        let _ = input.write_all(&payload);
        let _ = writer_done.send(0u8);
    });
    let reader_done = done_tx.clone();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let result = output.take(limit as u64 + 1).read_to_end(&mut buf).map(|_| buf);
        let _ = out_tx.send(result);
        let _ = reader_done.send(1u8);
    });
    std::thread::spawn(move || {
        let _ = err_tx.send(stderr_head(err));
        let _ = done_tx.send(2u8);
    });
    let deadline = std::time::Instant::now() + timeout;
    let mut finished = 0u8;
    loop {
        while let Ok(which) = done_rx.try_recv() {
            finished |= 1 << which;
        }
        // Keep the leader unreaped (and its group id reserved) while any pipe can
        // still be held by a descendant.
        if finished == 0b111 && let Some(status) = child.try_wait()? {
            if !status.success() {
                let reason = err_rx.try_recv().ok().flatten().as_deref().and_then(safe_media_reason);
                return Err(match reason {
                    Some(reason) => format!("{program} failed: {reason}").into(),
                    None => format!("{program} failed").into(),
                });
            }
            break;
        }
        if std::time::Instant::now() >= deadline {
            kill_group(&mut child);
            return Err("media conversion timed out".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // All three detached helpers have finished, so this receive cannot block.
    let data = out_rx.try_recv().map_err(|_| "media reader failed")??;
    if data.len() > limit {
        return Err("media output exceeds limit".into());
    }
    Ok(data)
}

/// Kills the child and every process in its group, then reaps the leader.
pub(crate) fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: this is our own process group, leader not yet reaped.
        unsafe { libc::kill(-pid, libc::SIGKILL); }
    }
    let _ = child.kill();
    let _ = child.wait();
}

// image2pipe concatenates frames. Walk chunks instead of searching compressed
// pixels for a delimiter; never return partial or surplus images to the model.
pub(crate) fn png_crc(kind: &[u8], payload: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in kind.iter().chain(payload) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { 0xedb8_8320 ^ (crc >> 1) } else { crc >> 1 };
        }
    }
    !crc
}
