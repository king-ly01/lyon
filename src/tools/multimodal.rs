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
            node.attrs.push((local(key.trim()).into(), decode(value)?));
            attrs = rest;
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
                "s" => out.push(' '),
                _ => out += &c.content(),
            }
        }
        out
    }
    fn runs(&self) -> String {
        self.all("t").iter().map(|t| t.content()).collect()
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
fn table(node: &Node, odf: bool, out: &mut String) {
    let (tr, tc, para) = if odf {
        ("table-row", "table-cell", "p")
    } else {
        ("tr", "tc", "p")
    };
    for (i, row) in node.all(tr).into_iter().enumerate() {
        let cells = row.all(tc);
        if cells.is_empty() {
            continue;
        }
        out.push('|');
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
            *out += &format!(" {} |", value.replace('|', "\\|").replace('\n', " "));
        }
        out.push('\n');
        if i == 0 {
            *out += &("| --- ".repeat(cells.len()) + "|\n");
        }
    }
}
fn blocks(node: &Node, out: &mut String, odf: bool, bullet: bool) {
    match node.tag.as_str() {
        "tbl" | "table" => {
            if !node.attr("name").is_empty() {
                *out += &format!("## {}\n", node.attr("name"))
            }
            table(node, odf, out);
            return;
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
                return;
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
            return;
        }
        _ => (),
    }
    for c in &node.children {
        blocks(c, out, odf, bullet || node.tag == "list-item")
    }
}
fn cell(s: &str) -> Result<(usize, usize)> {
    let s = s.replace('$', "").to_ascii_uppercase();
    let i = s
        .find(|c: char| c.is_ascii_digit())
        .ok_or("bad A1 coordinate")?;
    let (a, b) = s.split_at(i);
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
fn xlsx(p: &mut Parts, v: &Value, out: &mut String) -> Result<()> {
    let book = p.xml("xl/workbook.xml")?;
    let rels = p.optional("xl/_rels/workbook.xml.rels")?;
    let strings = p
        .optional("xl/sharedStrings.xml")?
        .all("si")
        .iter()
        .map(|n| n.runs())
        .collect::<Vec<_>>();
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
    if index.is_some_and(|n| n == 0 || n > sheets.len() as u64) {
        return Err("sheet_index out of range".into());
    }
    *out += &format!("Sheets: {}\n", sheets.len());
    for (i, sheet) in sheets.iter().enumerate() {
        let n = i + 1;
        *out += &format!("Sheet {n}: {}\n", sheet.attr("name"));
        if index.is_some_and(|id| id != n as u64) {
            continue;
        }
        let path = rels
            .all("Relationship")
            .into_iter()
            .find(|r| r.attr("Id") == sheet.attr("id"))
            .map(|r| {
                let t = r.attr("Target");
                if t.starts_with('/') {
                    t[1..].to_owned()
                } else {
                    format!("xl/{t}")
                }
            })
            .unwrap_or_else(|| format!("xl/worksheets/sheet{n}.xml"));
        let data = p.xml(&path)?;
        for (r, row) in data.all("row").iter().enumerate() {
            for (j, c) in row.all("c").iter().enumerate() {
                let address = c.attr("r");
                let (x, y) = if address.is_empty() {
                    (j + 1, row.attr("r").parse().unwrap_or(r + 1))
                } else {
                    cell(address)?
                };
                if x < lo.0 || x > hi.0 || y < lo.1 || y > hi.1 {
                    continue;
                }
                let value = c.first("v").map(Node::content).unwrap_or_default();
                let mut value = match c.attr("t") {
                    "inlineStr" => c.runs(),
                    "s" => strings
                        .get(value.parse::<usize>()?)
                        .ok_or("bad shared string index")?
                        .clone(),
                    "b" => {
                        if value == "1" {
                            "TRUE".into()
                        } else {
                            "FALSE".into()
                        }
                    }
                    _ => value,
                };
                if let Some(f) = c.first("f")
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
        "docx" => blocks(&p.xml("word/document.xml")?, &mut out, false, false),
        "xlsx" => xlsx(&mut p, v, &mut out)?,
        "pptx" => {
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
            for id in ids {
                out += &format!("## Slide {id}\n");
                blocks(
                    &p.xml(&format!("ppt/slides/slide{id}.xml"))?,
                    &mut out,
                    false,
                    false,
                );
                let rels = p.optional(&format!("ppt/slides/_rels/slide{id}.xml.rels"))?;
                let notes = rels
                    .all("Relationship")
                    .into_iter()
                    .find(|r| r.attr("Type").ends_with("/notesSlide"))
                    .and_then(|r| r.attr("Target").rsplit('/').next())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("notesSlide{id}.xml"));
                let notes = p.optional(&format!("ppt/notesSlides/{notes}"))?;
                if !notes.children.is_empty() {
                    out += "Notes:\n";
                    blocks(&notes, &mut out, false, false)
                }
            }
        }
        _ => blocks(&p.xml("content.xml")?, &mut out, true, false),
    }
    Ok(out)
}
// Feed the already-authorized bytes via stdin, never reopen a path by name.
fn convert(program: &str, args: &[&str], bytes: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let _ = input.write_all(bytes);
        });
        let reader = scope.spawn(move || {
            let mut buf = Vec::new();
            output.take(4194305).read_to_end(&mut buf).map(|_| buf)
        });
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(format!("{program} failed").into());
                }
                break;
            }
            if start.elapsed().as_secs() >= 20 {
                let _ = child.kill();
                let _ = child.wait();
                return Err("media conversion timed out".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let data = reader.join().map_err(|_| "media reader failed")??;
        if data.len() > 4194304 {
            return Err("media output exceeds 4 MiB".into());
        }
        Ok(data)
    })
}
pub(crate) fn dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let le = |s: &[u8]| u16::from_le_bytes([s[0], s[1]]) as u32;
    let be = |s: &[u8]| u16::from_be_bytes([s[0], s[1]]) as u32;
    if b.starts_with(b"\x89PNG") && b.len() >= 24 {
        return Some((
            u32::from_be_bytes(b[16..20].try_into().ok()?),
            u32::from_be_bytes(b[20..24].try_into().ok()?),
        ));
    }
    if b.starts_with(b"GIF") && b.len() >= 10 {
        return Some((le(&b[6..]), le(&b[8..])));
    }
    if b.starts_with(b"RIFF") && b.len() >= 30 {
        match &b[12..16] {
            b"VP8X" => {
                return Some((
                    1 + le(&b[24..]) + ((b[26] as u32) << 16),
                    1 + le(&b[27..]) + ((b[29] as u32) << 16),
                ));
            }
            b"VP8L" => {
                return Some((
                    1 + (le(&b[21..]) & 16383),
                    1 + ((le(&b[22..]) >> 6) | ((b[24] as u32 & 15) << 10)),
                ));
            }
            b"VP8 " => return Some((le(&b[26..]) & 16383, le(&b[28..]) & 16383)),
            _ => (),
        }
    }
    if b.starts_with(&[255, 216]) {
        let mut d = &b[2..];
        while d.len() >= 9 && d[0] == 255 {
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
            let opts = [
                "-v",
                "error",
                "-protocol_whitelist",
                "pipe",
                "-format_whitelist",
                "mov,matroska,webm,mp3,wav",
            ];
            let mut probe = opts.to_vec();
            probe.extend(["-of", "json", "-show_format", "-show_streams", "pipe:0"]);
            let out = String::from_utf8(convert("ffprobe", &probe, &bytes)?)?;
            let count = v["frames"]
                .as_u64()
                .unwrap_or(u64::from(layer(v, "frames") || v["frames"] == true));
            if count > 6 {
                return Err("up to six frames".into());
            }
            for i in 0..count {
                let t = i.to_string();
                let mut frame = opts.to_vec();
                frame.extend([
                    "-i",
                    "pipe:0",
                    "-ss",
                    &t,
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale=min(960\\,iw):-2",
                    "-f",
                    "image2pipe",
                    "-vcodec",
                    "png",
                    "pipe:1",
                ]);
                attach(convert("ffmpeg", &frame, &bytes)?)?;
            }
            out
        }
        _ => office(&bytes, ext, v)?,
    };
    Ok(Some((summary, images)))
}
