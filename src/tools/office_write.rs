use crate::Result;
use serde_json::Value;
use std::io::{Cursor, Write};
use zip::{CompressionMethod, ZipWriter, write::FileOptions};

const NS: &str = "http://schemas.openxmlformats.org";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const WORD: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const SS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const PPT: &str = r#"xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;
const GROUP: &str =
    r#"<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>"#;

struct Package {
    zip: ZipWriter<Cursor<Vec<u8>>>,
    types: String,
    size: usize,
}
impl Package {
    fn xml(&mut self, path: &str, xml: &str) -> Result<()> {
        self.zip.start_file(
            path,
            FileOptions::default().compression_method(CompressionMethod::Stored),
        )?;
        self.zip
            .write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#)?;
        self.zip.write_all(xml.as_bytes())?;
        self.size += xml.len();
        if self.size > super::WRITE_LIMIT {
            return Err("office package exceeds write limit".into());
        }
        Ok(())
    }
    fn part(&mut self, path: &str, kind: &str, xml: &str) -> Result<()> {
        self.types += &format!(
            r#"<Override PartName="/{path}" ContentType="application/vnd.openxmlformats-officedocument.{kind}+xml"/>"#
        );
        self.xml(path, xml)
    }
    fn rels(&mut self, path: &str, rels: &[(&str, String)]) -> Result<()> {
        let (dir, name) = path
            .rsplit_once('/')
            .map_or((String::new(), path), |(d, n)| (format!("{d}/"), n));
        let mut s = format!(r#"<Relationships xmlns="{NS}/package/2006/relationships">"#);
        for (i, (kind, target)) in rels.iter().enumerate() {
            s += &format!(
                r#"<Relationship Id="rId{}" Type="{REL}/{kind}" Target="{target}"/>"#,
                i + 1
            )
        }
        self.xml(
            &format!("{dir}_rels/{name}.rels"),
            &(s + "</Relationships>"),
        )
    }
}
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => esc(s),
        Value::Null => String::new(),
        _ => esc(&v.to_string()),
    }
}
fn array(v: &Value) -> Result<&[Value]> {
    Ok(v.as_array()
        .filter(|a| !a.is_empty())
        .ok_or("expected a nonempty array")?)
}
fn table(v: &Value) -> Result<Vec<&[Value]>> {
    let mut rows = vec![array(&v["headers"])?];
    for row in v["rows"].as_array().ok_or("table requires rows")? {
        let r = array(row)?;
        if r.len() != rows[0].len() {
            return Err("inconsistent column count".into());
        }
        rows.push(r);
    }
    Ok(rows)
}
pub(super) fn create(v: &Value) -> Result<Vec<u8>> {
    let format = v["format"].as_str().ok_or("missing format")?;
    if !v["path"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .ends_with(&format!(".{format}"))
    {
        return Err("format does not match extension".into());
    }
    fn valid(v: &Value) -> bool {
        match v {Value::String(s)=>!s.contains(|c:char| matches!(c,'\u{0}'..='\u{8}'|'\u{b}'|'\u{c}'|'\u{e}'..='\u{1f}'|'\u{fffe}'|'\u{ffff}')), Value::Array(a)=>a.iter().all(valid),Value::Object(o)=>o.values().all(valid),_=>true}
    }
    if !valid(v) || v.to_string().len() > super::WRITE_LIMIT {
        return Err("invalid or oversized Office content".into());
    }
    let mut p = Package {
        size: 0,
        zip: ZipWriter::new(Cursor::new(vec![])),
        types: format!(
            r#"<Types xmlns="{NS}/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/>"#
        ),
    };
    let main = match format {
        "docx" => word(&mut p, v)?,
        "xlsx" => excel(&mut p, v)?,
        "pptx" => slides(&mut p, v)?,
        _ => return Err("unsupported office format".into()),
    };
    p.rels("", &[("officeDocument", main.into())])?;
    let types = std::mem::take(&mut p.types) + "</Types>";
    p.xml("[Content_Types].xml", &types)?;
    Ok(p.zip.finish()?.into_inner())
}
fn para(s: &str, props: &str) -> String {
    let body = s
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|t| format!(r#"<w:t xml:space="preserve">{t}</w:t>"#))
        .collect::<Vec<_>>()
        .join("<w:br/>");
    format!("<w:p><w:pPr>{props}</w:pPr><w:r>{body}</w:r></w:p>")
}
fn word(p: &mut Package, v: &Value) -> Result<&'static str> {
    let main = "word/document.xml";
    p.rels(
        main,
        &[
            ("styles", "styles.xml".into()),
            ("numbering", "numbering.xml".into()),
        ],
    )?;
    let mut styles = format!(r#"<w:styles xmlns:w="{WORD}">"#);
    for i in 1..=3 {
        styles += &format!(
            r#"<w:style w:type="paragraph" w:styleId="Heading{i}"><w:name w:val="heading {i}"/><w:pPr><w:keepNext/><w:spacing w:before="220" w:after="100"/><w:outlineLvl w:val="{}"/></w:pPr><w:rPr><w:b/><w:color w:val="204870"/><w:sz w:val="{}"/></w:rPr></w:style>"#,
            i - 1,
            40 - 4 * i
        )
    }
    p.part(
        "word/styles.xml",
        "wordprocessingml.styles",
        &(styles + "</w:styles>"),
    )?;
    p.part("word/numbering.xml","wordprocessingml.numbering",&format!(r#"<w:numbering xmlns:w="{WORD}"><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="bullet"/><w:lvlText w:val="•"/><w:pPr><w:ind w:left="720" w:hanging="360"/></w:pPr></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#))?;
    let mut s = format!(r#"<w:document xmlns:w="{WORD}"><w:body>"#);
    if !v["title"].is_null() {
        s += &para(&text(&v["title"]), r#"<w:pStyle w:val="Heading1"/>"#)
    }
    for section in array(&v["sections"])? {
        let kind = section["type"]
            .as_str()
            .or_else(|| {
                ["heading", "paragraph", "bullets", "table", "callout"]
                    .into_iter()
                    .find(|k| section.get(k).is_some())
            })
            .ok_or("unknown section")?;
        let value = section.get(kind).unwrap_or(&section["text"]);
        match kind {
            "heading" => {
                let n = section
                    .get("level")
                    .filter(|v| !v.is_null())
                    .map_or(Some(1), Value::as_u64)
                    .filter(|n| (1..=3).contains(n))
                    .ok_or("heading level must be 1-3")?;
                s += &para(&text(value), &format!(r#"<w:pStyle w:val="Heading{n}"/>"#))
            }
            "paragraph" => s += &para(&text(value), ""),
            "callout" => {
                s += &para(
                    &text(value),
                    r#"<w:shd w:val="clear" w:fill="E4F3FF"/><w:ind w:left="200"/>"#,
                )
            }
            "bullets" => {
                for item in array(section.get("items").unwrap_or(value))? {
                    s += &para(
                        &text(item),
                        r#"<w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr>"#,
                    )
                }
            }
            "table" => {
                let rows = table(section.get("table").unwrap_or(section))?;
                s += r#"<w:tbl><w:tblPr><w:tblW w:w="0" w:type="auto"/></w:tblPr><w:tblGrid>"#;
                s += &"<w:gridCol/>".repeat(rows[0].len());
                s += "</w:tblGrid>";
                for (i, row) in rows.iter().enumerate() {
                    s += "<w:tr>";
                    for cell in *row {
                        s += "<w:tc>";
                        if i == 0 {
                            s += r#"<w:tcPr><w:shd w:val="clear" w:fill="D0E4F7"/></w:tcPr>"#
                        }
                        s += &para(&text(cell), "");
                        s += "</w:tc>"
                    }
                    s += "</w:tr>"
                }
                s += "</w:tbl>"
            }
            _ => return Err("unsupported section type".into()),
        }
    }
    p.part(
        main,
        "wordprocessingml.document.main",
        &(s + "</w:body></w:document>"),
    )?;
    Ok(main)
}
pub(super) fn col(mut n: usize) -> String {
    let mut s = String::new();
    while n > 0 {
        n -= 1;
        s.insert(0, (b'A' + (n % 26) as u8) as char);
        n /= 26;
    }
    s
}
fn excel(p: &mut Package, v: &Value) -> Result<&'static str> {
    let main = "xl/workbook.xml";
    let mut names = std::collections::HashSet::new();
    let mut rels = vec![];
    let mut book = format!(r#"<workbook xmlns="{SS}" xmlns:r="{REL}"><sheets>"#);
    for (i, sheet) in array(&v["sheets"])?.iter().enumerate() {
        let id = i + 1;
        let name = sheet["name"].as_str().ok_or("sheet needs name")?;
        if name.trim().is_empty()
            || name.encode_utf16().count() > 31
            || name.contains(['[', ']', ':', '*', '?', '/', '\\'])
            || name.starts_with('\'')
            || name.ends_with('\'')
            || !names.insert(name.to_lowercase())
        {
            return Err("invalid or duplicate sheet name".into());
        }
        book += &format!(
            r#"<sheet name="{}" sheetId="{id}" r:id="rId{id}"/>"#,
            esc(name)
        );
        let mut data = format!(r#"<worksheet xmlns="{SS}"><sheetData>"#);
        for (r, row) in array(&sheet["rows"])?.iter().enumerate() {
            let r = r + 1;
            let cells = row.as_array().ok_or("expected row array")?;
            if cells.len() > 16384 || r > 1048576 {
                return Err("sheet too large".into());
            }
            data += &format!(r#"<row r="{r}">"#);
            for (c, value) in cells.iter().enumerate() {
                let a = format!("{}{r}", col(c + 1));
                let cell = match value {
                    Value::String(s) if s.starts_with('=') => {
                        if s[1..].trim().is_empty() || s.encode_utf16().count() > 8193 {
                            return Err("invalid formula length".into());
                        }
                        format!("><f>{}</f>", esc(&s[1..]))
                    }
                    Value::String(s) if s.encode_utf16().count() <= 32767 => format!(
                        r#" t="inlineStr"><is><t xml:space="preserve">{}</t></is>"#,
                        esc(s).replace('\r', "&#13;")
                    ),
                    Value::Bool(b) => format!(r#" t="b"><v>{}</v>"#, u8::from(*b)),
                    Value::Number(n) => format!("><v>{n}</v>"),
                    Value::Null => continue,
                    _ => return Err("invalid Excel cell".into()),
                };
                data += &format!(r#"<c r="{a}"{cell}</c>"#);
            }
            data += "</row>";
        }
        let file = format!("worksheets/sheet{id}.xml");
        p.part(
            &format!("xl/{file}"),
            "spreadsheetml.worksheet",
            &(data + "</sheetData></worksheet>"),
        )?;
        rels.push(("worksheet", file));
    }
    p.rels(main, &rels)?;
    p.part(
        main,
        "spreadsheetml.sheet.main",
        &(book + r#"</sheets><calcPr calcId="0" calcMode="auto" fullCalcOnLoad="1"/></workbook>"#),
    )?;
    Ok(main)
}
fn drawing_runs(escaped: &str, props: &str) -> String {
    escaped
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|line| format!("<a:r>{props}<a:t>{line}</a:t></a:r>"))
        .collect::<Vec<_>>()
        .join("<a:br/>")
}
fn shape(id: u32, kind: &str, y: u32, height: u32, size: u32, lines: &[String]) -> String {
    let mut s = format!(
        r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="{kind}"/><p:cNvSpPr/><p:nvPr><p:ph type="{kind}" idx="{id}"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="520000" y="{y}"/><a:ext cx="11000000" cy="{height}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:noFill/></p:spPr><p:txBody><a:bodyPr><a:normAutofit/></a:bodyPr><a:lstStyle/>"#
    );
    let props = format!(
        r#"<a:rPr lang="en-US" sz="{size}"><a:solidFill><a:srgbClr val="204060"/></a:solidFill></a:rPr>"#
    );
    for line in lines {
        s += &format!(
            "<a:p><a:pPr><a:buNone/></a:pPr>{}</a:p>",
            drawing_runs(line, &props)
        );
    }
    s + "</p:txBody></p:sp>"
}
fn ppt_table(v: &Value, y: u32) -> Result<String> {
    let rows = table(v)?;
    let w = 11000000 / rows[0].len();
    let h = (6500000 - y) as usize / rows.len();
    let mut s = format!(
        r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="5" name="Table"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="520000" y="{y}"/><a:ext cx="11000000" cy="{}"/></p:xfrm><a:graphic><a:graphicData uri="{NS}/drawingml/2006/table"><a:tbl><a:tblPr firstRow="1"/><a:tblGrid>"#,
        h * rows.len()
    );
    s += &format!(r#"<a:gridCol w="{w}"/>"#).repeat(rows[0].len());
    s += "</a:tblGrid>";
    for (i, row) in rows.iter().enumerate() {
        s += &format!(r#"<a:tr h="{h}">"#);
        let color = if i == 0 { "B4D6ED" } else { "EDF4FA" };
        for cell in *row {
            s += &format!(
                r#"<a:tc><a:txBody><a:bodyPr/><a:p>{}</a:p></a:txBody><a:tcPr><a:solidFill><a:srgbClr val="{color}"/></a:solidFill></a:tcPr></a:tc>"#,
                drawing_runs(&text(cell), r#"<a:rPr sz="1400"/>"#)
            );
        }
        s += "</a:tr>";
    }
    Ok(s + "</a:tbl></a:graphicData></a:graphic></p:graphicFrame>")
}
fn theme() -> String {
    let mut s = format!(
        r#"<a:theme xmlns:a="{NS}/drawingml/2006/main" name="Lyon"><a:themeElements><a:clrScheme name="Lyon">"#
    );
    for (name, color) in [
        ("dk1", "111111"),
        ("lt1", "FFFFFF"),
        ("dk2", "204060"),
        ("lt2", "EDF4FA"),
        ("accent1", "317DA3"),
        ("accent2", "52BCAE"),
        ("accent3", "BB7952"),
        ("accent4", "4579AA"),
        ("accent5", "774F94"),
        ("accent6", "578852"),
        ("hlink", "005599"),
        ("folHlink", "774F94"),
    ] {
        s += &format!(r#"<a:{name}><a:srgbClr val="{color}"/></a:{name}>"#)
    }
    s += r#"</a:clrScheme><a:fontScheme name="Lyon">"#;
    for kind in ["majorFont", "minorFont"] {
        s += &format!(
            r#"<a:{kind}><a:latin typeface="Arial"/><a:ea typeface=""/><a:cs typeface=""/></a:{kind}>"#
        )
    }
    let fill = r#"<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>"#;
    let fills = fill.repeat(3);
    let lines = format!("<a:ln>{fill}</a:ln>").repeat(3);
    let effects = "<a:effectStyle><a:effectLst/></a:effectStyle>".repeat(3);
    s + &format!(
        r#"</a:fontScheme><a:fmtScheme name="Lyon"><a:fillStyleLst>{fills}</a:fillStyleLst><a:lnStyleLst>{lines}</a:lnStyleLst><a:effectStyleLst>{effects}</a:effectStyleLst><a:bgFillStyleLst>{fills}</a:bgFillStyleLst></a:fmtScheme></a:themeElements></a:theme>"#
    )
}
fn slides(p: &mut Package, v: &Value) -> Result<&'static str> {
    let main = "ppt/presentation.xml";
    let master = "ppt/slideMasters/slideMaster1.xml";
    let layout = "ppt/slideLayouts/slideLayout1.xml";
    let notes = "ppt/notesMasters/notesMaster1.xml";
    let blank = format!("<p:cSld><p:spTree>{GROUP}</p:spTree></p:cSld>");
    let colors = r#"<p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>"#;
    p.part("ppt/theme/theme1.xml", "theme", &theme())?;
    p.part(master,"presentationml.slideMaster",&format!(r#"<p:sldMaster {PPT}>{blank}{colors}<p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst></p:sldMaster>"#))?;
    p.part(
        layout,
        "presentationml.slideLayout",
        &format!(r#"<p:sldLayout {PPT} type="blank" preserve="1">{blank}</p:sldLayout>"#),
    )?;
    p.part(
        notes,
        "presentationml.notesMaster",
        &format!("<p:notesMaster {PPT}>{blank}{colors}</p:notesMaster>"),
    )?;
    let theme_rel = ("theme", "../theme/theme1.xml".to_string());
    let layout_rel = (
        "slideLayout",
        "../slideLayouts/slideLayout1.xml".to_string(),
    );
    p.rels(master, &[layout_rel.clone(), theme_rel.clone()])?;
    p.rels(
        layout,
        &[("slideMaster", "../slideMasters/slideMaster1.xml".into())],
    )?;
    p.rels(notes, &[theme_rel])?;
    let mut rels = vec![
        ("slideMaster", master[4..].to_string()),
        ("notesMaster", notes[4..].to_string()),
    ];
    let mut pres = format!(
        r#"<p:presentation {PPT}><p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst><p:notesMasterIdLst><p:notesMasterId r:id="rId2"/></p:notesMasterIdLst><p:sldIdLst>"#
    );
    for (i, slide) in array(&v["slides"])?.iter().enumerate() {
        let n = i + 1;
        pres += &format!(r#"<p:sldId id="{}" r:id="rId{}"/>"#, 255 + n, n + 2);
        let name = format!("slides/slide{n}.xml");
        let path = format!("ppt/{name}");
        let note = format!("notesSlides/notesSlide{n}.xml");
        let title = slide["title"].as_str().ok_or("slide needs title")?;
        let mut body = shape(2, "title", 240000, 850000, 3200, &[esc(title)]);
        if !slide["subtitle"].is_null() {
            body += &shape(
                3,
                "subTitle",
                1100000,
                600000,
                2000,
                &[text(&slide["subtitle"])],
            )
        }
        let tab = !slide["table"].is_null();
        let mut y = 1800000;
        if let Some(items) = slide["bullets"].as_array().filter(|a| !a.is_empty()) {
            let lines = items
                .iter()
                .map(|b| format!("• {}", text(b)))
                .collect::<Vec<_>>();
            let height = if tab { 1900000 } else { 4500000 };
            body += &shape(4, "body", y, height, 1800, &lines);
            y += height;
        }
        if tab {
            body += &ppt_table(&slide["table"], y)?;
        }
        p.part(
            &path,
            "presentationml.slide",
            &format!("<p:sld {PPT}><p:cSld><p:spTree>{GROUP}{body}</p:spTree></p:cSld></p:sld>"),
        )?;
        let notes_path = format!("ppt/{note}");
        let lines = text(&slide["notes"])
            .replace("\r\n", "\n")
            .split('\n')
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let notes_body = shape(2, "body", 3500000, 3500000, 1200, &lines);
        p.part(
            &notes_path,
            "presentationml.notesSlide",
            &format!(
                "<p:notes {PPT}><p:cSld><p:spTree>{GROUP}{notes_body}</p:spTree></p:cSld></p:notes>"
            ),
        )?;
        p.rels(
            &path,
            &[layout_rel.clone(), ("notesSlide", format!("../{note}"))],
        )?;
        p.rels(
            &notes_path,
            &[
                ("notesMaster", format!("../{}", &notes[4..])),
                ("slide", format!("../{name}")),
            ],
        )?;
        rels.push(("slide", name));
    }
    p.rels(main, &rels)?;
    p.part(main,"presentationml.presentation.main",&(pres+r#"</p:sldIdLst><p:sldSz cx="12192000" cy="6858000"/><p:notesSz cx="6858000" cy="9144000"/></p:presentation>"#))?;
    Ok(main)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Read;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const READER_TIMEOUT: Duration = Duration::from_secs(120);

    fn sample() -> Value {
        json!({
            "path": "t.docx",
            "format": "docx",
            "title": "T",
            "sections": [
                {"type": "table", "headers": ["A", "B", "C"], "rows": [["1", "2", "3"], ["x", "<&>", "z"]]},
                {"callout": "note"},
                {"table": {"headers": ["Name"], "rows": [["v1"], ["v2"]]}},
                {"type": "bullets", "items": ["b"]},
                {"type": "table", "headers": ["Name", "Units"], "rows": [["R&D", 42]]}
            ]
        })
    }
    /// The `word/document.xml` unpacked from a generated package.
    fn document(bytes: &[u8]) -> String {
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut xml = String::new();
        Read::read_to_string(&mut zip.by_name("word/document.xml").unwrap(), &mut xml).unwrap();
        xml
    }
    fn available(program: &str) -> bool {
        Command::new(program)
            .arg(if program == "pdftotext" {
                "-v"
            } else {
                "--version"
            })
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    /// Runs a reader to completion, giving up after `READER_TIMEOUT` so it cannot hang the suite.
    fn run(command: &mut Command) -> Result<()> {
        let mut child = command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let start = Instant::now();
        loop {
            match child.try_wait()? {
                Some(status) if status.success() => return Ok(()),
                Some(status) => return Err(format!("reader exited with {status}").into()),
                None if start.elapsed() > READER_TIMEOUT => {
                    child.kill()?;
                    child.wait()?;
                    return Err("reader timed out".into());
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    #[test]
    fn docx_tables_have_properties_then_grid_then_rows() -> Result<()> {
        let xml = document(&create(&sample())?);
        let mut tables = xml.split("<w:tbl>").skip(1);
        for (cols, count) in [(3, 3), (1, 3), (2, 2)] {
            let (table, _) = tables.next().unwrap().split_once("</w:tbl>").unwrap();
            let (props, rest) = table
                .strip_prefix("<w:tblPr>")
                .unwrap()
                .split_once("</w:tblPr>")
                .unwrap();
            assert!(props.contains("<w:tblW "));
            let (grid, rows) = rest
                .strip_prefix("<w:tblGrid>")
                .unwrap()
                .split_once("</w:tblGrid>")
                .unwrap();
            assert_eq!(grid.matches("<w:gridCol").count(), cols);
            assert!(rows.starts_with("<w:tr>"));
            assert_eq!(rows.matches("<w:tr>").count(), count);
            for row in rows.split("<w:tr>").skip(1) {
                assert_eq!(row.matches("<w:tc>").count(), cols);
            }
        }
        assert!(tables.next().is_none());
        Ok(())
    }

    fn xlsx_cells(bytes: &[u8]) -> Vec<String> {
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut xml = String::new();
        Read::read_to_string(
            &mut zip.by_name("xl/worksheets/sheet1.xml").unwrap(),
            &mut xml,
        )
        .unwrap();
        xml.split("<t xml:space=\"preserve\">")
            .skip(1)
            .map(|t| t.split_once("</t>").unwrap().0.to_owned())
            .collect()
    }

    /// XML parsers normalize a literal CR in a document to LF; only `&#13;` survives the round trip.
    #[test]
    fn tri34_xlsx_inline_strings_preserve_carriage_returns() -> Result<()> {
        let bytes = create(&json!({
            "format": "xlsx",
            "path": "a.xlsx",
            "sheets": [{"name": "S", "rows": [["A\rB", "A\r\nB", "A\nB", "<&>\r"]]}]
        }))?;
        let cells = xlsx_cells(&bytes);
        assert_eq!(
            cells,
            ["A&#13;B", "A&#13;\nB", "A\nB", "&lt;&amp;&gt;&#13;"]
        );
        assert!(
            !cells.iter().any(|c| c.contains('\r')),
            "literal CR is normalized to LF by XML parsers: {cells:?}"
        );
        // Serialized text is not proof: the reader must decode `&#13;` back to the original bytes.
        // `multimodal::office` is private, so go through the real `read_file` entry on disk.
        let root = std::env::temp_dir().join(format!("lyon-tri34-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let tools = crate::tools::Tools::new(&root, false, false)?;
        tools.restore_file_state("a.xlsx", None, Some(&bytes), false)?;
        let (text, images) =
            super::super::multimodal::read(&tools, "read_file", &json!({"path": "a.xlsx"}))?
                .ok_or("read_file returned no media summary")?;
        assert!(images.is_empty());
        assert_eq!(
            text,
            "Sheets: 1\nSheet 1: S\nA1: A\rB\nB1: A\r\nB\nC1: A\nB\nD1: <&>\r\nRenderer: native_xml\n"
        );
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }
    #[test]
    fn tri34_other_formats_keep_standard_escaping() -> Result<()> {
        let xml = document(&create(&json!({
            "path": "t.docx",
            "format": "docx",
            "title": "T",
            "sections": [{"type": "bullets", "items": ["A\rB"]}]
        }))?);
        // Normalize lone CR to a Word line break, not a literal control or entity.
        assert!(xml.contains(r#"A</w:t><w:br/><w:t xml:space="preserve">B"#));
        assert!(!xml.contains('\r'));
        assert!(!xml.contains("&#13;"));
        Ok(())
    }

    /// LibreOffice and pdftotext are optional: without them the check is skipped, with them the
    /// generated package must load and every cell must survive to the rendered text.
    #[test]
    fn docx_tables_load_in_optional_external_reader() -> Result<()> {
        if !available("soffice") {
            eprintln!("soffice is not installed: external reader check skipped");
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!(
            "lyon-office-write-{}-{}",
            std::process::id(),
            crate::platform::serial()
        ));
        std::fs::create_dir(&root)?;
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _temp = Temp(root.clone());
        std::fs::write(root.join("t.docx"), create(&sample())?)?;
        run(Command::new("soffice")
            .current_dir(&root)
            .arg(format!(
                "-env:UserInstallation=file://{}",
                root.join("lo").display()
            ))
            .args(["--headless", "--convert-to", "pdf", "t.docx"]))?;
        let pdf = root.join("t.pdf");
        assert!(
            std::fs::read(&pdf).is_ok_and(|b| b.starts_with(b"%PDF-")),
            "soffice produced no pdf"
        );
        if !available("pdftotext") {
            eprintln!("pdftotext is not installed: cell text check skipped");
            return Ok(());
        }
        run(Command::new("pdftotext")
            .arg("-layout")
            .arg(&pdf)
            .arg(root.join("t.txt")))?;
        let text = std::fs::read_to_string(root.join("t.txt"))?;
        eprintln!("{text}");
        for cell in ["Name", "Units", "R&D", "42", "v1", "v2", "<&>"] {
            assert!(
                text.contains(cell),
                "{cell} missing from rendered text:\n{text}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod batch45 {
    use super::*;
    use serde_json::json;
    #[test]
    fn word_crlf() {
        let exact = para("a\r\nb\rc\r\nd", "");
        assert_eq!(
            exact,
            "<w:p><w:pPr></w:pPr><w:r><w:t xml:space=\"preserve\">a</w:t><w:br/>\
             <w:t xml:space=\"preserve\">b</w:t><w:br/><w:t xml:space=\"preserve\">c</w:t>\
             <w:br/><w:t xml:space=\"preserve\">d</w:t></w:r></w:p>"
        );
        assert!(!exact.contains('\r'));
        let check = |xml: &str| {
            xml == exact
                && !xml.contains('\r')
                && xml.matches("<w:br/>").count() == 3
                && xml.matches("<w:t xml:space=\"preserve\">").count() == 4
        };
        assert!(check(&exact));
        // A flattened run or a dropped break must fail the structural assertion.
        assert!(!check(&exact.replace("<w:br/>", "")));
        assert!(!check(&exact.replace("<w:t xml:space=\"preserve\">b</w:t>", "")));
        assert!(!check(&para("", "")));
        let bytes = create(&json!({
            "format": "docx", "path": "crlf.docx",
            "sections": [{"type": "paragraph", "text": "first\r\nsecond\rthird"}]
        }))
        .unwrap();
        let mut z = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut z.by_name("word/document.xml").unwrap(), &mut xml).unwrap();
        assert!(xml.contains("<w:t xml:space=\"preserve\">first</w:t><w:br/><w:t xml:space=\"preserve\">second</w:t><w:br/><w:t xml:space=\"preserve\">third</w:t>"), "{xml}");
        assert!(!xml.contains('\r'));
        // Independently reopen the ZIP package; its document part must parse as XML.
        let mut z = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut raw = String::new();
        std::io::Read::read_to_string(&mut z.by_name("word/document.xml").unwrap(), &mut raw).unwrap();
        assert_eq!(raw, xml);
        assert!(raw.matches("<w:br/>").count() >= 2);
    }
    #[test]
    fn nullable_heading() {
        create(&json!({"format":"docx","path":"a.docx","title":"T","sections":[{"heading":"Hi","level":null}]})).unwrap();
    }
    #[test]
    fn shape_lines() {
        assert!(shape(2, "title", 1, 2, 3, &["a\nb".into()]).contains("<a:br/>"));
    }
    #[test]
    fn table_lines() {
        assert!(
            ppt_table(&json!({"headers":["a\nb"],"rows":[]}), 1)
                .unwrap()
                .contains("<a:br/>")
        );
    }
    #[test]
    fn formula_unicode() {
        create(&json!({"format":"xlsx","path":"a.xlsx","sheets":[{"name":"a","rows":[[format!("=LEN(\"{}\")","中".repeat(3000))]]}]})).unwrap();
    }
}
