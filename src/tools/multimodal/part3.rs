#[allow(unused_imports)]
use super::*;

#[cfg(test)]
mod batch45 {
    use super::*;
    use serde_json::json;
    fn read_parts(parts: &[(&str, &str)], ext: &str, v: Value) -> Result<String> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body) in fixture_base(parts, ext) {
            z.start_file(name, zip::write::FileOptions::default())?;
            z.write_all(body.as_bytes())?;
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
        let s = read_parts(&[("mimetype", "application/vnd.oasis.opendocument.spreadsheet"), ("content.xml", r"<p>A<s c='3'/>B</p>")], "ods", json!({}));
        let s = s.unwrap();
        assert!(s.contains("A   B"), "{s:?}");
    }
    #[test]
    fn odf_covered() {
        let s = read_parts(
            &[
                ("mimetype", "application/vnd.oasis.opendocument.spreadsheet"),
                (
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
            &[
                ("mimetype", "application/vnd.oasis.opendocument.spreadsheet"),
                (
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
            &[
                ("mimetype", "application/vnd.oasis.opendocument.spreadsheet"),
                (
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
                    "<Relationships><Relationship Id='x' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet' Target='./worksheets/sheet1.xml'/></Relationships>",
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
                    "<Relationships><Relationship Id='x' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet' TargetMode='External' Target='worksheets/sheet1.xml'/></Relationships>",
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
                    "<Relationships><Relationship Id='a' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide1.xml'/><Relationship Id='b' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide2.xml'/></Relationships>",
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
                    "<Relationships><Relationship Id='a' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide1.xml'/><Relationship Id='b' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide2.xml'/></Relationships>",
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
                    "<Relationships><Relationship Id='a' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide1.xml'/><Relationship Id='b' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide2.xml'/></Relationships>",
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
                    "<Relationships><Relationship Id='a' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide1.xml'/><Relationship Id='b' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide2.xml'/></Relationships>",
                ),
                ("ppt/slides/slide1.xml", "<p><t>A</t></p>"),
                ("ppt/slides/slide2.xml", "<p><t>B</t></p>"),
                (
                    "ppt/slides/_rels/slide1.xml.rels",
                    "<Relationships><Relationship Id='n' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide' Target='../notesSlides/notesSlide1.xml'/></Relationships>",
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
                    "<Relationships><Relationship Id='a' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide1.xml'/><Relationship Id='b' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide2.xml'/></Relationships>",
                ),
                ("ppt/slides/slide1.xml", "<p><t>A</t></p>"),
                ("ppt/slides/slide2.xml", "<p><t>B</t></p>"),
                (
                    "ppt/slides/_rels/slide1.xml.rels",
                    "<Relationships><Relationship Id='n' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide' Target='../notes/custom.xml'/></Relationships>",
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
                    "<Relationships><Relationship Id='a' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide1.xml'/><Relationship Id='b' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide2.xml'/></Relationships>",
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

    #[test]
    fn malformed_xml_parts_are_rejected_and_empty_body_is_preserved() {
        for bad in ["", "<a><b></a>", "<a/><b/>", "<a>", "text only", "<a x='1>bad</a>"] {
            assert!(read_parts(&[("word/document.xml", bad)], "docx", json!({})).is_err(), "{bad:?}");
        }
        let ok = read_parts(&[("word/document.xml", "<w:document><w:body/></w:document>")], "docx", json!({}));
        assert!(ok.is_ok(), "{ok:?}");
        // A presentation must contain its presentation part, not an unrelated ZIP.
        let unrelated = read_parts(&[("word/document.xml", "<w:document><w:body/></w:document>")], "pptx", json!({}));
        assert!(unrelated.is_err());
    }

    #[test]
    fn office_package_manifests_and_duplicate_entries_are_enforced() {
        let base = fixture_base(
            &[("word/document.xml", "<w:document><w:body><p><t>Doc</t></p></w:body></w:document>")],
            "docx",
        );
        let pack = |parts: &[(String, String)]| -> Result<String> {
            let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for (name, body) in parts {
                z.start_file(name.as_str(), zip::write::FileOptions::default())?;
                z.write_all(body.as_bytes())?;
            }
            office(&z.finish()?.into_inner(), "docx", &json!({}))
        };
        assert!(pack(&base).is_ok());
        let without = |name: &str| -> Vec<(String, String)> {
            base.iter().filter(|(n, _)| n != name).cloned().collect()
        };
        assert!(pack(&without("[Content_Types].xml")).is_err());
        assert!(pack(&without("_rels/.rels")).is_err());
        let mut wrong_type = base.clone();
        for (name, body) in &mut wrong_type {
            if name == "[Content_Types].xml" {
                *body = body.replace("wordprocessingml.document.main+xml", "wrong.main+xml");
            }
        }
        assert!(pack(&wrong_type).is_err());
        let mut missing_target = base.clone();
        for (name, body) in &mut missing_target {
            if name == "_rels/.rels" {
                *body = body.replace("word/document.xml", "word/missing.xml");
            }
        }
        assert!(pack(&missing_target).is_err());
        let mut duplicate = base.clone();
        duplicate.push(("word/document.xml".into(), "<w:document/>".into()));
        assert!(pack(&duplicate).unwrap_err().to_string().contains("duplicate"));
    }

    #[test]
    fn office_format_matrix_accepts_valid_and_rejects_truncated_and_wrong_packages() {
        let valid: [(&str, &[(&str, &str)]); 4] = [
            ("docx", &[("word/document.xml", "<w:document><w:body><p><t>Doc</t></p></w:body></w:document>")]),
            ("xlsx", &[("xl/workbook.xml", "<workbook><sheets><sheet name='S'/></sheets></workbook>"), ("xl/worksheets/sheet1.xml", "<worksheet><sheetData><row><c><v>42</v></c></row></sheetData></worksheet>")]),
            ("pptx", &[
                ("ppt/presentation.xml", "<presentation xmlns:r='rels'><sldIdLst><sldId id='1' r:id='r1'/></sldIdLst></presentation>"),
                ("ppt/_rels/presentation.xml.rels", "<Relationships><Relationship Id='r1' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide' Target='slides/slide1.xml'/></Relationships>"),
                ("ppt/slides/slide1.xml", "<p:sld><p><t>Slide</t></p></p:sld>"),
            ]),
            ("ods", &[("mimetype", "application/vnd.oasis.opendocument.spreadsheet"), ("content.xml", "<office:document-content><table:table><table:table-row><table:table-cell><text:p>Ods</text:p></table:table-cell></table:table-row></table:table></office:document-content>")]),
        ];
        let mut blobs = Vec::new();
        for (ext, parts) in valid {
            let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for (name, body) in fixture_base(parts, ext) { z.start_file(name, zip::write::FileOptions::default()).unwrap(); z.write_all(body.as_bytes()).unwrap(); }
            let bytes = z.finish().unwrap().into_inner();
            let text = office(&bytes, ext, &json!({})).unwrap_or_else(|e| panic!("{ext} valid: {e}"));
            assert!(!text.trim().is_empty(), "{ext}: {text:?}");
            assert!(office(&bytes[..bytes.len() / 2], ext, &json!({})).is_err(), "{ext} truncated");
            assert!(office(&bytes[..bytes.len() - 1], ext, &json!({})).is_err(), "{ext} tail truncated");
            assert!(office(b"not a zip", ext, &json!({})).is_err(), "{ext} wrong format");
            blobs.push((ext, bytes));
        }
        // Each valid package is wrong input for every other OOXML format.
        assert!(office(&blobs[0].1, "xlsx", &json!({})).is_err());
        assert!(office(&blobs[1].1, "pptx", &json!({})).is_err());
        assert!(office(&blobs[2].1, "docx", &json!({})).is_err());
        assert!(office(&blobs[0].1, "ods", &json!({})).is_err());
    }

    #[test]
    fn parse_probe_rejects_malformed_and_incomplete_json() {
        assert!(parse_probe("not json").is_err());
        assert!(parse_probe("{}").unwrap_err().to_string().contains("missing streams"));
        assert!(parse_probe(r#"{"streams":[{}]}"#).unwrap_err().to_string().contains("missing codec_type"));
        assert!(parse_probe(r#"{"streams":[{"codec_type":"video"},{"codec_type":"audio"}]}"#).is_ok());
    }

    fn png_chunk(kind: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = (payload.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out.extend_from_slice(&png_crc(kind, payload).to_be_bytes());
        out
    }

    fn tiny_png_mode(idat: &[u8], w: u32, h: u32, interlace: u8) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = w.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, interlace]);
        out.extend(png_chunk(b"IHDR", &ihdr));
        out.extend(png_chunk(b"IDAT", idat));
        out.extend(png_chunk(b"IEND", &[]));
        out
    }
    fn tiny_png(idat: &[u8], w: u32, h: u32) -> Vec<u8> {
        tiny_png_mode(idat, w, h, 0)
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn validate_png_requires_complete_pixels_and_crcs() {
        let valid = tiny_png(&zlib(&[0, 1, 2, 3, 4]), 1, 1);
        validate_png(&valid).unwrap();
        let mut bad_crc = valid.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 1;
        assert!(validate_png(&bad_crc).unwrap_err().to_string().contains("CRC"));
        assert!(validate_png(&valid[..valid.len() - 12]).is_err());
        let mut trailing = valid.clone();
        trailing.push(0);
        assert!(validate_png(&trailing).is_err());
        // Correct chunk CRC, but fewer decoded scanline bytes than the header promises.
        let short = tiny_png(&zlib(&[0, 1, 2, 3]), 1, 1);
        assert!(validate_png(&short).is_err());
        // Exactly the promised bytes and nothing beyond them.
        let long = tiny_png(&zlib(&[0, 1, 2, 3, 4, 0]), 1, 1);
        assert!(validate_png(&long).is_err());
        // Real Adam7 (3x3 RGBA): six rows across passes 1,4,5,6,7 with exact pass sizes.
        let mut raw = Vec::new();
        for width in [1usize, 1, 2, 1, 1, 3] {
            raw.push(0);
            raw.resize(raw.len() + width * 4, 7);
        }
        let adam7 = tiny_png_mode(&zlib(&raw), 3, 3, 1);
        validate_png(&adam7).unwrap();
        let mut bad_filter = raw.clone();
        let last_row = bad_filter.len() - 13;
        bad_filter[last_row] = 5;
        assert!(validate_png(&tiny_png_mode(&zlib(&bad_filter), 3, 3, 1)).is_err());
        let mut short = raw.clone();
        short.truncate(raw.len() - 2);
        assert!(validate_png(&tiny_png_mode(&zlib(&short), 3, 3, 1)).is_err());
    }

    #[test]
    fn pdf_fallback_is_limited_to_missing_converter_and_real_pdf() {
        let pdf = b"%PDF-1.4\nstream\nBT (hello) Tj ET\nendstream\n";
        let not_found = || -> Result<Vec<u8>> {
            Err(Box::new(SpawnError {
                program: "pdftotext".into(),
                kind: std::io::ErrorKind::NotFound,
                error: std::io::Error::from(std::io::ErrorKind::NotFound),
            }))
        };
        let out = pdf_text_fallback(not_found(), pdf, 1, 1).unwrap();
        assert_eq!(out, b"hello");
        assert!(pdf_text_fallback(not_found(), b"not pdf", 1, 1).is_err());
        assert!(pdf_text_fallback(not_found(), b"%PDF-1.4\n", 1, 1).is_err());
        let denied = || -> Result<Vec<u8>> {
            Err(Box::new(SpawnError {
                program: "pdftotext".into(),
                kind: std::io::ErrorKind::PermissionDenied,
                error: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            }))
        };
        let err = pdf_text_fallback(denied(), pdf, 1, 1).unwrap_err().to_string();
        assert!(err.contains("executable"), "{err}");
        let ok = pdf_text_fallback(Ok(b"converted".to_vec()), b"anything", 1, 1).unwrap();
        assert_eq!(ok, b"converted");
        #[cfg(unix)]
        {
            let partial = convert_before(
                "sh",
                &["-c", "printf partial; exit 2"],
                b"",
                4 << 20,
                CONVERT_TIMEOUT,
            );
            assert!(partial.is_err(), "failed converter output must be discarded");
        }
    }

    #[test]
    fn split_frames_boundaries_and_extra_frames() {
        let one = tiny_png(&zlib(&[0, 1, 2, 3, 4]), 1, 1);
        let two = [one.clone(), one.clone()].concat();
        assert_eq!(split_frames(&two, 2).unwrap().len(), 2);
        assert!(split_frames(&two, 1).is_err());
        assert!(split_frames(&one, 2).is_err());
        assert!(split_frames(&two, 0).is_err());
        assert!(split_frames(b"not png", 1).is_err());
        let mut trailing = one.clone();
        trailing.push(0);
        assert!(split_frames(&trailing, 1).is_err());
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
pub(crate) fn accept45_bounds() {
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
pub(crate) fn office_relationships_reject_duplicate_ids_and_wrong_types() {
    const SLIDE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";
    const NOTES: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide";
    let slide_doc = parse("<sldId r:id='a'/>").unwrap();
    let slide = slide_doc.root().unwrap();
    let duplicate = parse(&format!(
        "<Relationships><Relationship Id='a' Type='{SLIDE}' Target='slides/slide1.xml'/><Relationship Id='a' Type='{SLIDE}' Target='slides/slide2.xml'/></Relationships>"
    ))
    .unwrap();
    let err = related(&duplicate, slide, "ppt", "slide").unwrap_err().to_string();
    assert!(err.contains("ambiguous"), "{err}");
    let wrong = parse(&format!(
        "<Relationships><Relationship Id='a' Type='{NOTES}' Target='notesSlides/notesSlide1.xml'/></Relationships>"
    ))
    .unwrap();
    let err = related(&wrong, slide, "ppt", "slide").unwrap_err().to_string();
    assert!(err.contains("relationship type"), "{err}");
    let ok = parse(&format!(
        "<Relationships><Relationship Id='a' Type='{SLIDE}' Target='slides/slide1.xml'/></Relationships>"
    ))
    .unwrap();
    assert_eq!(related(&ok, slide, "ppt", "slide").unwrap(), "ppt/slides/slide1.xml");
}

#[cfg(test)]
#[test]
pub(crate) fn office_relationships_require_a_supported_namespace() {
    let slide_doc = parse("<sldId r:id='a'/>").unwrap();
    let slide = slide_doc.root().unwrap();
    let rel = |kind: &str| {
        parse(&format!(
            "<Relationships><Relationship Id='a' Type='{kind}' Target='slides/slide1.xml'/></Relationships>"
        ))
        .unwrap()
    };
    for rogue in [
        "http://evil.invalid/relationships/slide",
        "http://evil.invalid/slide",
        "https://schemas.openxmlformats.org/officeDocument/2006/relationships/slide",
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide/extra",
        "/slide",
    ] {
        let err = related(&rel(rogue), slide, "ppt", "slide").unwrap_err().to_string();
        assert!(err.contains("relationship type"), "{rogue}: {err}");
    }
    // The strict OOXML namespace is supported alongside the transitional one.
    let strict = rel("http://purl.oclc.org/ooxml/officeDocument/relationships/slide");
    assert_eq!(related(&strict, slide, "ppt", "slide").unwrap(), "ppt/slides/slide1.xml");
    // A package whose root `officeDocument` relation lives in a foreign namespace is refused.
    let bad: [(&str, &str); 2] = [
        ("[Content_Types].xml", "<Types><Override PartName='/word/document.xml' ContentType='application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml'/></Types>"),
        ("word/document.xml", "<w:document><w:body><p><t>Doc</t></p></w:body></w:document>"),
    ];
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, body) in fixture_base(&bad, "docx") {
        z.start_file(name, zip::write::FileOptions::default()).unwrap();
        z.write_all(body.as_bytes()).unwrap();
    }
    let mut bytes = z.finish().unwrap().into_inner();
    let mut src = zip::ZipArchive::new(Cursor::new(bytes.clone())).unwrap();
    let mut rebuilt = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for i in 0..src.len() {
        let mut file = src.by_index(i).unwrap();
        let name = file.name().to_owned();
        let mut body = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut body).unwrap();
        if name == "_rels/.rels" {
            let text = String::from_utf8(body).unwrap().replace(
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument",
                "http://evil.invalid/relationships/officeDocument",
            );
            body = text.into_bytes();
        }
        rebuilt.start_file(name, zip::write::FileOptions::default()).unwrap();
        rebuilt.write_all(&body).unwrap();
    }
    bytes = rebuilt.finish().unwrap().into_inner();
    let err = office(&bytes, "docx", &serde_json::json!({})).unwrap_err().to_string();
    assert!(err.contains("officeDocument"), "{err}");
}

#[cfg(test)]
#[test]
pub(crate) fn media_boundaries56() -> Result<()> {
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
pub(crate) fn converter_duplex_limit_and_reopen57() {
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
