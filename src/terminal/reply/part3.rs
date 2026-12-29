#[allow(unused_imports)]
use super::*;

#[cfg(test)]
mod r_ui_p0_1_deep {
    use super::*;
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    #[derive(Clone, Debug, PartialEq, Eq)]
    #[derive(Default)]
    struct Sgr {
        bold: bool,
        dim: bool,
        italic: bool,
        underline: bool,
        fg: Option<String>,
    }

    

    #[derive(Clone, Debug)]
    struct Cell {
        text: String,
        width: usize,
        continuation: bool,
        style: Sgr,
        link: Option<String>,
    }

    impl Default for Cell {
        fn default() -> Self {
            Self {
                text: " ".to_owned(),
                width: 1,
                continuation: false,
                style: Sgr::default(),
                link: None,
            }
        }
    }

    /// Small ANSI/OSC terminal-cell model for R-UI-P0-1. It tracks printable
    /// grapheme cells, SGR pen, OSC 8 links, cursor motion, clear, autowrap and
    /// wraps. Printable clusters are buffered across SGR/OSC pen changes so a
    /// ZWJ sequence interrupted by style escapes is still one cell cluster when
    /// it arrives in the same write.
    struct TermEmu {
        width: usize,
        height: usize,
        grid: Vec<Vec<Cell>>,
        row: usize,
        col: usize,
        pen: Sgr,
        link: Option<String>,
        autowrap: bool,
        saved: Option<(usize, usize, Sgr, Option<String>)>,
        wraps: usize,
        pending: Vec<(char, Sgr, Option<String>)>,
    }

    impl TermEmu {
        fn new(width: usize, height: usize) -> Self {
            Self {
                width,
                height,
                grid: vec![vec![Cell::default(); width]; height],
                row: 0,
                col: 0,
                pen: Sgr::default(),
                link: None,
                autowrap: true,
                saved: None,
                wraps: 0,
                pending: Vec::new(),
            }
        }

        fn row_text(&self, row: usize) -> String {
            self.grid[row].iter().map(|c| c.text.as_str()).collect()
        }

        fn row_visible_width(&self, row: usize) -> usize {
            self.row_text(row).trim_end().width()
        }

        fn scroll_up(&mut self) {
            self.grid.remove(0);
            self.grid.push(vec![Cell::default(); self.width]);
        }

        fn line_wrap(&mut self) {
            if self.col >= self.width || self.row + 1 >= self.height {
                // The next printable row after a full margin row is the next line;
                // at the bottom the page scrolls.
            }
            if self.row + 1 >= self.height {
                self.scroll_up();
                self.row = self.height - 1;
            } else {
                self.row += 1;
            }
            self.col = 0;
        }

        fn put_grapheme(&mut self, text: &str, cells: usize, style: Sgr, link: Option<String>) {
            if cells == 0 {
                if let Some(row) = self.grid.get_mut(self.row)
                    && let Some(prev) = self.col.checked_sub(1).and_then(|i| row.get_mut(i)) {
                        prev.text.push_str(text);
                    }
                return;
            }
            if self.autowrap {
                if self.col >= self.width
                    || (self.col > 0 && self.col + cells > self.width)
                {
                    self.line_wrap();
                    self.wraps += 1;
                }
            } else if self.col + cells > self.width {
                self.col = self.width.saturating_sub(cells);
            }
            if self.col + cells > self.width {
                return;
            }
            let start = self.col;
            self.grid[self.row][start] = Cell {
                text: text.to_owned(),
                width: cells,
                continuation: false,
                style: style.clone(),
                link: link.clone(),
            };
            for offset in 1..cells {
                self.grid[self.row][start + offset] = Cell {
                    text: String::new(),
                    width: 0,
                    continuation: true,
                    style: style.clone(),
                    link: link.clone(),
                };
            }
            self.col += cells;
        }

        fn flush_pending(&mut self) {
            if self.pending.is_empty() {
                return;
            }
            let entries = std::mem::take(&mut self.pending);
            let plain: String = entries.iter().map(|(ch, _, _)| *ch).collect();
            let mut char_index = 0usize;
            for grapheme in plain.graphemes(true) {
                let count = grapheme.chars().count();
                let (style, link) = {
                    let (_, style, link) = &entries[char_index];
                    (style.clone(), link.clone())
                };
                let cells = UnicodeWidthStr::width(grapheme);
                self.put_grapheme(grapheme, cells, style, link);
                char_index += count;
            }
        }

        fn clear_grid_range(&mut self, from_row: usize, from_col: usize) {
            for r in from_row..self.height {
                let start = if r == from_row { from_col } else { 0 };
                for c in start..self.width {
                    self.grid[r][c] = Cell::default();
                }
            }
        }

        fn apply_sgr(&mut self, params: &str) {
            let mut nums = Vec::new();
            if params.is_empty() {
                nums.push(0);
            } else {
                for part in params.split(';') {
                    nums.push(part.parse::<u16>().unwrap_or(0));
                }
            }
            let mut i = 0usize;
            while i < nums.len() {
                match nums[i] {
                    0 => self.pen = Sgr::default(),
                    1 => self.pen.bold = true,
                    2 => self.pen.dim = true,
                    3 => self.pen.italic = true,
                    4 => self.pen.underline = true,
                    22 => {
                        self.pen.bold = false;
                        self.pen.dim = false;
                    }
                    23 => self.pen.italic = false,
                    24 => self.pen.underline = false,
                    30..=37 => self.pen.fg = Some(format!("ansi:{}", nums[i])),
                    39 => self.pen.fg = None,
                    38 => {
                        if i + 1 < nums.len() && nums[i + 1] == 5 {
                            if i + 2 < nums.len() {
                                self.pen.fg = Some(format!("256:{}", nums[i + 2]));
                            }
                            i += 2;
                        } else if i + 1 < nums.len() && nums[i + 1] == 2 {
                            if i + 4 < nums.len() {
                                self.pen.fg = Some(format!(
                                    "rgb:{}:{}:{}",
                                    nums[i + 2],
                                    nums[i + 3],
                                    nums[i + 4]
                                ));
                            }
                            i += 4;
                        }
                    }
                    90..=97 => self.pen.fg = Some(format!("ansi:{}", nums[i])),
                    _ => {}
                }
                i += 1;
            }
        }

        fn feed(&mut self, raw: &str) {
            let bytes = raw.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                let ch = raw[i..].chars().next().unwrap();
                match ch {
                    '\x1b' => {
                        match bytes.get(i + 1).copied() {
                            Some(b'[') => {
                                let mut j = i + 2;
                                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                                    j += 1;
                                }
                                if j >= bytes.len() {
                                    self.pending.push((ch, self.pen.clone(), self.link.clone()));
                                    i += 1;
                                    continue;
                                }
                                let params = &raw[i + 2..j];
                                let final_byte = bytes[j];
                                if final_byte == b'm' {
                                    // SGR is a pen change inside a printable cluster.
                                    self.apply_sgr(params);
                                } else {
                                    self.flush_pending();
                                    let private = params.strip_prefix('?').unwrap_or(params);
                                    match final_byte {
                                        b'h' | b'l' => {
                                            let on = final_byte == b'h';
                                            if private == "7" {
                                                self.autowrap = on;
                                            }
                                        }
                                        b'A' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.row = self.row.saturating_sub(n);
                                        }
                                        b'B' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.row = (self.row + n).min(self.height - 1);
                                        }
                                        b'C' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.col = (self.col + n).min(self.width - 1);
                                        }
                                        b'D' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.col = self.col.saturating_sub(n);
                                        }
                                        b'G' => {
                                            let n = params.parse::<usize>().unwrap_or(1).max(1);
                                            self.col = (n - 1).min(self.width - 1);
                                        }
                                        b'H' | b'f' => {
                                            let mut parts = params.split(';');
                                            let r = parts
                                                .next()
                                                .and_then(|p| p.parse::<usize>().ok())
                                                .unwrap_or(1)
                                                .max(1);
                                            let c = parts
                                                .next()
                                                .and_then(|p| p.parse::<usize>().ok())
                                                .unwrap_or(1)
                                                .max(1);
                                            self.row = (r - 1).min(self.height - 1);
                                            self.col = (c - 1).min(self.width - 1);
                                        }
                                        b'J' => {
                                            let n = params.parse::<u16>().unwrap_or(0);
                                            match n {
                                                0 => self.clear_grid_range(self.row, self.col),
                                                1 => {
                                                    for r in 0..self.row {
                                                        for c in 0..self.width {
                                                            self.grid[r][c] = Cell::default();
                                                        }
                                                    }
                                                    for c in 0..=self.col.min(self.width - 1) {
                                                        self.grid[self.row][c] = Cell::default();
                                                    }
                                                }
                                                2 => {
                                                    self.clear_grid_range(0, 0);
                                                }
                                                _ => {}
                                            }
                                        }
                                        b'K' => {
                                            let n = params.parse::<u16>().unwrap_or(0);
                                            match n {
                                                0 => {
                                                    for c in self.col.min(self.width)..self.width {
                                                        self.grid[self.row][c] = Cell::default();
                                                    }
                                                }
                                                1 => {
                                                    for c in 0..=self.col.min(self.width - 1) {
                                                        self.grid[self.row][c] = Cell::default();
                                                    }
                                                }
                                                2 => {
                                                    for c in 0..self.width {
                                                        self.grid[self.row][c] = Cell::default();
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                        b's' => {
                                            self.saved = Some((
                                                self.row,
                                                self.col,
                                                self.pen.clone(),
                                                self.link.clone(),
                                            ));
                                        }
                                        b'u' => {
                                            if let Some((r, c, pen, link)) = self.saved.clone() {
                                                self.row = r;
                                                self.col = c;
                                                self.pen = pen;
                                                self.link = link;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                i = j + 1;
                            }
                            Some(b']') => {
                                let mut j = i + 2;
                                let mut end = None;
                                while j < bytes.len() {
                                    if bytes[j] == 0x07 {
                                        end = Some((j, j + 1));
                                        break;
                                    }
                                    if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                                        end = Some((j, j));
                                        break;
                                    }
                                    j += 1;
                                }
                                if let Some((payload_end, next)) = end {
                                    let payload = &raw[i + 2..payload_end];
                                    if let Some(rest) = payload.strip_prefix("8;")
                                        && let Some((_params, uri)) = rest.split_once(';')
                                    {
                                        self.link = (!uri.is_empty()).then(|| uri.to_owned());
                                    }
                                    i = if next == payload_end {
                                        payload_end + 2
                                    } else {
                                        next
                                    };
                                } else {
                                    i = bytes.len();
                                }
                            }
                            Some(b'7') => {
                                self.flush_pending();
                                self.saved = Some((
                                    self.row,
                                    self.col,
                                    self.pen.clone(),
                                    self.link.clone(),
                                ));
                                i += 2;
                            }
                            Some(b'8') => {
                                self.flush_pending();
                                if let Some((r, c, pen, link)) = self.saved.clone() {
                                    self.row = r;
                                    self.col = c;
                                    self.pen = pen;
                                    self.link = link;
                                }
                                i += 2;
                            }
                            Some(b'\\' | b'=' | b'>') => {
                                i += 2;
                            }
                            _ => {
                                self.flush_pending();
                                i += 2;
                            }
                        }
                    }
                    '\r' => {
                        self.flush_pending();
                        self.col = 0;
                        i += 1;
                    }
                    '\n' => {
                        self.flush_pending();
                        if self.row + 1 >= self.height {
                            self.scroll_up();
                            self.row = self.height - 1;
                        } else {
                            self.row += 1;
                        }
                        i += 1;
                    }
                    '\t' => {
                        self.flush_pending();
                        let next = ((self.col / 8) + 1) * 8;
                        self.col = next.min(self.width - 1);
                        i += 1;
                    }
                    c if c < ' ' => {
                        i += 1;
                    }
                    _ => {
                        self.pending.push((ch, self.pen.clone(), self.link.clone()));
                        i += ch.len_utf8();
                    }
                }
            }
            self.flush_pending();
        }

        fn feed_bytes(&mut self, bytes: &[u8]) {
            let text = std::str::from_utf8(bytes).expect("terminal output is UTF-8");
            self.feed(text);
        }
    }


    fn parse_stream(raw: &str) -> std::result::Result<(String, bool, bool), String> {
        let b = raw.as_bytes();
        let mut i = 0usize;
        let mut visible = String::new();
        let mut style_open = false;
        let mut link_open = false;
        while i < b.len() {
            match b[i] {
                0x1b => match b.get(i + 1).copied() {
                    Some(b'[') => {
                        let mut j = i + 2;
                        while j < b.len() && !(0x40..=0x7e).contains(&b[j]) {
                            if b[j] == 0x1b {
                                return Err(format!("ESC interrupted CSI at byte {j} in {raw:?}"));
                            }
                            j += 1;
                        }
                        if j >= b.len() {
                            return Err(format!("unterminated CSI at end of {raw:?}"));
                        }
                        let params = &raw[i + 2..j];
                        if b[j] == b'm' {
                            let reset = params.is_empty()
                                || params.split(';').all(|part| part.is_empty() || part == "0");
                            style_open = !reset;
                        }
                        i = j + 1;
                    }
                    Some(b']') => {
                        let mut j = i + 2;
                        let end = loop {
                            if j >= b.len() {
                                return Err(format!("unterminated OSC at end of {raw:?}"));
                            }
                            if b[j] == 0x07 {
                                break j + 1;
                            }
                            if b[j] == 0x1b {
                                if b.get(j + 1) == Some(&b'\\') {
                                    break j + 2;
                                }
                                return Err(format!("ESC interrupted OSC before terminator in {raw:?}"));
                            }
                            j += 1;
                        };
                        let payload = &raw[i + 2..j];
                        if let Some(rest) = payload.strip_prefix("8;")
                            && let Some((_params, uri)) = rest.split_once(';')
                        {
                            link_open = !uri.is_empty();
                        }
                        i = end;
                    }
                    Some(b'7' | b'8' | b'=' | b'>' | b'\\') => i += 2,
                    other => return Err(format!("invalid ESC {other:?} at byte {i} in {raw:?}")),
                },
                0x0d => i += 1,
                0x0a => {
                    visible.push('\n');
                    i += 1;
                }
                c if c < 0x20 => {
                    return Err(format!("unexpected control 0x{c:02x} at byte {i} in {raw:?}"));
                }
                _ => {
                    let ch = raw[i..].chars().next().unwrap();
                    visible.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
        Ok((visible, style_open, link_open))
    }

    fn parsed_local(raw: &str) -> (String, bool, bool) {
        parse_stream(raw).unwrap_or_else(|error| panic!("malformed terminal stream: {error}"))
    }

    fn feed_since(out: &Screen<Vec<u8>>, start: usize, term: &mut TermEmu) -> usize {
        term.feed_bytes(&out.writer[start..]);
        out.writer.len()
    }

    #[test]
    fn r_ui_p0_1_red_dock_redraw_keeps_link_style_and_wraps_bang_once() {
        let mut out = Screen::new(Vec::new(), true);
        out.set_mode(Mode::Inline);
        out.pinned_dock = false;
        out.width = 80;
        out.rows = 24;
        let mut state = State::default();
        let mut reply = Reply::default();
        let mut term = TermEmu::new(80, 24);
        let mut fed = 0usize;

        let chunk = format!("{} [link](https://example.com)", "x".repeat(73));
        reply.write(&mut out, &chunk).unwrap();
        fed = feed_since(&out, fed, &mut term);
        // Reachability: the production Markdown path emits OSC 8 with ST, not BEL.
        let first = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            first.contains("\x1b]8;;https://example.com\x1b\\"),
            "Markdown link did not reach production ST OSC8: {first:?}"
        );
        assert!(!first.contains('\x07'), "Markdown emitted BEL OSC8: {first:?}");

        // The real inline dock redraw starts at the saved transcript column and
        // repaints the bottom rows through production draw_input_at.
        draw_input_at(&mut out, &mut state, 80, 24).unwrap();
        fed = feed_since(&out, fed, &mut term);
        assert!(out.inline_drawn, "dock redraw did not arm inline_drawn");
        let dock_row = term.row_text(2);
        assert!(dock_row.contains('─'), "dock divider missing: {dock_row:?}");
        assert!(
            term.row_text(3).contains('›'),
            "dock prompt missing: {:?}",
            term.row_text(3)
        );
        for (r, line) in term.grid.iter().enumerate().skip(2).take(22) {
            for (c, cell) in line.iter().enumerate() {
                if cell.text.trim().is_empty() || cell.continuation {
                    continue;
                }
                assert!(
                    cell.link.is_none(),
                    "dock cell ({r},{c}) inherited transcript link {:?}: {:?}",
                    cell.link,
                    cell.text
                );
                assert!(
                    !(cell.style.underline && cell.style.fg.is_some()),
                    "dock cell ({r},{c}) inherited link styling {:?}: {:?}",
                    cell.style,
                    cell.text
                );
            }
        }

        // Restoring the transcript cursor is the production inline restore: it
        // erases the dock and moves back to the saved transcript column.
        out.restore().unwrap();
        fed = feed_since(&out, fed, &mut term);
        assert!(!out.inline_drawn, "restore did not disarm inline_drawn");
        assert!(
            term.row_text(2).trim().is_empty(),
            "restore did not clear the dock row: {:?}",
            term.row_text(2)
        );

        let wraps_before = term.wraps;
        reply.write(&mut out, "!\n").unwrap();
        let _ = feed_since(&out, fed, &mut term);
        reply.finish(&mut out).unwrap();

        let expected_row1 = format!("  {} link", "x".repeat(73));
        assert_eq!(
            term.row_text(1).trim_end(),
            expected_row1,
            "final transcript row drifted"
        );
        let link_style = term.grid[1][76].style.clone();
        assert!(
            link_style.underline && link_style.fg.is_some(),
            "link styling missing: {link_style:?}"
        );
        for (offset, letter) in "link".chars().enumerate() {
            let cell = &term.grid[1][76 + offset];
            assert_eq!(cell.text, letter.to_string(), "letter {letter} moved");
            assert_eq!(
                cell.link.as_deref(),
                Some("https://example.com"),
                "letter {letter} lost its OSC8 link"
            );
            assert_eq!(cell.style, link_style, "letter {letter} lost link styling");
        }
        assert_eq!(
            term.row_text(2).trim_end(),
            "!",
            "! did not land on the next row alone"
        );
        assert!(term.row_visible_width(3) == 0, "extra row after !: {:?}", term.row_text(3));
        assert_eq!(
            term.wraps - wraps_before,
            1,
            "! must wrap exactly once (row1={:?}, row2={:?})",
            term.row_text(1),
            term.row_text(2)
        );
    }

    #[test]
    fn r_ui_p0_1_red_ansi_interrupted_zwj_cluster_holds_whole_at_margin() {
        let mut out = Screen::new(Vec::new(), true);
        out.set_mode(Mode::Inline);
        out.pinned_dock = false;
        out.width = 80;
        out.rows = 24;
        let mut state = State::default();
        let mut reply = Reply::default();
        let mut term = TermEmu::new(80, 24);

        let chunk = format!("{} [👩**\u{200d}💻**](https://example.com)", "x".repeat(75));
        reply.write(&mut out, &chunk).unwrap();
        let mut fed = feed_since(&out, 0, &mut term);

        let held = strip_ansi_line(&reply.edge);
        assert_eq!(
            held, "👩\u{200d}💻",
            "margin hold split the ANSI-interrupted ZWJ grapheme: edge={:?}, emitted={:?}",
            reply.edge,
            String::from_utf8_lossy(&out.writer)
        );
        assert_eq!(
            held.graphemes(true).count(),
            1,
            "held edge is not one grapheme: {held:?}"
        );
        let expected_prefix = format!("  {} ", "x".repeat(75));
        let row1 = term.row_text(1);
        let first_raw = String::from_utf8(out.writer.clone()).unwrap();
        let (first_visible, first_style, first_link) =
            parse_stream(&first_raw).unwrap_or_else(|e| panic!("malformed first stream: {e}"));
        assert_eq!(
            first_visible,
            format!("\n{expected_prefix}"),
            "emitted prefix did not keep the exact trailing space: first={first_raw:?}"
        );
        assert!(
            !first_style && !first_link,
            "emitted prefix leaked open style/link before hold: first={first_raw:?}"
        );
        assert_eq!(
            row1,
            format!("{expected_prefix}  "),
            "row1 cells did not match exact emitted prefix including trailing space: row1={row1:?}"
        );
        assert_eq!(
            term.col,
            78,
            "pre-dock cursor column is not 78 after exact emitted prefix: row1={row1:?}"
        );
        assert!(
            !term.row_text(1).contains('👩') && !term.row_text(1).contains('💻'),
            "emoji leaked before the hold boundary: {:?}",
            term.row_text(1)
        );

        draw_input_at(&mut out, &mut state, 80, 24).unwrap();
        fed = feed_since(&out, fed, &mut term);
        assert!(term.row_text(2).contains('─'), "dock missing during ZWJ hold");
        for (r, line) in term.grid.iter().enumerate().skip(2).take(22) {
            for (c, cell) in line.iter().enumerate() {
                if cell.text.trim().is_empty() || cell.continuation {
                    continue;
                }
                assert!(
                    cell.link.is_none(),
                    "dock cell ({r},{c}) linked during held ZWJ: {:?}",
                    cell.link
                );
            }
        }

        out.restore().unwrap();
        fed = feed_since(&out, fed, &mut term);
        assert!(term.row_text(2).trim().is_empty(), "dock not erased: {:?}", term.row_text(2));

        let wraps_before = term.wraps;
        reply.write(&mut out, "!\n").unwrap();
        let _ = feed_since(&out, fed, &mut term);
        reply.finish(&mut out).unwrap();

        let expected = format!("  {} 👩\u{200d}💻", "x".repeat(75));
        assert_eq!(
            term.row_text(1).trim_end(),
            expected,
            "ZWJ cluster split or moved after hold release"
        );
        let emoji = &term.grid[1][78];
        assert_eq!(emoji.text, "👩\u{200d}💻", "emoji cluster was not kept whole");
        assert_eq!(emoji.width, 2, "emoji should occupy two cells");
        assert_eq!(
            emoji.link.as_deref(),
            Some("https://example.com"),
            "emoji lost its OSC8 link"
        );
        assert!(
            emoji.style.underline && emoji.style.fg.is_some(),
            "emoji lost link styling: {:?}",
            emoji.style
        );
        let tail = &term.grid[1][79];
        assert!(tail.continuation && tail.link.as_deref() == Some("https://example.com"));
        assert_eq!(term.row_text(2).trim_end(), "!", "! did not wrap once after emoji");
        assert!(term.row_visible_width(3) == 0, "extra row after !: {:?}", term.row_text(3));
        assert_eq!(term.wraps - wraps_before, 1, "! wrap count drifted");
    }

    #[test]
    fn r_ui_p0_1_accents_hold_whole_combining_cluster_independently() {
        let mut out = Screen::new(Vec::new(), true);
        out.set_mode(Mode::Inline);
        out.width = 5;
        out.rows = 24;
        let mut reply = Reply::default();
        reply.write(&mut out, "x [e\u{301}](https://example.com)").unwrap();
        let first = String::from_utf8(out.writer.clone()).unwrap();
        let (first_visible, _first_style, _first_link) = parsed_local(&first);
        assert_eq!(
            first_visible, "\n  x ",
            "combining accent was not held whole: {first:?}"
        );
        assert_eq!(
            strip_ansi_line(&reply.edge),
            "e\u{301}",
            "held accent cluster split: {:?}",
            reply.edge
        );
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let (visible, style_open, link_open) = parsed_local(&raw);
        assert!(!style_open && !link_open, "{raw:?}");
        assert_eq!(visible, "\n  x e\u{301}\n");
        let line = visible.lines().find(|l| !l.is_empty()).unwrap();
        assert_eq!(UnicodeWidthStr::width(line), 5, "{raw:?}");
    }

    #[test]
    fn r_ui_p0_1_reachability_documents_seeded_bel_csi_vs_production_st() {
        // Production Markdown links are the reachable ST OSC8 path.
        let mut out = Screen::new(Vec::new(), true);
        let mut reply = Reply::default();
        reply.write(&mut out, "[link](https://example.com)\n").unwrap();
        reply.finish(&mut out).unwrap();
        let link_raw = String::from_utf8(out.writer).unwrap();
        assert!(
            link_raw.contains("\x1b]8;;https://example.com\x1b\\"),
            "production Markdown did not emit OSC8 ST: {link_raw:?}"
        );
        assert!(!link_raw.contains('\x07'), "production link used BEL: {link_raw:?}");

        // Raw CSI and BEL are not reachable through Markdown text: clean strips
        // ESC/BEL before the renderer, so only the direct-seeded edge tests cover
        // those sequence shapes.
        let mut raw_out = Screen::new(Vec::new(), true);
        let mut raw_reply = Reply::default();
        raw_reply
            .write(&mut raw_out, "a\x1b[31mb\x1b]8;;x\x07c\n")
            .unwrap();
        raw_reply.finish(&mut raw_out).unwrap();
        let raw = String::from_utf8(raw_out.writer).unwrap();
        assert!(
            !raw.contains("\x1b[31m") && !raw.contains("\x07") && !raw.contains("\x1b]8;"),
            "raw control sequence survived production input: {raw:?}"
        );

        // Actual dock redraw + inline restore is reachable from the production
        // input functions, not only by setting Screen flags directly.
        let mut dock_out = Screen::new(Vec::new(), true);
        dock_out.set_mode(Mode::Inline);
        dock_out.width = 80;
        dock_out.rows = 24;
        let mut state = State::default();
        draw_input_at(&mut dock_out, &mut state, 80, 24).unwrap();
        let first_dock = String::from_utf8(dock_out.writer.clone()).unwrap();
        assert!(dock_out.inline_drawn, "dock draw did not mark inline_drawn");
        assert!(first_dock.contains('─'), "dock did not paint divider: {first_dock:?}");
        // A changed inline footer redraw uses the production synchronized frame.
        state.status = "probe".into();
        dock_out.writer.clear();
        draw_input_at(&mut dock_out, &mut state, 80, 24).unwrap();
        let dock_raw = String::from_utf8(dock_out.writer.clone()).unwrap();
        assert!(dock_raw.contains("\x1b[?2026h"), "dock redraw lacked sync frame: {dock_raw:?}");
        assert!(dock_raw.contains("\x1b[?2026l"), "dock redraw lacked sync close: {dock_raw:?}");
        assert!(dock_raw.contains("probe"), "dock redraw did not reflect status: {dock_raw:?}");
        dock_out.writer.clear();
        dock_out.restore().unwrap();
        let restore_raw = String::from_utf8(dock_out.writer).unwrap();
        assert!(!dock_out.inline_drawn, "restore did not clear inline_drawn");
        assert!(
            restore_raw.contains("\x1b[J") || restore_raw.contains("\x1b[0J"),
            "inline restore did not clear the dock: {restore_raw:?}"
        );
    }

    #[test]
    fn r_ui_p0_1_timing_probe_chunks_no_timing_assertions() {
        use std::hint::black_box;
        use std::time::{Duration, Instant};

        fn probe(label: &str, chunk: &str, expect_hold: bool, iterations: usize) -> String {
            let mut total = Duration::ZERO;
            for iter in 0..iterations + 10 {
                let mut out = Screen::new(Vec::new(), true);
                out.set_mode(Mode::Inline);
                out.width = 80;
                out.rows = 24;
                let mut reply = Reply::default();
                let start = Instant::now();
                reply.write(&mut out, black_box(chunk)).unwrap();
                let elapsed = start.elapsed();
                if iter >= 10 {
                    total += elapsed;
                }
                assert_eq!(
                    !reply.edge.is_empty(),
                    expect_hold,
                    "{label}: wrong hold path for chunk len {}",
                    chunk.len()
                );
                black_box(out.writer.len());
            }
            let avg_ns = total.as_nanos() / iterations as u128;
            format!("{label}: {avg_ns} ns/write over {iterations} iterations (input bytes {})\n", chunk.len())
        }

        let plain_exact = "x".repeat(78);
        let styled_exact = format!("{} [ab](https://example.com)", "x".repeat(75));
        let long_exact = "x".repeat(78 + 80 * 16);
        let one_short = "x".repeat(77);
        let cases = [
            ("plain exact-width", plain_exact.as_str(), true, 400usize),
            ("styled exact-width", styled_exact.as_str(), true, 400usize),
            ("long exact", long_exact.as_str(), true, 80usize),
            ("one-short control", one_short.as_str(), false, 400usize),
        ];
        let mut report = String::new();
        report.push_str("R-UI-P0-1 repeatable Reply::write timing probe (no timing assertions)\n");
        report.push_str("width=80 inline color=true; fresh Screen+Reply per write; avg excludes 10 warmups\n");
        for (label, chunk, expect_hold, iterations) in cases {
            report.push_str(&probe(label, chunk, expect_hold, iterations));
        }
        let path = std::env::temp_dir().join("r_ui_p0_1_timing_probe.txt");
        let _ = std::fs::write(&path, &report);
        print!("{report}");
    }
}

#[cfg(test)]
mod reply248 {
    use super::*;

    #[test]
    fn reply248_visible_ascii_prefix_before_trailing_resets() {
        assert_eq!(last_visible_start("d\x1b[0m"), Some(0));
        assert_eq!(last_visible_start("abc\x1b[31m\x1b[0m"), Some(2));
        assert_eq!(last_visible_start("ab\x1b[m"), Some(1));
    }

    #[test]
    fn reply248_escape_only_tail_is_none() {
        assert_eq!(last_visible_start("\x1b[0m"), None);
        assert_eq!(last_visible_start("\x1b[31m\x1b[0m"), None);
        assert_eq!(
            last_visible_start("\x1b]8;;https://example.com\x1b\\\x1b]8;;\x1b\\"),
            None
        );
    }

    #[test]
    fn reply248_incomplete_esc_progress() {
        assert_eq!(last_visible_start("\x1b["), Some(1));
        assert_eq!(last_visible_start("\x1b[31"), Some(3));
        assert_eq!(last_visible_start("x\x1b"), Some(1));
        assert_eq!(last_visible_start("x\x1b["), Some(2));
    }

    #[test]
    fn reply248_adjacent_spans_select_last_span() {
        assert_eq!(last_visible_start("a\x1b[31mb\x1b[32mc"), Some(7));
        assert_eq!(last_visible_start("a\x1b[31mb\x1b[32mcd\x1b[0m"), Some(13));
    }

    #[test]
    fn reply248_malformed_input_advances() {
        assert_eq!(last_visible_start("a\x1bZb\x1b[0m"), Some(3));
        assert_eq!(last_visible_start("a\x1b]8;;unterminated"), Some(17));
        assert_eq!(last_visible_start("a\x1b\x1b[0m"), Some(1));
        assert_eq!(last_visible_start("ab\x1bZcd\x1b[0m"), Some(5));
    }
}

#[cfg(test)]
mod reply254 {
    use super::*;

    fn assert_tail_column_matches(tail: &str, width: usize, col: usize) {
        let expected = measure(tail, width, col, |_| {}).1;
        let actual = reply_tail_column(tail, width, col);
        assert_eq!(
            actual, expected,
            "reply_tail_column mismatch: tail={tail:?} width={width} col={col}"
        );
    }

    fn probe_tails() -> Vec<String> {
        let long_ascii = "The quick brown fox jumps over the lazy dog. 0123456789 ".repeat(7);
        let long_plain = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".repeat(3);
        let long_styled = format!(
            "\x1b[31m{}\x1b[0m",
            "abcdefghijklmnopqrstuvwxyz0123456789".repeat(3)
        );
        let long_bel = format!(
            "\x1b]8;;https://example.com/a/very/long/path\x07{}\x1b]8;;\x07",
            "abcdefghijklmnopqrstuvwxyz0123456789".repeat(3)
        );
        let long_st = format!(
            "\x1b]8;;https://example.com/a/very/long/path\x1b\\{}\x1b]8;;\x1b\\",
            "abcdefghijklmnopqrstuvwxyz0123456789".repeat(3)
        );
        let mut tails = vec![
            String::new(),
            "a".into(),
            "ab".into(),
            "abcd".into(),
            "hello world".into(),
            long_ascii,
            long_plain,
            "\x1b[0m".into(),
            "\x1b[m".into(),
            "\x1b[31m".into(),
            "abc\x1b[0m".into(),
            "\x1b[31mabc\x1b[0m".into(),
            "\x1b[1;31mabcdefgh\x1b[0m".into(),
            long_styled,
            "\x1b]8;;https://example.com\x07".into(),
            "\x1b]8;;https://example.com\x07link\x1b]8;;\x07".into(),
            "\x1b]8;;https://example.com\x1b\\".into(),
            "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\".into(),
            long_bel,
            long_st,
            "\x1b[31m\x1b[0m".into(),
            "\x1b[0m\x1b[m\x1b[31m".into(),
            "\x1b]8;;u\x07\x1b]8;;\x07".into(),
            "\x1b]8;;u\x1b\\\x1b]8;;\x1b\\".into(),
            "\x1b".into(),
            "\x1b[".into(),
            "\x1b[31".into(),
            "\x1b[?25".into(),
            "\x1bZ".into(),
            "a\x1bZb\x1b[0m".into(),
            "\x1b\x1b[0m".into(),
            "\x1b]8;;unterminated".into(),
            "\x1b]8;;https://x\x1b".into(),
            "\t".into(),
            "a\tb".into(),
            "\t\t\t".into(),
            "1234567\tX".into(),
            "\x1b[31m\t\x1b[0m".into(),
            "\x00".into(),
            "\x01abc".into(),
            "abc\x7f".into(),
            "\x07".into(),
            "\r".into(),
            "a\nb".into(),
            "\x00\x01\x02\x1b[31mok\x1b[0m".into(),
            "👨‍👩‍👧‍👦".into(),
            "a👨‍👩‍👧‍👦b".into(),
            "👩‍💻".into(),
            "e\u{301}".into(),
            "中文abc".into(),
            "a\u{200d}b".into(),
            "\x1b[31m👨\u{200d}👩\u{200d}👧\x1b[0m".into(),
            "x\x1b]8;;https://example.com\x1b\\👨‍👩‍👧‍👦\x1b]8;;\x1b\\".into(),
            "a\u{301}b\x1b[0m".into(),
        ];
        tails.shrink_to_fit();
        tails
    }

    #[test]
    fn reply254_differential_widths_columns_and_categories() {
        let tails = probe_tails();
        for &width in &[0usize, 1, 2, 4, 80] {
            for col in (0..=width).chain([width + 1, width + 2, width + 8]) {
                for tail in &tails {
                    assert_tail_column_matches(tail, width, col);
                }
            }
        }
    }

    #[test]
    fn reply254_csi_and_osc8_bel_st_differential() {
        let cases = [
            "\x1b[0m",
            "\x1b[m",
            "\x1b[31;1m",
            "x\x1b[0m",
            "\x1b[31mbold\x1b[0m",
            "plain \x1b[32mgreen\x1b[0m tail",
            "\x1b[38;5;196mred\x1b[0m",
            "\x1b]8;;https://example.com\x07",
            "\x1b]8;;https://example.com\x07a\x1b]8;;\x07",
            "\x1b]8;;https://example.com\x07abcdefghij\x1b]8;;\x07",
            "\x1b]8;;https://example.com\x1b\\",
            "\x1b]8;;https://example.com\x1b\\a\x1b]8;;\x1b\\",
            "\x1b]8;;https://example.com\x1b\\abcdefghij\x1b]8;;\x1b\\",
            "\x1b[31m\x1b]8;;https://example.com\x1b\\linked bold\x1b[0m\x1b]8;;\x1b\\",
            "\x1b[31mab\x1b[0m\x1b]8;;u\x07cd\x1b]8;;\x07",
        ];
        for &width in &[0usize, 1, 2, 4, 80] {
            for col in (0..=width).chain([width + 1, width + 8]) {
                for tail in cases {
                    assert_tail_column_matches(tail, width, col);
                }
            }
        }
    }

    #[test]
    fn reply254_ascii_wraps_pending_and_above_margin() {
        let tails = [
            "",
            "a",
            "abcdefgh",
            "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
            "word1 word2 word3 word4 word5 word6 word7 word8 word9",
            "\x1b[0m",
            "\x1b[31m\x1b[0m",
            "\x1b[31mabcdefghijklmnopqrstuvwxyz\x1b[0m",
        ];
        for &width in &[0usize, 1, 2, 4, 80] {
            let columns: Vec<usize> = (0..=width).chain([width + 1, width + 2, width + 8]).collect();
            for &col in &columns {
                for tail in tails {
                    assert_tail_column_matches(tail, width, col);
                }
            }
        }
    }

    #[test]
    fn reply254_malformed_tabs_controls_and_unicode_zwj_differential() {
        let cases = [
            "\x1b",
            "\x1b[",
            "\x1b[31",
            "\x1b[?",
            "\x1bZ",
            "a\x1bZb",
            "\x1b\x1b[0m",
            "\x1b]8;;unterminated",
            "\x1b]8;;https://example.com\x1b",
            "\x1b]8;;https://example.com\x1b[0m",
            "\t",
            "\t\t",
            "a\tb\tc",
            "\x1b[31m\t\x1b[0m",
            "\x00",
            "\x01\x02",
            "\x7f",
            "\r",
            "a\rb",
            "\x07",
            "a\x07b",
            "\x1b[31m\x00abc\x1b[0m",
            "👨‍👩‍👧‍👦",
            "a👨‍👩‍👧‍👦b",
            "👩‍💻x",
            "中文",
            "e\u{301}",
            "a\u{200d}b",
            "\x1b[31m👨\u{200d}👩\u{200d}👧\u{200d}👦\x1b[0m",
            "\x1b]8;;https://example.com\x07👨‍👩‍👧‍👦\x1b]8;;\x07",
        ];
        for &width in &[0usize, 1, 2, 4, 80] {
            for col in (0..=width).chain([width + 1, width + 8]) {
                for tail in cases {
                    assert_tail_column_matches(tail, width, col);
                }
            }
        }
    }
}
