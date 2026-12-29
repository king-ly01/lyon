use super::*;

pub(crate) fn measure(text: &str, width: usize, mut col: usize, mut wrap: impl FnMut(usize)) -> (usize, usize) {
    let mut height = 0;
    let mut offset = 0;
    let width = width.max(1);
    if text.as_bytes().iter().all(|b| b.wrapping_sub(b' ') < 95) {
        while col + text.len() - offset > width && offset < text.len() {
            offset += width.saturating_sub(col);
            wrap(offset);
            height += 1;
            col = 0;
        }
        return (height, col + text.len() - offset);
    }
    measure_cells(text, width, col, wrap)
}

fn plain_with_offsets(text: &str) -> (String, Vec<usize>) {
    let mut plain = String::with_capacity(text.len());
    let mut offsets = Vec::with_capacity(text.len() + 1);
    let mut offset = 0;
    while offset < text.len() {
        if let Some(n) = escape_len(&text[offset..]) {
            offset += n;
            continue;
        }
        let ch = text[offset..].chars().next().unwrap();
        for byte in 0..ch.len_utf8() {
            offsets.push(offset + byte);
        }
        plain.push(ch);
        offset += ch.len_utf8();
    }
    offsets.push(text.len());
    (plain, offsets)
}

/// Width and byte length of the next display cell at `col`, using the same
/// tab stops and grapheme clustering as [`measure_cells`].
pub(crate) fn cell_at(rest: &str, col: usize, width: usize) -> (usize, usize) {
    match rest.as_bytes()[0] {
        b'\t' => (1, (8 - col % 8).min(width.saturating_sub(col))),
        b' '..=b'~' if rest.as_bytes().get(1).is_none_or(u8::is_ascii) => (1, 1),
        _ => {
            let g = rest.graphemes(true).next().unwrap();
            (g.len(), g.width())
        }
    }
}

fn measure_cells(text: &str, width: usize, mut col: usize, mut wrap: impl FnMut(usize)) -> (usize, usize) {
    let (plain, offsets) = plain_with_offsets(text);
    let (mut height, mut offset) = (0, 0);
    while offset < plain.len() {
        let rest = &plain[offset..];
        let (bytes, cells) = match rest.as_bytes()[0] {
            b'\n' => {
                height += 1;
                col = 0;
                offset += 1;
                continue;
            }
            b'\r' if rest.as_bytes().get(1) == Some(&b'\n') => {
                height += 1;
                col = 0;
                offset += 2;
                continue;
            }
            _ => cell_at(rest, col, width),
        };
        if col != 0 && cells > 0 && col + cells > width {
            wrap(offsets[offset]);
            height += 1;
            col = 0;
        }
        col += cells;
        offset += bytes;
    }
    (height, col)
}
pub(crate) fn line_row_count(line: &str, width: usize) -> usize {
    let (height, column) = measure(line, width, 0, |_| {});
    height + usize::from(column != 0)
}

#[cfg(test)]
pub(crate) fn line_rows(line: &str, width: usize) -> (usize, Vec<usize>) {
    let mut starts = vec![0];
    let (height, column) = measure(line, width, 0, |offset| starts.push(offset));
    let count = if line.ends_with('\n') {
        height
    } else {
        height + usize::from(column != 0)
    };
    (count, starts)
}

pub(crate) fn escape_len(s: &str) -> Option<usize> {
    let rest = s.as_bytes().strip_prefix(b"\x1b")?;
    if let Some(csi) = rest.strip_prefix(b"[") {
        return csi.iter().position(|b| (0x40..=0x7e).contains(b)).map(|i| i + 3);
    }
    for (i, b) in rest.strip_prefix(b"]8;")?.iter().enumerate() {
        match b {
            7 => return Some(i + 5),
            27 if rest.get(i + 4) == Some(&b'\\') => return Some(i + 6),
            _ => (),
        }
    }
    None
}

pub(crate) fn style_at(line: &str, offset: usize) -> String {
    let mut style = String::new();
    let mut link = "";
    let mut s = &line[..offset];
    while let Some(i) = s.find('\x1b') {
        s = &s[i..];
        let Some(n) = escape_len(s) else { break };
        let seq = &s[..n];
        if seq.ends_with('m') {
            if matches!(seq, "\x1b[0m" | "\x1b[m") {
                style.clear();
            }
            style.push_str(seq);
        } else if seq.starts_with("\x1b]8;") {
            link = if matches!(seq, "\x1b]8;;\x1b\\" | "\x1b]8;;\x07") {
                ""
            } else {
                seq
            };
        }
        s = &s[n..];
    }
    style.push_str(link);
    style
}

pub(crate) fn plain_line(s: &str) -> Cow<'_, str> {
    let mut rest = s.strip_suffix('\n').unwrap_or(s);
    if !rest.contains('\x1b') {
        return Cow::Borrowed(rest);
    }
    let mut out = String::with_capacity(rest.len());
    while let Some(i) = rest.find('\x1b') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        rest = &rest[escape_len(rest).unwrap_or(1)..];
    }
    Cow::Owned(out + rest)
}

pub(crate) fn strip_ansi_line(s: &str) -> String {
    plain_line(s).into_owned()
}

#[cfg(test)]
#[test]
fn fs_p1_010_styled_keycap_with_sgr_keeps_plain_wrap_boundaries() {
    let plain = "abc1\u{fe0f}\u{20e3}z";
    let after_one = "abc1\x1b[31m\u{fe0f}\u{20e3}z";
    let before_one = "abc\x1b[32m1\u{fe0f}\u{20e3}z";
    assert_eq!(plain_line(after_one), plain);
    assert_eq!(plain_line(before_one), plain);
    assert_eq!(line_rows(plain, 4), (2, vec![0, 3]));
    assert_eq!(line_rows(after_one, 4), (2, vec![0, 3]));
    assert_eq!(line_rows(before_one, 4), (2, vec![0, 8]));
    assert_eq!(line_row_count(after_one, 4), 2);
    assert_eq!(line_row_count(before_one, 4), 2);
    assert_eq!(&after_one[..3], "abc");
    assert_eq!(&after_one[3..], "1\x1b[31m\u{fe0f}\u{20e3}z");
    assert_eq!(style_at(before_one, 8), "\x1b[32m");
}

#[cfg(test)]
#[test]
fn tab_at_margin_stops_before_wrapping() {
    assert_eq!(measure_cells("\t", 58, 56, |_| panic!("tab wrapped")), (0, 58));
    let line = format!("{}\t", "x".repeat(56));
    let mut screen = Screen::new(Vec::new(), false);
    screen.width = 58;
    screen.lines.push_back(format!("{line}\n"));
    screen.row_cache.push_back(Default::default());
    assert_eq!(screen.row_count(0), 1);
    assert_eq!(screen.row_cache[0].get(), (58, 1));
    assert_eq!(line_rows(&format!("{line}y"), 58), (2, vec![0, line.len()]));
}

/// FS-P2-G1-C02: a tab two cells before the right edge (width 58, column 56)
/// is clamped to column 58 with no wrap and no height, a tab one cell before
/// the edge and a tab at the edge clamp the same way, and only the glyph that
/// follows a clamped tab wraps.
#[cfg(test)]
#[test]
fn fs_p2_g1_c02_measure_cells_tab_right_edge() {
    let mut wraps = Vec::new();
    assert_eq!(measure_cells("\t", 58, 56, |i| wraps.push(i)), (0, 58));
    assert!(wraps.is_empty(), "two cells from the edge: clamped, not wrapped");
    assert_eq!(measure_cells("\t", 58, 57, |i| wraps.push(i)), (0, 58));
    assert!(wraps.is_empty(), "one cell from the edge: clamped, not wrapped");
    // At the edge itself the remaining width is zero, so the tab is a no-op
    // that stays at 58; only the following glyph wraps, exactly once.
    assert_eq!(measure_cells("\t", 58, 58, |i| wraps.push(i)), (0, 58));
    assert!(wraps.is_empty(), "a tab at the edge never wraps by itself");
    assert_eq!(measure_cells("ab\t", 58, 54, |i| wraps.push(i)), (0, 58));
    assert_eq!(measure_cells("\t ", 58, 56, |i| wraps.push(i)), (1, 1));
    assert_eq!(wraps, [1], "the glyph after the clamped tab wraps once");
    assert_eq!(measure_cells("\tz", 58, 0, |i| wraps.push(i)), (0, 9));
}

#[cfg(test)]
#[test]
fn ascii_fast_path_matches_cell_scan_at_wrap_boundaries() {
    for byte in 0..=127u8 {
        let line = format!("ab{} xyz", byte as char);
        for width in [1, 3, 7] {
            let (mut fast, mut cells) = (Vec::new(), Vec::new());
            assert_eq!(measure(&line, width, 1, |i| fast.push(i)),
                       measure_cells(&line, width, 1, |i| cells.push(i)));
            assert_eq!(fast, cells, "byte {byte}");
        }
    }
}

#[cfg(test)]
#[test]
fn tri10_crlf_matches_lf() {
    for (crlf, lf) in [("中\r\n文", "中\n文"), ("ab\r\n中文x", "ab\n中文x")] {
        let (h1, c1) = measure(crlf, 10, 0, |_| {});
        let (h2, c2) = measure(lf, 10, 0, |_| {});
        assert_eq!((h1, c1), (h2, c2), "CRLF vs LF for {crlf:?}");
    }
    assert_eq!(measure("中\r\n文", 10, 0, |_| {}), (1, 2));
}

#[cfg(test)]
#[test]
fn render_bench() {
    use std::{hint::black_box, time::Instant};
    let ascii = "abcdefgh ".repeat(128);
    let link = "\x1b]8;;https://example.com\x07中文\x1b]8;;\x07";
    assert_eq!(plain_line(link), "中文");
    assert_eq!(measure(link, 80, 0, |_| {}), (0, 4));
    let old = |line: &str| measure_cells(line, 80, 0, |_| {});
    let new = |line: &str| measure(line, 80, 0, |_| {});
    assert_eq!(old(&ascii), new(&ascii));
    if std::env::var_os("LYON_RUN_BENCH").is_none() {
        return;
    }
    for (label, run) in [("cell scan", old as fn(&str) -> _), ("ASCII", new)] {
        let start = Instant::now();
        for _ in 0..5000 {
            black_box(run(black_box(&ascii)));
        }
        println!("render_bench {label}: {} ns/line", start.elapsed().as_nanos() / 5000);
    }
}
