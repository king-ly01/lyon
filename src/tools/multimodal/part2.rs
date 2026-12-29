#[allow(unused_imports)]
use super::*;

/// Validate a complete PNG: chunk bounds, CRCs, IHDR/IDAT/IEND order and that the
/// zlib stream decompresses to exactly the scanline count implied by the header.
pub(crate) fn validate_png(data: &[u8]) -> Result<()> {
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("missing PNG signature".into());
    }
    let mut pos = 8usize;
    let mut ihdr: Option<(u32, u32, u8, u8, u8, u8, u8)> = None;
    let mut idat = Vec::new();
    let mut seen_idat = false;
    let mut ended = false;
    while pos < data.len() {
        let header = data.get(pos..pos + 8).ok_or("truncated PNG chunk")?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        if size > 64 << 20 {
            return Err("PNG chunk exceeds limit".into());
        }
        let end = pos.checked_add(12 + size).ok_or("invalid PNG length")?;
        let chunk = data.get(pos..end).ok_or("truncated PNG chunk")?;
        let kind = &header[4..];
        let payload = &chunk[8..8 + size];
        let expected = u32::from_be_bytes(chunk[8 + size..].try_into().unwrap());
        if png_crc(kind, payload) != expected {
            return Err("corrupt PNG chunk CRC".into());
        }
        match kind {
            b"IHDR" => {
                if pos != 8 || size != 13 || ihdr.is_some() {
                    return Err("invalid PNG header".into());
                }
                let w = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                let h = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                let depth = payload[8];
                let color = payload[9];
                if w == 0 || h == 0 || !matches!(depth, 1 | 2 | 4 | 8 | 16) || color > 6
                    || payload[10] != 0 || payload[11] != 0 || !matches!(payload[12], 0 | 1)
                {
                    return Err("invalid PNG header".into());
                }
                ihdr = Some((w, h, depth, color, payload[10], payload[11], payload[12]));
            }
            b"IDAT" => {
                if ihdr.is_none() || ended {
                    return Err("invalid PNG chunk order".into());
                }
                seen_idat |= size > 0;
                idat.extend_from_slice(payload);
            }
            b"IEND" => {
                if size != 0 || !seen_idat || ended {
                    return Err("invalid PNG end".into());
                }
                ended = true;
                pos = end;
                break;
            }
            _ => {
                if ihdr.is_none() || *b"plte".as_slice() == *kind {
                    return Err("invalid PNG chunk order".into());
                }
            }
        }
        pos = end;
    }
    if !ended || pos != data.len() {
        return Err("incomplete or trailing PNG data".into());
    }
    let (w, h, depth, color, _, _, interlace) = ihdr.unwrap();
    let channels: u64 = match color { 0 => 1, 2 => 3, 3 => 1, 4 => 2, 6 => 4, _ => return Err("unsupported PNG color type".into()) };
    let legal_depth = match color {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if !legal_depth || interlace > 1 {
        return Err("unsupported PNG header".into());
    }
    let passes = png_passes(w, h, depth, channels, interlace)?;
    let expected = passes.iter().try_fold(0u64, |total, &(_, rows, row)| {
        rows.checked_mul(row + 1).and_then(|n| total.checked_add(n))
    }).filter(|n| *n <= 64 << 20).ok_or("PNG image exceeds limit")?;
    let mut decoder = flate2::read::ZlibDecoder::new(idat.as_slice());
    let mut decoded = Vec::new();
    decoder.by_ref().take(expected + 1).read_to_end(&mut decoded)?;
    if decoded.len() as u64 != expected || decoder.read(&mut [0u8; 1])? != 0 {
        return Err("PNG pixel data is incomplete".into());
    }
    let mut offset = 0usize;
    for (_, rows, row) in passes {
        for _ in 0..rows {
            if decoded[offset] > 4 {
                return Err("invalid PNG filter type".into());
            }
            offset += row as usize + 1;
        }
    }
    Ok(())
}

pub(crate) fn png_passes(w: u32, h: u32, depth: u8, channels: u64, interlace: u8) -> Result<Vec<(u64, u64, u64)>> {
    if interlace == 0 {
        let width = u64::from(w);
        let row = (width * channels * u64::from(depth)).div_ceil(8);
        return Ok(vec![(width, u64::from(h), row)]);
    }
    let (xs, ys, dx, dy) = (
        [0u64, 4, 0, 2, 0, 1, 0],
        [0u64, 0, 4, 0, 2, 0, 1],
        [8u64, 8, 4, 4, 2, 2, 1],
        [8u64, 8, 8, 4, 4, 2, 2],
    );
    let mut passes = Vec::new();
    for i in 0..7 {
        let width = if u64::from(w) > xs[i] { (u64::from(w) - xs[i]).div_ceil(dx[i]) } else { 0 };
        let rows = if u64::from(h) > ys[i] { (u64::from(h) - ys[i]).div_ceil(dy[i]) } else { 0 };
        let row = (width * channels * u64::from(depth)).div_ceil(8);
        if rows > 0 && width > 0 {
            passes.push((width, rows, row));
        }
    }
    Ok(passes)
}

pub(crate) fn split_frames(mut data: &[u8], count: usize) -> Result<Vec<&[u8]>> {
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
                    let frame = &data[..end];
                    validate_png(frame)?;
                    frames.push(frame);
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

pub(crate) fn pdf_text_fallback(converted: Result<Vec<u8>>, bytes: &[u8], first: u64, last: u64) -> Result<Vec<u8>> {
    match converted {
        Ok(raw) => Ok(raw),
        Err(error) => {
            let missing = error
                .downcast_ref::<SpawnError>()
                .is_some_and(|e| e.kind == std::io::ErrorKind::NotFound);
            if !missing {
                return Err(error);
            }
            if !bytes.starts_with(b"%PDF-") {
                return Err(format!(
                    "unsupported format or missing decoder: pdftotext unavailable and file is not a valid PDF: {error}"
                )
                .into());
            }
            let text = pdf_literals(bytes, first, last);
            if text.is_empty() {
                return Err("pdftotext unavailable and PDF contains no extractable text".into());
            }
            Ok(text.into_bytes())
        }
    }
}

pub(crate) fn parse_probe(out: &str) -> Result<Value> {
    let parsed: Value = serde_json::from_str(out).map_err(|_| "malformed ffprobe JSON")?;
    let streams = parsed.get("streams").and_then(Value::as_array)
        .ok_or("malformed ffprobe JSON: missing streams array")?;
    if streams.iter().any(|s| s.get("codec_type").and_then(Value::as_str).is_none()) {
        return Err("malformed ffprobe JSON: stream missing codec_type".into());
    }
    Ok(parsed)
}

pub(crate) fn read(tools: &Tools, tool: &str, v: &Value) -> Result<Option<(String, Vec<String>)>> {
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
        validate_png(&png).map_err(|e| format!("no complete PNG frame available: {e}"))?;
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
                let converted = convert(
                    "pdftotext",
                    &["-f", &first.to_string(), "-l", &last.to_string(), "-", "-"],
                    &bytes,
                );
                let raw = pdf_text_fallback(converted, &bytes, first, last)?;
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
            let out = String::from_utf8(convert("ffprobe", &probe, &bytes)?)
                .map_err(|_| "ffprobe returned non-UTF-8 JSON")?;
            let parsed = parse_probe(&out)?;
            let streams = parsed.get("streams").and_then(Value::as_array)
                .ok_or("malformed ffprobe JSON: missing streams array")?;
            let has_video = streams.iter().any(|stream| stream["codec_type"] == "video");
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
        .expect_err("a descendant held stderr past the deadline");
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
pub(crate) fn fixture_base(parts: &[(&str, &str)], ext: &str) -> Vec<(String, String)> {
    let wrap = |name: &str, body: &str| -> String {
        let tag = body.trim_start().trim_start_matches('<');
        let local = tag.split([' ', '>', '/', '\n', '\t']).next().unwrap_or("");
        let local = local.rsplit(':').next().unwrap_or(local);
        if matches!(local, "p" | "tbl" | "t" | "table") {
            match (ext, name) {
                ("docx", "word/document.xml") => format!("<w:document>{body}</w:document>"),
                ("pptx", n) if n.starts_with("ppt/slides/slide") && n.ends_with(".xml") => {
                    format!("<p:sld>{body}</p:sld>")
                }
                ("odt" | "ods" | "odp", "content.xml") => {
                    format!("<office:document-content>{body}</office:document-content>")
                }
                _ => body.to_owned(),
            }
        } else {
            body.to_owned()
        }
    };
    let mut out: Vec<(String, String)> =
        parts.iter().map(|&(n, b)| (n.to_owned(), wrap(n, b))).collect();
    let main = match ext {
        "docx" => Some(("word/document.xml", "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml")),
        "xlsx" => Some(("xl/workbook.xml", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml")),
        "pptx" => Some(("ppt/presentation.xml", "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml")),
        _ => None,
    };
    if let Some((main, content_type)) = main {
        if !out.iter().any(|(n, _)| n == "[Content_Types].xml") {
            out.push((
                "[Content_Types].xml".into(),
                format!(r#"<Types><Override PartName="/{main}" ContentType="{content_type}"/></Types>"#),
            ));
        }
        if !out.iter().any(|(n, _)| n == "_rels/.rels") {
            out.push((
                "_rels/.rels".into(),
                format!(r#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="{main}"/></Relationships>"#),
            ));
        }
    }
    out
}
