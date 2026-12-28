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
    *out += &format!("Sheets: {}\n", sheets.len());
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
                let value = c.first("v").map(Node::content).unwrap_or_default();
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
                if layer(v, "formulas") && !layer(v, "data") {
                    value.clear()
                }
                if let Some(f) = c.first("f")
                    && !f.content().trim().is_empty()
                    && layer(v, "formulas")
                {
                    if !value.is_empty() {
                        value.push(' ')
                    }
                    value.push('=');
                    value += &f.content();
                }
                if !value.is_empty() {
                    *out += &format!("{}{y}: {value}\n", col(x));
                }
                if out.len() > 1024 * 1024 {
                    return Err("use a smaller visible_cells range".into());
                }
            }
        }
    }
    Ok(())
}
fn office(bytes: &[u8], ext: &str, v: &Value) -> Result<String> {
    let mut p = Parts {
        zip: ZipArchive::new(Cursor::new(bytes))?,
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
fn convert_limited(program: &str, args: &[&str], bytes: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    // A codec can leave helpers holding both pipe ends after its own exit.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.args(args)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    // The converter's stderr is drained on its own thread so a chatty codec never
    // blocks on a full pipe; only a bounded head is kept and only a known phrase of
    // it is ever reported, since the raw text can echo file names and request bodies.
    let err = child.stderr.take().unwrap();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let _ = input.write_all(bytes);
        });
        let reader = scope.spawn(move || {
            let mut buf = Vec::new();
            output.take(limit as u64 + 1).read_to_end(&mut buf).map(|_| buf)
        });
        scope.spawn(move || {
            let _ = err_tx.send(stderr_head(err));
        });
        let start = std::time::Instant::now();
        loop {
            // Keep the leader unreaped (and its group id reserved) while
            // either pipe can still be held by a descendant.
            if reader.is_finished() && writer.is_finished()
                && let Some(status) = child.try_wait()?
            {
                if !status.success() {
                    let reason = err_rx.recv().ok().flatten().as_deref().and_then(safe_media_reason);
                    return Err(match reason {
                        Some(reason) => format!("{program} failed: {reason}").into(),
                        None => format!("{program} failed").into(),
                    });
                }
                break;
            }
            if start.elapsed().as_secs() >= 20 {
                #[cfg(unix)]
                if let Ok(pid) = i32::try_from(child.id()) {
                    // SAFETY: this is our own process group, leader not yet reaped.
                    unsafe { libc::kill(-pid, libc::SIGKILL); }
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err("media conversion timed out".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let data = reader.join().map_err(|_| "media reader failed")??;
        if data.len() > limit {
            return Err("media output exceeds limit".into());
        }
        Ok(data)
    })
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
            probe.extend(["-of", "json", "-show_format", "-show_streams", "cache:pipe:0"]);
            let out = String::from_utf8(convert("ffprobe", &probe, &bytes)?)?;
            if count != 0 {
                let n = count.to_string();
                let mut args = opts.to_vec();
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
