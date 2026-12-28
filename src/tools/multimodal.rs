use super::{Tools, office_write::col, read_up_to};
use crate::Result;
use serde_json::Value;
use std::{
    io::{Cursor, Read, Write},
    process::{Command, Stdio},
};
use zip::ZipArchive;

// Parse only XML parts inside the archive. No DTDs, entity expansion or external targets.
#[derive(Default)]
struct Node {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
    value: String,
}
fn decode(s: &str) -> Result<String> {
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
fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}
fn parse(mut xml: &str) -> Result<Node> {
    let mut stack = vec![Node::default()];
    let mut count = 0;
    let mut spaces = 0usize;
    while let Some((value, rest)) = xml.split_once('<') {
        count += 1;
        if count > 500000 || stack.len() > 96 {
            return Err("XML complexity limit".into());
        }
        if !value.is_empty() {
            stack.last_mut().unwrap().children.push(Node {
                value: decode(value)?,
                ..Node::default()
            });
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
    Ok(stack.pop().unwrap())
}
impl Node {
    fn attr(&self, k: &str) -> &str {
        self.attrs
            .iter()
            .find(|(key, _)| key == k)
            .map_or("", |(_, v)| v)
    }
    fn collect<'a>(&'a self, k: &str, out: &mut Vec<&'a Node>) {
        for c in &self.children {
            if c.tag == k {
                out.push(c)
            } else {
                c.collect(k, out)
            }
        }
    }
    fn all(&self, k: &str) -> Vec<&Node> {
        let mut v = vec![];
        self.collect(k, &mut v);
        v
    }
    fn first(&self, k: &str) -> Option<&Node> {
        self.children
            .iter()
            .find_map(|c| if c.tag == k { Some(c) } else { c.first(k) })
    }
    fn content(&self) -> String {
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
    fn runs(&self) -> String {
        let mut out = String::new();
        self.append_runs(&mut out);
        out
    }
    fn append_runs(&self, out: &mut String) {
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
struct Parts<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    left: usize,
}
impl Parts<'_> {
    fn xml(&mut self, name: &str) -> Result<Node> {
        let f = self.zip.by_name(name)?;
        let mut s = String::new();
        f.take(self.left as u64 + 1).read_to_string(&mut s)?;
        self.left = self
            .left
            .checked_sub(s.len())
            .ok_or("archive decompression limit")?;
        parse(&s)
    }
    fn optional(&mut self, name: &str) -> Result<Node> {
        if self.zip.file_names().any(|n| n == name) {
            self.xml(name)
        } else {
            Ok(Node::default())
        }
    }
}
fn repeat_count(node: &Node, key: &str, max: usize) -> Result<usize> {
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
fn table(node: &Node, odf: bool, out: &mut String) -> Result<()> {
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
fn blocks(node: &Node, out: &mut String, odf: bool, bullet: bool) -> Result<()> {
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
fn cell(s: &str) -> Result<(usize, usize)> {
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
fn layer(v: &Value, name: &str) -> bool {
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
fn is_text_head(head: &[u8], truncated: bool) -> bool {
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
fn clip_bounds(v: &Value) -> Result<(Option<u64>, Option<u64>)> {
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
    if let (Some(start), Some(end)) = (start, end) {
        if end < start {
            return Err("end_seconds must not precede start_seconds".into());
        }
    }
    Ok((start, end))
}
fn target(dir: &str, r: &Node) -> Result<String> {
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
fn related(rels: &Node, node: &Node, dir: &str) -> Result<String> {
    let id = node.attr("rel_id");
    let r = rels
        .all("Relationship")
        .into_iter()
        .find(|r| !id.is_empty() && r.attr("Id") == id)
        .ok_or("unresolved Office relationship")?;
    target(dir, r)
}
fn xlsx(p: &mut Parts, v: &Value, out: &mut String) -> Result<()> {
    let book = p.xml("xl/workbook.xml")?;
    let rels = p.optional("xl/_rels/workbook.xml.rels")?;
    // Style and header metadata are read back, not silently dropped: fonts, fills,
    // number formats and bold headers survive a read/edit/write round trip.
    let styles = p.optional("xl/styles.xml")?;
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
    let strings = p
        .optional("xl/sharedStrings.xml")?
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
            related(&rels, sheet, "xl")?
        };
        let data = p.xml(&path)?;
        let Some(grid) = data
            .first("worksheet")
            .and_then(|w| w.children.iter().find(|c| c.tag == "sheetData"))
        else {
            continue;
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
                let header = if header.is_empty() { "1" } else { &header };
                *out += &format!("Header row: {header}\n");
            }
        }
    }
    *out += &PROVENANCE;
    Ok(())
}
/// Readback provenance. XML parts come from this parser (`native_xml`); rendered
/// pages, when requested, come from `pdftoppm`. A native Word/Excel renderer is
/// never claimed, so the model cannot over-trust the readback.
const PROVENANCE: &str = "Renderer: native_xml\n";
fn office(bytes: &[u8], ext: &str, v: &Value) -> Result<String> {
    let mut p = Parts {
        // A truncated or corrupt archive is reported as damaged, not as a
        // misleading per-part failure, so the caller can re-save the source.
        zip: ZipArchive::new(Cursor::new(bytes))
            .map_err(|e| format!("corrupt or truncated {ext} archive: {e}"))?,
        left: 32 << 20,
    };
    let mut out = String::new();
    match ext {
        "docx" => blocks(&p.xml("word/document.xml")?, &mut out, false, false)?,
        "xlsx" => xlsx(&mut p, v, &mut out)?,
        "pptx" => {
            let mut slides = Vec::new();
            let has_manifest = p.zip.file_names().any(|s| s == "ppt/presentation.xml");
            if has_manifest {
                let main = p.xml("ppt/presentation.xml")?;
                let rels = p.optional("ppt/_rels/presentation.xml.rels")?;
                if let Some(list) = main.first("sldIdLst") {
                    for slide in list.children.iter().filter(|s| s.tag == "sldId") {
                        slides.push(related(&rels, slide, "ppt")?);
                    }
                }
            } else {
                let mut ids = p
                    .zip
                    .file_names()
                    .filter_map(|s| {
                        s.strip_prefix("ppt/slides/slide")?
                            .strip_suffix(".xml")?
                            .parse::<usize>()
                            .ok()
                    })
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                slides.extend(
                    ids.into_iter()
                        .map(|id| format!("ppt/slides/slide{id}.xml")),
                );
            }
            for (i, path) in slides.iter().enumerate() {
                out += &format!("## Slide {}\n", i + 1);
                blocks(&p.xml(path)?, &mut out, false, false)?;
                let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
                let rels =
                    p.optional(format!("{dir}/_rels/{file}.rels").trim_start_matches('/'))?;
                let notes = if let Some(r) = rels
                    .all("Relationship")
                    .into_iter()
                    .find(|r| r.attr("Type").ends_with("/notesSlide"))
                {
                    p.xml(&target(dir, r)?)?
                } else if !has_manifest && rels.children.is_empty() {
                    p.optional(&format!(
                        "ppt/notesSlides/notesSlide{}",
                        file.trim_start_matches("slide")
                    ))?
                } else {
                    continue;
                };
                blocks(&notes, &mut out, false, false)?;
            }
        }
        _ => blocks(&p.xml("content.xml")?, &mut out, true, false)?,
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
fn convert(program: &str, args: &[&str], bytes: &[u8]) -> Result<Vec<u8>> {
    convert_limited(program, args, bytes, 4 << 20)
}
/// A missing `ffmpeg`/`ffprobe` (or one that cannot be executed) is reported as an
/// install problem, not as a raw OS error the model cannot act on.
fn convert_spawn_error(program: &str, error: std::io::Error) -> Box<dyn std::error::Error + Send + Sync> {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            format!("{program} is not installed; media conversion is unavailable").into()
        }
        std::io::ErrorKind::PermissionDenied => format!("{program} is not executable").into(),
        _ => format!("{program}: {error}").into(),
    }
}
fn convert_limited(program: &str, args: &[&str], bytes: &[u8], limit: usize) -> Result<Vec<u8>> {
    convert_before(program, args, bytes, limit, CONVERT_TIMEOUT)
}
const CONVERT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Runs `program` with `args`, feeding it `bytes` through a pipe, under a deadline
/// that stays active until every holder of the pipes has ended. The child leads its
/// own process group so a codec helper that keeps the output or error pipe open
/// cannot extend the wait past the deadline: the whole group is killed then, and
/// the stderr drain is joined under the same deadline instead of unbounded.
fn convert_before(program: &str, args: &[&str], bytes: &[u8], limit: usize, timeout: std::time::Duration) -> Result<Vec<u8>> {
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
fn kill_group(child: &mut std::process::Child) {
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
fn split_frames(mut data: &[u8], count: usize) -> Result<Vec<&[u8]>> {
    let mut frames = Vec::new();
    for _ in 0..count {
        if dimensions(data).is_none() || !data.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("missing PNG frame".into());
        }
        let mut pos = 8;
        let mut pixels = false;
        loop {
            let header = data.get(pos..pos + 8).ok_or("truncated PNG chunk")?;
            let size = u32::from_be_bytes(header[..4].try_into()?) as usize;
            if size > 4 << 20 {
                return Err("PNG frame exceeds 4 MiB".into());
            }
            let end = pos + 12 + size;
            if end > data.len() || end > 4 << 20 {
                return Err("invalid PNG length".into());
            }
            match &header[4..] {
                b"IHDR" if pos != 8 => return Err("repeated PNG header".into()),
                b"IDAT" => pixels |= size > 0,
                b"IEND" => {
                    if size != 0 || !pixels { return Err("invalid PNG end".into()); }
                    frames.push(&data[..end]);
                    data = &data[end..];
                    break;
                }
                _ => {}
            }
            pos = end;
        }
    }
    if !data.is_empty() { return Err("unexpected extra frame".into()); }
    Ok(frames)
}

pub(crate) fn dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let le = |s: &[u8]| u16::from_le_bytes([s[0], s[1]]) as u32;
    let be = |s: &[u8]| u16::from_be_bytes([s[0], s[1]]) as u32;
    if b.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") && b.len() >= 24 {
        return Some((
            u32::from_be_bytes(b[16..20].try_into().ok()?),
            u32::from_be_bytes(b[20..24].try_into().ok()?),
        ));
    }
    if b.starts_with(b"GIF") && b.len() >= 10 {
        return Some((le(&b[6..]), le(&b[8..])));
    }
    if b.starts_with(b"RIFF") && b.len() >= 25 && &b[8..12] == b"WEBP" {
        match &b[12..16] {
            b"VP8X" if b.len() >= 30 => {
                return Some((
                    1 + le(&b[24..]) + ((b[26] as u32) << 16),
                    1 + le(&b[27..]) + ((b[29] as u32) << 16),
                ));
            }
            b"VP8L" if b[20] == 0x2f && b[24] & 0xe0 == 0 => {
                return Some((
                    1 + (le(&b[21..]) & 16383),
                    1 + ((le(&b[22..]) >> 6) | ((b[24] as u32 & 15) << 10)),
                ));
            }
            b"VP8 " if b.len() >= 30 && b[23..26] == [0x9d, 1, 0x2a] => {
                return Some((le(&b[26..]) & 16383, le(&b[28..]) & 16383));
            }
            _ => (),
        }
    }
    if b.starts_with(&[255, 216]) {
        let mut d = &b[2..];
        while d.len() >= 9 && d[0] == 255 {
            if matches!(d[1], 0xd9 | 0xda) {
                return None;
            }
            if d[1] == 255 {
                d = &d[1..];
                continue;
            }
            if matches!(d[1],192..=195|197..=199|201..=203|205..=207) {
                return Some((be(&d[7..]), be(&d[5..])));
            }
            d = d.get(2 + be(&d[2..]) as usize..)?;
        }
    }
    None
}
pub(super) fn read(tools: &Tools, tool: &str, v: &Value) -> Result<Option<(String, Vec<String>)>> {
    let path = v["path"].as_str().ok_or("missing path")?;
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let ext = ext.as_str();
    let mut images = vec![];
    if let Some((mime, data, size)) = crate::context::read_image_details(tools, path)? {
        let size = size
            .map(|(w, h)| format!(", {w}×{h}, width={w} height={h}"))
            .unwrap_or_default();
        return Ok(Some((
            format!("Image {path} ({mime}{size})"),
            vec![format!("data:{mime};base64,{data}")],
        )));
    }
    if tool == "view_image" {
        return Err("view_image requires a supported image file".into());
    }
    if !matches!(
        ext,
        "xlsx"
            | "docx"
            | "pptx"
            | "ods"
            | "odt"
            | "odp"
            | "pdf"
            | "mp3"
            | "wav"
            | "m4a"
            | "mp4"
            | "webm"
    ) {
        // An unrecognized extension is read as text when the bytes really are UTF-8
        // (falling back to the numbered-lines reader); otherwise it is refused with
        // the supported set instead of garbling binary into text.
        if let Ok(file) = tools.open(path).and_then(|f| f.ok_or("file does not exist".into())) {
            let (head, truncated) = read_up_to(&file, 4096)?;
            if !is_text_head(&head, truncated) {
                return Err(format!(
                    "unsupported format '{ext}'; supported: xlsx, docx, pptx, ods, odt, odp, \
                     pdf, mp3, wav, m4a, mp4, webm, png, jpg, jpeg, gif, webp, and UTF-8 text"
                )
                .into());
            }
        }
        return Ok(None);
    }
    let file = tools.open(path)?.ok_or("file does not exist")?;
    let (bytes, over) = read_up_to(&file, 64 << 20)?;
    if over {
        return Err("media exceeds 64 MiB".into());
    }
    let mut attach = |png: Vec<u8>| -> Result<()> {
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("no PNG frame available".into());
        }
        images.push(format!(
            "data:image/png;base64,{}",
            crate::context::base64(&png)
        ));
        Ok(())
    };
    let summary = match ext {
        "pdf" => {
            for field in ["start_page", "end_page"] {
                if !v[field].is_null() && v[field].as_u64().unwrap_or(0) == 0 {
                    return Err("invalid PDF range".into());
                }
            }
            let first = v["start_page"].as_u64().unwrap_or(1);
            let visual = layer(v, "page_image");
            let last =
                v["end_page"]
                    .as_u64()
                    .unwrap_or(if visual { first } else { u32::MAX as u64 / 2 });
            if last < first || last > i32::MAX as u64 || visual && last - first >= 6 {
                return Err("invalid PDF range (up to six images)".into());
            }
            let mut out = String::new();
            out += &format!(
                "Renderer: {}\n",
                if visual { "pdftoppm" } else { "pdftotext" }
            );
            if !visual || layer(v, "page_text") {
                let raw = convert(
                    "pdftotext",
                    &["-f", &first.to_string(), "-l", &last.to_string(), "-", "-"],
                    &bytes,
                )?;
                for (i, page) in String::from_utf8_lossy(&raw)
                    .split_terminator('\x0c')
                    .enumerate()
                {
                    out += &format!("Page {}\n{}\n", first + i as u64, page.trim())
                }
            }
            if visual {
                for n in first..=last {
                    let page = n.to_string();
                    attach(convert(
                        "pdftoppm",
                        &[
                            "-png",
                            "-singlefile",
                            "-scale-to",
                            "1200",
                            "-f",
                            &page,
                            "-l",
                            &page,
                            "-",
                        ],
                        &bytes,
                    )?)?;
                    out += &format!("Page {n} image\n");
                }
            }
            out
        }
        "mp3" | "wav" | "m4a" | "mp4" | "webm" => {
            // Bounded clipping: non-negative, ordered and no longer than the
            // documented maximum, so a read can never grow unbounded.
            let (start, end) = clip_bounds(v)?;
            let count = match &v["frames"] {
                Value::Null => u64::from(layer(v, "frames")),
                Value::Bool(b) => u64::from(*b),
                n => n.as_u64().ok_or("invalid frame count")?,
            };
            if count > 6 { return Err("up to six frames".into()); }
            // The cache protocol supports seeking back from the trailing moov
            // atom. Keep file/network protocols disabled and bound read-ahead
            // to the already authorized input. Never pass a workspace path.
            let opts = [
                "-v", "error", "-protocol_whitelist", "cache,pipe",
                "-format_whitelist", "mov,matroska,webm,mp3,wav",
                "-read_ahead_limit", "67108864",
            ];
            let mut probe = opts.to_vec();
            probe.extend(["-of", "json", "-show_format", "-show_streams", "-count_packets"]);
            // The clip scopes the metadata too, not only frame extraction: ffprobe
            // reads just the window, so a 2-hour file read as 10 seconds costs 10;
            // `nb_read_packets` is what shows the window was honoured.
            // Without an end, the window is the remaining documented maximum; a
            // shorter file simply ends earlier.
            let intervals = (start.is_some() || end.is_some()).then(|| {
                let base = start.unwrap_or(0);
                let window = end.map(|e| e - base).unwrap_or(crate::tools::MAX_MEDIA_SECONDS - base);
                format!("{base}%+{window}")
            });
            if let Some(intervals) = intervals.as_deref() {
                probe.extend(["-read_intervals", intervals]);
            }
            probe.push("cache:pipe:0");
            let out = String::from_utf8(convert("ffprobe", &probe, &bytes)?)?;
            let has_video = serde_json::from_str::<Value>(&out)
                .ok()
                .and_then(|probe| {
                    Some(probe["streams"].as_array()?.iter().any(|stream| stream["codec_type"] == "video"))
                })
                .unwrap_or(false);
            if count != 0 && !has_video {
                return Err("no video stream to extract frames from; read audio with frames 0 (metadata only)".into());
            }
            let out = match (start, end) {
                (None, None) => out,
                (start, end) => format!(
                    "clip: seconds {}..={} applied to the probe{}\n{out}",
                    start.unwrap_or(0),
                    end.map(|e| e.to_string()).unwrap_or_else(|| "end".into()),
                    if count == 0 { " (no frames requested)" } else { " and to the extracted frames" }
                ),
            };
            if count != 0 {
                let n = count.to_string();
                let mut args = opts.to_vec();
                let base = start.unwrap_or(0);
                let seek = start.map(|s| s.to_string());
                let duration = end.map(|e| (e - base).to_string());
                if let Some(seek) = seek.as_deref() {
                    args.extend(["-ss", seek]);
                }
                if let Some(duration) = duration.as_deref() {
                    args.extend(["-t", duration]);
                }
                args.extend([
                    "-i", "cache:pipe:0", "-map", "0:v:0", "-frames:v", &n,
                    "-vf", "setpts=PTS-STARTPTS,select=gte(t\\,selected_n),scale=min(960\\,iw):-2",
                    "-vsync", "0", "-threads", "1", "-f", "image2pipe", "-vcodec", "png", "pipe:1",
                ]);
                let raw = convert_limited("ffmpeg", &args, &bytes, count as usize * (4 << 20))?;
                for png in split_frames(&raw, count as usize)? { attach(png.to_vec())?; }
            }
            out
        }
        _ => office(&bytes, ext, v)?,
    };
    Ok(Some((summary, images)))
}

#[cfg(test)]
mod tri35_tests {
    use super::cell;

    #[test]
    fn tri35_accepts_single_dollar_before_column_and_row() {
        assert_eq!(cell("$A$1").unwrap(), (1, 1));
        assert_eq!(cell("A$1").unwrap(), (1, 1));
        assert_eq!(cell("$A1").unwrap(), (1, 1));
        assert_eq!(cell("A1").unwrap(), (1, 1));
        assert_eq!(cell("$AB$12").unwrap(), (28, 12));
    }

    #[test]
    fn tri35_rejects_misplaced_or_repeated_dollar() {
        for bad in [
            "A1$2", "$$A1", "A$$1", "A$1$2", "$A$$1", "1$A", "A1$", "$", "A$",
        ] {
            assert!(cell(bad).is_err(), "expected {bad:?} to be rejected");
        }
    }
}

#[cfg(test)]
mod eco05_timeout {
    use super::*;

    // A helper that exits while a descendant keeps only stderr open must not hold
    // the conversion past its deadline: the whole group is killed and the drain ends.
    #[cfg(unix)]
    #[test]
    fn r_tl_p0_4_stderr_drain_ends_by_the_deadline() {
        let started = std::time::Instant::now();
        let error = convert_before(
            "sh",
            &["-c", "sleep 30 1>&2 & echo ready; exit 0"],
            b"",
            4 << 20,
            std::time::Duration::from_millis(400),
        )
        .err()
        .expect("a descendant held stderr past the deadline");
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "returned after {:?}", started.elapsed());
    }

    // The output of a successful conversion is returned intact.
    #[cfg(unix)]
    #[test]
    fn r_tl_p0_4_output_is_returned_intact() {
        let data = convert_before("cat", &[], b"payload", 4 << 20, CONVERT_TIMEOUT).expect("cat succeeds");
        assert_eq!(data, b"payload");
    }
}

#[cfg(test)]
mod batch45 {
    use super::*;
    use serde_json::json;
    fn read_parts(parts: &[(&str, &str)], ext: &str, v: Value) -> Result<String> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for &(name, s) in parts {
            z.start_file(name, zip::write::FileOptions::default())?;
            z.write_all(s.as_bytes())?;
        }
        office(&z.finish()?.into_inner(), ext, &v)
    }
    fn sheet(rows: &str, v: Value) -> Result<String> {
        read_parts(
            &[
                (
                    "xl/workbook.xml",
                    "<workbook><sheets><sheet name='S'/></sheets></workbook>",
                ),
                (
                    "xl/sharedStrings.xml",
                    "<sst><si><t>A</t></si><si><t>文</t><rPh><t>kana</t></rPh></si></sst>",
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    &format!("<worksheet><sheetData>{rows}</sheetData></worksheet>"),
                ),
            ],
            "xlsx",
            v,
        )
    }
    #[test]
    fn phonetic() {
        let s = sheet("<row><c t='s'><v>1</v></c></row>", json!({}));
        let s = s.unwrap();
        assert!(s.contains("文\n"), "{s:?}");
    }
    #[test]
    fn blank_shared() {
        let s = sheet("<row><c t='s'><v/></c></row>", json!({}));
        let s = s.unwrap();
        assert!(!s.contains("A1:"), "{s:?}");
    }
    #[test]
    fn index_space() {
        let s = sheet("<row><c t='s'><v> 0 </v></c></row>", json!({}));
        let s = s.unwrap();
        assert!(s.contains("A1: A"), "{s:?}");
    }
    #[test]
    fn blank_bool() {
        let s = sheet("<row><c t='b'/></row>", json!({}));
        let s = s.unwrap();
        assert!(!s.contains("A1:"), "{s:?}");
    }
    #[test]
    fn bool_text() {
        let s = sheet("<row><c t='b'><v>true</v></c></row>", json!({}));
        let s = s.unwrap();
        assert!(s.contains("TRUE"), "{s:?}");
    }
    #[test]
    fn invalid_bool() {
        let s = sheet("<row><c t='b'><v>maybe</v></c></row>", json!({}));
        assert!(s.is_err());
    }
    #[test]
    fn col_cursor() {
        let s = sheet("<row><c r='D1'/><c><v>2</v></c></row>", json!({}));
        let s = s.unwrap();
        assert!(s.contains("E1: 2"), "{s:?}");
    }
    #[test]
    fn row_cursor() {
        let s = sheet("<row r='8'/><row><c><v>2</v></c></row>", json!({}));
        let s = s.unwrap();
        assert!(s.contains("A9: 2"), "{s:?}");
    }
    #[test]
    fn cell_y() {
        let s = sheet("<row><c r='B6'/><c><v>3</v></c></row>", json!({}));
        let s = s.unwrap();
        assert!(s.contains("C6: 3"), "{s:?}");
    }
    #[test]
    fn row_limit() {
        let s = sheet("<row r='1048576'/><row><c><v>2</v></c></row>", json!({}));
        assert!(s.is_err());
    }
    #[test]
    fn col_limit() {
        let s = sheet("<row><c r='XFD1'/><c><v>2</v></c></row>", json!({}));
        assert!(s.is_err());
    }
    #[test]
    fn row_invalid() {
        let s = sheet("<row r='bad'><c><v>1</v></c></row>", json!({}));
        assert!(s.is_err());
    }
    #[test]
    fn formula_only() {
        let s = sheet(
            "<row><c><f>2+3</f><v>5</v></c></row>",
            json!({"content_layers":["formulas"]}),
        );
        let s = s.unwrap();
        assert!(s.contains("A1: =2+3"), "{s:?}");
    }
    #[test]
    fn empty_formula() {
        let s = sheet(
            "<row><c><f t='shared' si='0'/><v>5</v></c></row>",
            json!({"content_layers":["data","formulas"]}),
        );
        let s = s.unwrap();
        assert!(!s.contains("="), "{s:?}");
    }
    #[test]
    fn sheet_type() {
        let s = sheet("<row><c/></row>", json!({"sheet_index":-1}));
        assert!(s.is_err());
    }
    #[test]
    fn range_type() {
        let s = sheet("<row><c/></row>", json!({"visible_cells":12}));
        assert!(s.is_err());
    }
    #[test]
    fn nested_rows() {
        let s = sheet("<ext><row><c><v>fake</v></c></row></ext>", json!({}));
        let s = s.unwrap();
        assert!(!s.contains("fake"), "{s:?}");
    }
    #[test]
    fn nested_cells() {
        let s = sheet("<row><ext><c><v>fake</v></c></ext></row>", json!({}));
        let s = s.unwrap();
        assert!(!s.contains("fake"), "{s:?}");
    }
    #[test]
    fn breaks() {
        let s = read_parts(
            &[("word/document.xml", r"<p><t>A</t><br/><t>B</t></p>")],
            "docx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.contains("A\nB"), "{s:?}");
    }
    #[test]
    fn tabs() {
        let s = read_parts(
            &[("word/document.xml", r"<p><t>A</t><tab/><t>B</t></p>")],
            "docx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.contains("A\tB"), "{s:?}");
    }
    #[test]
    fn word_cr() {
        let s = read_parts(
            &[("word/document.xml", r"<p><t>A</t><cr/><t>B</t></p>")],
            "docx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.contains("A\nB"), "{s:?}");
    }
    #[test]
    fn escape_pipe() {
        let s = read_parts(
            &[(
                "word/document.xml",
                r"<tbl><tr><tc><p><t>A\|B</t></p></tc></tr></tbl>",
            )],
            "docx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.contains(r"A\\\|B"), "{s:?}");
    }
    #[test]
    fn odf_spaces() {
        let s = read_parts(&[("content.xml", r"<p>A<s c='3'/>B</p>")], "ods", json!({}));
        let s = s.unwrap();
        assert!(s.contains("A   B"), "{s:?}");
    }
    #[test]
    fn odf_covered() {
        let s = read_parts(
            &[(
                "content.xml",
                r"<table><table-row><table-cell><p>A</p></table-cell><covered-table-cell/><table-cell><p>B</p></table-cell></table-row></table>",
            )],
            "ods",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.contains("| A |  | B |"), "{s:?}");
    }
    #[test]
    fn odf_repeat() {
        let s = read_parts(
            &[(
                "content.xml",
                r"<table><table-row><table-cell number-columns-repeated='2'><p>A</p></table-cell></table-row></table>",
            )],
            "ods",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.contains("| A | A |"), "{s:?}");
    }
    #[test]
    fn odf_rows() {
        let s = read_parts(
            &[(
                "content.xml",
                r"<table><table-row number-rows-repeated='2'><table-cell><p>A</p></table-cell></table-row></table>",
            )],
            "ods",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.matches("| A |").count() == 2, "{s:?}");
    }
    #[test]
    fn dot() {
        let s = read_parts(
            &[
                (
                    "xl/workbook.xml",
                    "<workbook xmlns:r='rels'><sheets><sheet name='S' r:id='x'/></sheets></workbook>",
                ),
                (
                    "xl/_rels/workbook.xml.rels",
                    "<Relationships><Relationship Id='x' Target='./worksheets/sheet1.xml'/></Relationships>",
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    "<worksheet><sheetData><row><c><v>8</v></c></row></sheetData></worksheet>",
                ),
            ],
            "xlsx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.contains("A1: 8"), "{s:?}");
    }
    #[test]
    fn external() {
        let s = read_parts(
            &[
                (
                    "xl/workbook.xml",
                    "<workbook xmlns:r='rels'><sheets><sheet name='S' r:id='x'/></sheets></workbook>",
                ),
                (
                    "xl/_rels/workbook.xml.rels",
                    "<Relationships><Relationship Id='x' TargetMode='External' Target='worksheets/sheet1.xml'/></Relationships>",
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    "<worksheet><sheetData><row><c><v>8</v></c></row></sheetData></worksheet>",
                ),
            ],
            "xlsx",
            json!({}),
        );
        assert!(s.is_err());
    }
    #[test]
    fn missing() {
        let s = read_parts(
            &[
                (
                    "xl/workbook.xml",
                    "<workbook xmlns:r='rels'><sheets><sheet name='S' r:id='x'/></sheets></workbook>",
                ),
                (
                    "xl/_rels/workbook.xml.rels",
                    "<Relationships><Relationship Id='y' /></Relationships>",
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    "<worksheet><sheetData><row><c><v>8</v></c></row></sheetData></worksheet>",
                ),
            ],
            "xlsx",
            json!({}),
        );
        assert!(s.is_err());
    }
    #[test]
    fn order() {
        let s = read_parts(
            &[
                (
                    "ppt/presentation.xml",
                    "<presentation xmlns:r='rels'><sldIdLst><sldId id='250' r:id='b'/><sldId id='251' r:id='a'/></sldIdLst></presentation>",
                ),
                (
                    "ppt/_rels/presentation.xml.rels",
                    "<Relationships><Relationship Id='a' Target='slides/slide1.xml'/><Relationship Id='b' Target='slides/slide2.xml'/></Relationships>",
                ),
                ("ppt/slides/slide1.xml", "<p><t>A</t></p>"),
                ("ppt/slides/slide2.xml", "<p><t>B</t></p>"),
                (
                    "ppt/slides/_rels/slide1.xml.rels",
                    "<Relationships></Relationships>",
                ),
                (
                    "ppt/notesSlides/notesSlide1.xml",
                    "<notes><p><t>private</t></p></notes>",
                ),
                (
                    "ppt/notes/custom.xml",
                    "<notes><p><t>custom</t></p></notes>",
                ),
            ],
            "pptx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.starts_with("## Slide 1\nB"), "{s:?}");
    }
    #[test]
    fn orphan() {
        let s = read_parts(
            &[
                (
                    "ppt/presentation.xml",
                    "<presentation xmlns:r='rels'><sldIdLst><sldId id='250' r:id='a'/></sldIdLst></presentation>",
                ),
                (
                    "ppt/_rels/presentation.xml.rels",
                    "<Relationships><Relationship Id='a' Target='slides/slide1.xml'/><Relationship Id='b' Target='slides/slide2.xml'/></Relationships>",
                ),
                ("ppt/slides/slide1.xml", "<p><t>A</t></p>"),
                ("ppt/slides/slide2.xml", "<p><t>B</t></p>"),
                (
                    "ppt/slides/_rels/slide1.xml.rels",
                    "<Relationships></Relationships>",
                ),
                (
                    "ppt/notesSlides/notesSlide1.xml",
                    "<notes><p><t>private</t></p></notes>",
                ),
                (
                    "ppt/notes/custom.xml",
                    "<notes><p><t>custom</t></p></notes>",
                ),
            ],
            "pptx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(!s.contains("\nB"), "{s:?}");
    }
    #[test]
    fn notes_orphan() {
        let s = read_parts(
            &[
                (
                    "ppt/presentation.xml",
                    "<presentation xmlns:r='rels'><sldIdLst><sldId id='250' r:id='a'/></sldIdLst></presentation>",
                ),
                (
                    "ppt/_rels/presentation.xml.rels",
                    "<Relationships><Relationship Id='a' Target='slides/slide1.xml'/><Relationship Id='b' Target='slides/slide2.xml'/></Relationships>",
                ),
                ("ppt/slides/slide1.xml", "<p><t>A</t></p>"),
                ("ppt/slides/slide2.xml", "<p><t>B</t></p>"),
                (
                    "ppt/slides/_rels/slide1.xml.rels",
                    "<Relationships></Relationships>",
                ),
                (
                    "ppt/notesSlides/notesSlide1.xml",
                    "<notes><p><t>private</t></p></notes>",
                ),
                (
                    "ppt/notes/custom.xml",
                    "<notes><p><t>custom</t></p></notes>",
                ),
            ],
            "pptx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(!s.contains("private"), "{s:?}");
    }
    #[test]
    fn notes_heading() {
        let s = read_parts(
            &[
                (
                    "ppt/presentation.xml",
                    "<presentation xmlns:r='rels'><sldIdLst><sldId id='250' r:id='a'/></sldIdLst></presentation>",
                ),
                (
                    "ppt/_rels/presentation.xml.rels",
                    "<Relationships><Relationship Id='a' Target='slides/slide1.xml'/><Relationship Id='b' Target='slides/slide2.xml'/></Relationships>",
                ),
                ("ppt/slides/slide1.xml", "<p><t>A</t></p>"),
                ("ppt/slides/slide2.xml", "<p><t>B</t></p>"),
                (
                    "ppt/slides/_rels/slide1.xml.rels",
                    "<Relationships><Relationship Id='n' Type='rel/notesSlide' Target='../notesSlides/notesSlide1.xml'/></Relationships>",
                ),
                (
                    "ppt/notesSlides/notesSlide1.xml",
                    "<notes><p><t>private</t></p></notes>",
                ),
                (
                    "ppt/notes/custom.xml",
                    "<notes><p><t>custom</t></p></notes>",
                ),
            ],
            "pptx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.matches("Notes:").count() == 1, "{s:?}");
    }
    #[test]
    fn custom_notes() {
        let s = read_parts(
            &[
                (
                    "ppt/presentation.xml",
                    "<presentation xmlns:r='rels'><sldIdLst><sldId id='250' r:id='a'/></sldIdLst></presentation>",
                ),
                (
                    "ppt/_rels/presentation.xml.rels",
                    "<Relationships><Relationship Id='a' Target='slides/slide1.xml'/><Relationship Id='b' Target='slides/slide2.xml'/></Relationships>",
                ),
                ("ppt/slides/slide1.xml", "<p><t>A</t></p>"),
                ("ppt/slides/slide2.xml", "<p><t>B</t></p>"),
                (
                    "ppt/slides/_rels/slide1.xml.rels",
                    "<Relationships><Relationship Id='n' Type='rel/notesSlide' Target='../notes/custom.xml'/></Relationships>",
                ),
                (
                    "ppt/notesSlides/notesSlide1.xml",
                    "<notes><p><t>private</t></p></notes>",
                ),
                (
                    "ppt/notes/custom.xml",
                    "<notes><p><t>custom</t></p></notes>",
                ),
            ],
            "pptx",
            json!({}),
        );
        let s = s.unwrap();
        assert!(s.contains("custom"), "{s:?}");
    }
    #[test]
    fn broken_slide() {
        let s = read_parts(
            &[
                (
                    "ppt/presentation.xml",
                    "<presentation xmlns:r='rels'><sldIdLst><sldId id='250' r:id='z'/></sldIdLst></presentation>",
                ),
                (
                    "ppt/_rels/presentation.xml.rels",
                    "<Relationships><Relationship Id='a' Target='slides/slide1.xml'/><Relationship Id='b' Target='slides/slide2.xml'/></Relationships>",
                ),
                ("ppt/slides/slide1.xml", "<p><t>A</t></p>"),
                ("ppt/slides/slide2.xml", "<p><t>B</t></p>"),
                (
                    "ppt/slides/_rels/slide1.xml.rels",
                    "<Relationships></Relationships>",
                ),
                (
                    "ppt/notesSlides/notesSlide1.xml",
                    "<notes><p><t>private</t></p></notes>",
                ),
                (
                    "ppt/notes/custom.xml",
                    "<notes><p><t>custom</t></p></notes>",
                ),
            ],
            "pptx",
            json!({}),
        );
        assert!(s.is_err());
    }
}
#[cfg(test)]
mod batch45_media {
    use super::*;
    #[test]
    fn invalid_png_header() {
        let mut b = [0; 24];
        b[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        b[12..16].copy_from_slice(b"IDAT");
        b[19] = 1;
        b[23] = 1;
        assert_eq!(dimensions(&b), None);
    }
    #[test]
    fn jpeg_end() {
        let b = [
            255, 216, 255, 217, 0, 2, 255, 192, 0, 11, 8, 0, 6, 0, 9, 1, 1, 17, 0,
        ];
        assert_eq!(dimensions(&b), None);
    }
    #[test]
    fn webp_signature() {
        let mut b = [0; 30];
        b[..4].copy_from_slice(b"RIFF");
        b[8..16].copy_from_slice(b"WEBPVP8L");
        b[20] = 0x23;
        assert_eq!(dimensions(&b), None);
    }
}
#[cfg(test)]
#[test]
fn accept45_bounds() {
    assert!(parse("<p><s c='99999999'/></p>").is_err());
    let table=parse("<table><table-row number-rows-repeated='1048576'><table-cell number-columns-repeated='16384'><p>wide</p></table-cell></table-row></table>").unwrap();
    assert!(blocks(&table, &mut String::new(), true, false).is_err());
    for path in [
        "../../oops",
        "//remote",
        "http://example.invalid",
        "..\\other",
    ] {
        let rel = parse(&format!("<Relationship Target='{path}'/>")).unwrap();
        assert!(target("xl", rel.first("Relationship").unwrap()).is_err());
    }
    let mut png = *b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x02";
    assert_eq!(dimensions(&png), Some((1, 2)));
    png[15] = 0;
    assert_eq!(dimensions(&png), None);
}

#[cfg(test)]
#[test]
fn media_boundaries56() -> Result<()> {
    use serde_json::json;
    let root = std::env::temp_dir().join(format!("lyon56-media-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
    let _cleanup = Cleanup(root.clone());
    let tools = Tools::new(&root, false, false)?;
    for ext in ["xlsx", "pptx", "pdf", "mp4"] {
        let path = format!("bad.{ext}");
        std::fs::write(root.join(&path), b"broken media")?;
        assert!(read(&tools, "read_file", &json!({"path":path})).is_err());
    }
    for range in [json!(0),json!(-1),json!(1.5),json!("1")] {
        let err = read(&tools, "read_file", &json!({"path":"bad.pdf","start_page":range})).unwrap_err();
        assert!(err.to_string().contains("invalid PDF range"));
    }
    for frames in [json!(7),json!(-1),json!(1.5)] {
        let err = read(&tools,"read_file",&json!({"path":"bad.mp4","frames":frames})).unwrap_err();
        assert!(err.to_string().contains("frame"));
    }
    if std::env::var_os("LYON_TEST_MEDIA56").is_none() { return Ok(()); }
    for fast in [false,true] {
        let path = root.join("clip.mp4");
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y","-loglevel","error","-f","lavfi","-i","testsrc2=size=320x240:rate=8:duration=6","-c:v","mpeg4","-threads","1"]);
        if fast {cmd.args(["-movflags", "+faststart"]);}
        assert!(cmd.arg(&path).status()?.success());
        let bytes = std::fs::read(&path)?;
        let atom = |name| bytes.windows(4).position(|s|s==name).unwrap();
        assert_eq!(atom(b"moov" as &[u8]) < atom(b"mdat"), fast);
        let (summary,frames) = read(&tools,"read_file",&json!({"path":"clip.mp4","frames":6}))?.unwrap();
        assert!(summary.contains("mpeg4"));
        assert_eq!(frames.len(),6);
        for (i, image) in frames.iter().enumerate() {
            let raw = Command::new("ffmpeg").args(["-loglevel","error","-i"]).arg(&path)
                .args(["-ss",&i.to_string(),"-frames:v","1","-threads","1","-f","image2pipe","-vcodec","png","pipe:1"]).output()?;
            assert!(raw.status.success());
            assert_eq!(dimensions(&raw.stdout),Some((320,240)));
            assert!(image.strip_prefix("data:image/png;base64,").unwrap()==crate::context::base64(&raw.stdout),"frame {i}");
            assert!(split_frames(&raw.stdout,2).is_err());
            assert!(split_frames(&raw.stdout[..raw.stdout.len()-1],1).is_err());
            assert!(split_frames(&raw.stdout,0).is_err());
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn converter_duplex_limit_and_reopen57() {
    let payload = vec![7; 1024 * 1024];
    let script = "head -c 262144 /dev/zero; cat >/dev/null; printf end";
    for limit in [262147, 262146, 262147] {
        let result = convert_limited("sh", &["-c", script], &payload, limit);
        if limit == 262147 {
            let bytes = result.unwrap();
            assert_eq!(bytes.len(), limit);
            assert_eq!(&bytes[262144..], b"end");
        } else {
            assert!(result.unwrap_err().to_string().contains("exceeds limit"));
        }
    }
    assert!(convert_limited("sh", &["-c", "exit 3"], &[], 1).is_err());
}

/// ECO-02/ECO-03: XLSX readback fidelity and multimodal error recovery.
#[cfg(test)]
mod eco02_readback {
    use super::*;
    use serde_json::json;
    fn read_parts(parts: &[(&str, &str)], ext: &str, v: Value) -> Result<String> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for &(name, s) in parts {
            z.start_file(name, zip::write::FileOptions::default())?;
            z.write_all(s.as_bytes())?;
        }
        office(&z.finish()?.into_inner(), ext, &v)
    }
    fn sheet(rows: &str, v: Value) -> Result<String> {
        read_parts(
            &[
                (
                    "xl/workbook.xml",
                    "<workbook><sheets><sheet name='S'/></sheets></workbook>",
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    &format!("<worksheet><sheetData>{rows}</sheetData></worksheet>"),
                ),
            ],
            "xlsx",
            v,
        )
    }

    #[test]
    fn formula_readback_shows_expression_and_cached_value() {
        let s = sheet(
            "<row><c r='A1'><f>SUM(B1:B2)</f><v>7</v></c></row>",
            json!({"content_layers":["data","formulas"]}),
        )
        .unwrap();
        assert!(s.contains("A1: =SUM(B1:B2) → 7"), "{s:?}");
    }

    #[test]
    fn formula_readback_marks_uncached_cells_explicitly() {
        let s = sheet(
            "<row><c r='A1'><f>1+1</f></c></row>",
            json!({"content_layers":["data","formulas"]}),
        )
        .unwrap();
        assert!(s.contains("A1: =1+1 → [uncached A1]"), "{s:?}");
    }

    #[test]
    fn formula_only_layer_still_names_the_cell() {
        let s = sheet(
            "<row><c r='A1'><f>2*3</f><v>6</v></c></row>",
            json!({"content_layers":["formulas"]}),
        )
        .unwrap();
        assert!(s.contains("A1: =2*3") && !s.contains("6"), "{s:?}");
    }

    #[test]
    fn readback_names_the_real_renderer() {
        let s = sheet("<row><c r='A1'><v>1</v></c></row>", json!({})).unwrap();
        assert!(s.contains("Renderer: native_xml"), "{s:?}");
        assert!(!s.to_lowercase().contains("word"), "{s:?}");
    }

    #[test]
    fn style_and_header_metadata_survive_readback() {
        let styles = "<styleSheet><numFmts><numFmt numFmtId='164' formatCode='#,##0.00'/></numFmts><fonts><font><b/></font></fonts></styleSheet>";
        let rows = "<row r='1'><c r='A1' s='1' t='s'><v>0</v></c><c r='B1' s='1' t='s'><v>1</v></c></row><row r='2'><c r='A2'><v>1</v></c></row>";
        let strings = "<sst><si><t>Name</t></si><si><t>Units</t></si></sst>";
        let s = read_parts(
            &[
                (
                    "xl/workbook.xml",
                    "<workbook><sheets><sheet name='S'/></sheets></workbook>",
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    &format!("<worksheet><sheetData>{rows}</sheetData></worksheet>"),
                ),
                ("xl/sharedStrings.xml", strings),
                ("xl/styles.xml", styles),
            ],
            "xlsx",
            json!({}),
        )
        .unwrap();
        assert!(s.contains("styled: 1 number formats, 1 bold fonts"), "{s:?}");
        assert!(s.contains("Header row: 1"), "{s:?}");
        assert!(s.contains("A1: Name") && s.contains("B1: Units"), "{s:?}");
    }

    #[test]
    fn plain_inline_strings_are_data_not_headers() {
        let s = read_parts(
            &[
                (
                    "xl/workbook.xml",
                    "<workbook><sheets><sheet name='S'/></sheets></workbook>",
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    "<worksheet><sheetData><row r='1'><c r='A1' t='inlineStr'><is><t>a</t></is></c><c r='B1' t='inlineStr'><is><t>b</t></is></c></row></sheetData></worksheet>",
                ),
            ],
            "xlsx",
            json!({}),
        )
        .unwrap();
        assert!(!s.contains("Header row"), "{s:?}");
    }

    #[test]
    fn corrupt_or_truncated_archive_is_named_as_damaged() {
        let err = office(b"not a zip at all", "xlsx", &json!({})).unwrap_err();
        assert!(
            err.to_string().contains("corrupt or truncated xlsx archive"),
            "{err}"
        );
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        z.start_file("xl/workbook.xml", zip::write::FileOptions::default())
            .unwrap();
        z.write_all(b"<workbook/>").unwrap();
        let whole = z.finish().unwrap().into_inner();
        let cut = office(&whole[..whole.len() / 2], "xlsx", &json!({})).unwrap_err();
        assert!(
            cut.to_string().contains("corrupt or truncated xlsx archive"),
            "{cut}"
        );
    }

    #[test]
    fn missing_part_is_a_clean_error_not_a_panic() {
        let err = read_parts(&[("unrelated/other.xml", "<x/>")], "xlsx", json!({})).unwrap_err();
        assert!(!err.to_string().is_empty());
        let err = read_parts(&[("other/thing.xml", "<x/>")], "docx", json!({})).unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn unsupported_binary_is_refused_with_the_capability_list() {
        let root = std::env::temp_dir().join(format!("lyon-eco02-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(root.clone());
        let tools = Tools::new(&root, false, false).unwrap();
        std::fs::write(root.join("mystery.zzz"), [0u8, 159, 146, 150]).unwrap();
        let err = read(&tools, "read_file", &json!({"path": "mystery.zzz"})).unwrap_err();
        let err = err.to_string();
        assert!(err.contains("unsupported format 'zzz'"), "{err}");
        assert!(err.contains("supported: xlsx, docx, pptx"), "{err}");
        assert!(err.contains("webm, png"), "{err}");
        std::fs::write(root.join("notes.log"), b"plain text\n").unwrap();
        assert!(
            read(&tools, "read_file", &json!({"path": "notes.log"}))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn clip_bounds_validate_non_negative_ordered_and_bounded() {
        assert_eq!(
            clip_bounds(&json!({})).unwrap(),
            (None, None),
            "absence of bounds means read the head"
        );
        assert_eq!(
            clip_bounds(&json!({"start_seconds": 2})).unwrap(),
            (Some(2), None)
        );
        assert_eq!(
            clip_bounds(&json!({"start_seconds": 2, "end_seconds": 5})).unwrap(),
            (Some(2), Some(5))
        );
        for bad in [
            json!({"start_seconds": -1}),
            json!({"end_seconds": -1}),
            json!({"start_seconds": 1.5}),
            json!({"start_seconds": "2"}),
            json!({"start_seconds": 5, "end_seconds": 2}),
        ] {
            assert!(clip_bounds(&bad).is_err(), "expected {bad} rejected");
        }
        let over = crate::tools::MAX_MEDIA_SECONDS + 1;
        assert!(clip_bounds(&json!({"start_seconds": over})).is_err());
        assert!(clip_bounds(&json!({"end_seconds": over})).is_err());
        assert!(clip_bounds(&json!({"start_seconds": 0, "end_seconds": 0})).is_ok());
    }

    fn merge(target: &mut Value, extra: &Value) {
        if let (Some(t), Some(e)) = (target.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                t.insert(k.clone(), v.clone());
            }
        }
    }

    #[test]
    fn clip_bounds_reject_bad_types_through_validate() {
        let root = std::env::temp_dir().join(format!("lyon-eco02b-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let tools = Tools::new(&root, false, false).unwrap();
        std::fs::write(root.join("a.mp3"), b"").unwrap();
        for bad in [
            json!({"start_seconds": -3}),
            json!({"end_seconds": "x"}),
            json!({"start_seconds": 1.2}),
        ] {
            let mut args = json!({"path": "a.mp3"});
            merge(&mut args, &bad);
            let err = tools.media_call("read_file", &args).unwrap_err().to_string();
            assert!(
                err.contains("integer from 0 to") || err.contains("clip bounds"),
                "unexpected error: {err}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_ffmpeg_is_an_install_error() {
        let err =
            convert_spawn_error("ffmpeg", std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(
            err.to_string(),
            "ffmpeg is not installed; media conversion is unavailable"
        );
        let denied = convert_spawn_error(
            "ffprobe",
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        );
        assert_eq!(denied.to_string(), "ffprobe is not executable");
        assert!(convert_limited("sh", &["-c", "exit 3"], &[], 1).is_err());
    }

    #[test]
    fn truncated_media_is_a_clean_error() {
        // A truncated PDF is refused (not garbled) whether or not a converter runs.
        let root = std::env::temp_dir().join(format!("lyon-eco02c-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let tools = Tools::new(&root, false, false).unwrap();
        std::fs::write(root.join("cut.pdf"), b"%PDF-1.4\n%%EOF\") as _").unwrap();
        let result = read(&tools, "read_file", &json!({"path": "cut.pdf"}));
        match result {
            Ok(Some((summary, _))) => panic!("a damaged PDF must not read back: {summary}"),
            Ok(None) => panic!("a PDF read must not fall through to text"),
            Err(error) => assert!(!error.to_string().is_empty()),
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// ECO-05 (Astra F6): the clip window scopes audio/metadata reads too, a frame request on
/// audio is refused explicitly, and unknown-extension files are read as text only when
/// the bytes are genuinely UTF-8.
#[cfg(test)]
mod eco05_clip {
    use super::*;
    use serde_json::json;

    #[test]
    fn eco05_text_detection_is_strict_utf8_without_nul() {
        assert!(is_text_head(b"plain text\n", false));
        assert!(is_text_head("caf\u{e9} \u{fffd} replacement is text\n".as_bytes(), false), "a legitimate U+FFFD is text");
        let long = "\u{4e2d}".repeat(1400);
        let head = &long.as_bytes()[..4096];
        assert!(is_text_head(head, true), "a multi-byte character cut by the head boundary is not a fault");
        assert!(!is_text_head(head, false), "incomplete UTF-8 at the real end of the file is not text");
        assert!(!is_text_head(b"text\0with nul", false), "NUL is binary");
        assert!(!is_text_head(b"caf\xe9 latin-1", false), "invalid UTF-8 is not text");
        assert!(!is_text_head(b"\x89PNG\r\n\x1a\n", false), "a binary header is not text");
        assert!(!is_text_head(&[0xC3, 0x28], false), "an invalid two-byte sequence is not text");
        assert!(!is_text_head(&[b'a', 0xE4, 0xB8], false), "a truncated sequence at EOF is not text");
        assert!(is_text_head(b"", false), "an empty file is text");
    }

    #[tokio::test]
    async fn eco05_unknown_extension_reads_only_real_utf8_as_text() -> Result<()> {
        let root = std::env::temp_dir().join(format!("lyon-eco05-text-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let tools = Tools::new(&root, false, false)?;
        std::fs::write(root.join("notes.dat"), "caf\u{e9} \u{fffd} r\u{e9}sum\u{e9}\nline two\n".as_bytes())?;
        // Through the tool call itself: a genuine UTF-8 file of an unknown extension
        // falls back to the numbered-lines reader; the bytes come through intact.
        let text = tools.call("read_file", &json!({"path": "notes.dat"}).to_string()).await?;
        assert!(text.contains("caf\u{e9} \u{fffd} r\u{e9}sum\u{e9}") && text.contains("line two"), "{text}");
        std::fs::write(root.join("latin1.dat"), b"caf\xe9 latin-1\n")?;
        let error = read(&tools, "read_file", &json!({"path": "latin1.dat"})).unwrap_err().to_string();
        assert!(error.contains("unsupported format") && error.contains("UTF-8 text"), "{error}");
        std::fs::write(root.join("binary.dat"), b"PK\x03\x04\x00\x00not a zip")?;
        assert!(read(&tools, "read_file", &json!({"path": "binary.dat"})).is_err());
        Ok(())
    }

    #[test]
    fn eco05_clip_scopes_metadata_reads_and_frames_on_audio_are_refused() -> Result<()> {
        if std::env::var_os("LYON_TEST_MEDIA56").is_none() {
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!("lyon-eco05-clip-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let tools = Tools::new(&root, false, false)?;
        let video = root.join("clip.mp4");
        assert!(
            Command::new("ffmpeg")
                .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=160x120:rate=4:duration=6", "-c:v", "mpeg4", "-threads", "1"])
                .arg(&video)
                .status()?
                .success()
        );
        let audio = root.join("tone.wav");
        assert!(
            Command::new("ffmpeg")
                .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=6", "-ac", "1", "-ar", "8000"])
                .arg(&audio)
                .status()?
                .success()
        );
        // The probe JSON follows the optional one-line clip note. The container
        // duration comes from the header, so the window is proven by the packets
        // actually read: the test file is 4 frames a second.
        let read_packets = |summary: &str| -> u64 {
            let start = summary.find('{').expect("probe JSON");
            let probe: Value = serde_json::from_str(&summary[start..]).unwrap_or(Value::Null);
            probe["streams"][0]["nb_read_packets"].as_str().and_then(|n| n.parse().ok()).unwrap_or(0)
        };
        // Without a clip the probe covers the whole file.
        let (whole, frames) = read(&tools, "read_file", &json!({"path": "clip.mp4", "frames": 0}))?.unwrap();
        assert!(frames.is_empty());
        assert!(read_packets(&whole) >= 20, "the whole file is read without a clip: {whole}");
        assert!(!whole.contains("clip:"), "{whole}");
        // A metadata-only read honours the window: the probe reports ~2 seconds, and the
        // summary says so, instead of silently describing all six.
        let (windowed, _) = read(&tools, "read_file", &json!({"path": "clip.mp4", "frames": 0, "start_seconds": 4, "end_seconds": 6}))?.unwrap();
        assert!(windowed.contains("clip: seconds 4..=6 applied to the probe (no frames requested)"), "{windowed}");
        assert!((6..=10).contains(&read_packets(&windowed)), "the probe reads only the window: {windowed}");
        let (open_ended, _) = read(&tools, "read_file", &json!({"path": "clip.mp4", "frames": 0, "start_seconds": 4}))?.unwrap();
        assert!(open_ended.contains("clip: seconds 4..=end"), "{open_ended}");
        // Frame extraction with a window still reports the window and the frames.
        let (frames_summary, images) = read(&tools, "read_file", &json!({"path": "clip.mp4", "frames": 2, "start_seconds": 4, "end_seconds": 6}))?.unwrap();
        assert_eq!(images.len(), 2);
        assert!(frames_summary.contains("applied to the probe and to the extracted frames"), "{frames_summary}");
        // Audio: a metadata-only read works with the same clip contract; asking for
        // frames is refused by name instead of failing inside the converter.
        let (whole_tone, _) = read(&tools, "read_file", &json!({"path": "tone.wav", "frames": 0}))?.unwrap();
        let (tone, _) = read(&tools, "read_file", &json!({"path": "tone.wav", "frames": 0, "start_seconds": 1, "end_seconds": 3}))?.unwrap();
        assert!(tone.contains("clip: seconds 1..=3 applied to the probe (no frames requested)"), "{tone}");
        let (whole, window) = (read_packets(&whole_tone), read_packets(&tone));
        assert!(window > 0 && window * 2 < whole, "the audio probe reads a third of the file: {window} of {whole}");
        let error = read(&tools, "read_file", &json!({"path": "tone.wav", "frames": 1})).unwrap_err().to_string();
        assert!(error.contains("no video stream"), "{error}");
        Ok(())
    }
}
