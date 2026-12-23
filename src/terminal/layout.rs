use super::*;

pub(super) fn measure(text: &str, width: usize, mut col: usize, mut wrap: impl FnMut(usize)) -> (usize, usize) {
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

fn measure_cells(text: &str, width: usize, mut col: usize, mut wrap: impl FnMut(usize)) -> (usize, usize) {
    let (mut height, mut offset) = (0, 0);
    while offset < text.len() {
        let rest = &text[offset..];
        if let Some(n) = escape_len(rest) {
            offset += n;
            continue;
        }
        let (bytes, cells) = match rest.as_bytes()[0] {
            b'\n' => {
                height += 1;
                col = 0;
                offset += 1;
                continue;
            }
            b'\t' => (1, 8 - col % 8),
            b' '..=b'~' if rest.as_bytes().get(1).is_none_or(u8::is_ascii) => (1, 1),
            _ => {
                let g = rest.graphemes(true).next().unwrap();
                (g.len(), g.width())
            }
        };
        if col != 0 && cells > 0 && col + cells > width {
            wrap(offset);
            height += 1;
            col = 0;
        }
        col += cells;
        offset += bytes;
    }
    (height, col)
}
pub(super) fn line_row_count(line: &str, width: usize) -> usize {
    let (height, column) = measure(line, width, 0, |_| {});
    height + usize::from(column != 0)
}

#[cfg(test)]
pub(super) fn line_rows(line: &str, width: usize) -> (usize, Vec<usize>) {
    let mut starts = vec![0];
    let (height, column) = measure(line, width, 0, |offset| starts.push(offset));
    let count = if line.ends_with('\n') {
        height
    } else {
        height + usize::from(column != 0)
    };
    (count, starts)
}

pub(super) fn escape_len(s: &str) -> Option<usize> {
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

pub(super) fn style_at(line: &str, offset: usize) -> String {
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

pub(super) fn plain_line(s: &str) -> Cow<'_, str> {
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

#[cfg(test)]
pub(super) fn strip_ansi_line(s: &str) -> String {
    plain_line(s).into_owned()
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
