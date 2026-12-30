#[allow(unused_imports)]
use super::*;

/// ECO-02/ECO-03: XLSX readback fidelity and multimodal error recovery.
#[cfg(test)]
mod eco02_readback {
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
