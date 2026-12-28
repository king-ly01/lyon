//! `lyon-tui`: thin pure-view TUI shell primitives.
//!
//! No terminal driver, no input loop — just deterministic frame buffers, a dirty-row diff
//! renderer wrapped in synchronized-update markers, display-width-aware wrapping and a frame
//! budget tracker so a `120x40` redraw stays well inside a 60 fps budget.

use std::time::Duration;

use lyon_core::tool_router::ToolRouter;
use lyon_protocol::acp_jsonrpc::StreamEvent;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Marker placed in the cell right after a double-width grapheme.
pub const WIDE_CONT: char = '\0';

pub const SYNC_BEGIN: &str = "\x1b[?2026h";
pub const SYNC_END: &str = "\x1b[?2026l";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameCell {
    pub ch: char,
}

impl FrameCell {
    pub const BLANK: Self = Self { ch: ' ' };

    pub fn new(ch: char) -> Self {
        Self { ch }
    }

    pub fn is_continuation(self) -> bool {
        self.ch == WIDE_CONT
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameBuffer {
    width: usize,
    height: usize,
    cells: Vec<FrameCell>,
}

impl FrameBuffer {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            cells: vec![FrameCell::BLANK; width * height],
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn cells(&self) -> &[FrameCell] {
        &self.cells
    }

    pub fn clear(&mut self) {
        self.cells.fill(FrameCell::BLANK);
    }

    pub fn get(&self, x: usize, y: usize) -> Option<FrameCell> {
        (x < self.width && y < self.height).then(|| self.cells[y * self.width + x])
    }

    fn set(&mut self, x: usize, y: usize, cell: FrameCell) {
        if x < self.width && y < self.height {
            self.cells[y * self.width + x] = cell;
        }
    }

    /// Write `text` at `(x, y)`, clipped to the buffer bounds, advancing by grapheme display width.
    pub fn put_str(&mut self, x: usize, y: usize, text: &str) -> usize {
        if y >= self.height {
            return 0;
        }
        let mut col = x;
        for g in text.graphemes(true) {
            if g == "\n" || g == "\r\n" || g == "\r" {
                break;
            }
            let w = UnicodeWidthStr::width(g);
            if w == 0 {
                continue;
            }
            if col + w > self.width {
                break;
            }
            self.set(col, y, FrameCell::new(g.chars().next().unwrap_or(' ')));
            if w >= 2 {
                self.set(col + 1, y, FrameCell::new(WIDE_CONT));
            }
            col += w;
        }
        col - x
    }

    /// Row rendered as text, skipping wide-grapheme continuation cells.
    pub fn row_str(&self, y: usize) -> String {
        if y >= self.height {
            return String::new();
        }
        self.cells[y * self.width..(y + 1) * self.width]
            .iter()
            .filter(|c| !c.is_continuation())
            .map(|c| c.ch)
            .collect()
    }
}

/// Emits the minimal ANSI payload for the rows that actually changed.
#[derive(Debug, Default)]
pub struct DiffRenderer {
    prev: Option<FrameBuffer>,
    frames: u64,
}

impl DiffRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Forget the previous frame so the next render repaints everything.
    pub fn reset(&mut self) {
        self.prev = None;
    }

    pub fn render(&mut self, next: &FrameBuffer) -> String {
        self.frames += 1;
        let full = match &self.prev {
            Some(p) => p.width != next.width || p.height != next.height,
            None => true,
        };
        let mut out = String::new();
        if full {
            out.push_str(SYNC_BEGIN);
            for y in 0..next.height {
                out.push_str(&format!("\x1b[{};1H", y + 1));
                out.push_str(&next.row_str(y));
                out.push_str("\x1b[K");
            }
        } else {
            let prev = self.prev.as_ref().expect("checked above");
            let mut dirty = Vec::new();
            for y in 0..next.height {
                let a = &prev.cells[y * next.width..(y + 1) * next.width];
                let b = &next.cells[y * next.width..(y + 1) * next.width];
                if a != b {
                    dirty.push(y);
                }
            }
            if dirty.is_empty() {
                self.prev = Some(next.clone());
                return String::new();
            }
            out.push_str(SYNC_BEGIN);
            for y in dirty {
                out.push_str(&format!("\x1b[{};1H", y + 1));
                out.push_str(&next.row_str(y));
                out.push_str("\x1b[K");
            }
        }
        out.push_str(SYNC_END);
        self.prev = Some(next.clone());
        out
    }
}

/// Wrap `text` to at most `width` display columns per line (CJK wide, emoji and combining marks
/// are treated as single graphemes).
pub fn wrap_display_width(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if raw.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for g in raw.graphemes(true) {
            let gw = UnicodeWidthStr::width(g);
            if gw > width {
                if !cur.is_empty() {
                    lines.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
                lines.push(g.to_string());
                continue;
            }
            if cur_w > 0 && cur_w + gw > width {
                lines.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            cur.push_str(g);
            cur_w += gw;
        }
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Records per-frame render durations so p95/p99 regressions are visible in tests and metrics.
#[derive(Debug, Default)]
pub struct FrameBudgetTracker {
    samples_us: Vec<u64>,
}

impl FrameBudgetTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            samples_us: Vec::with_capacity(cap),
        }
    }

    /// Record one frame; returns its duration in microseconds.
    pub fn record(&mut self, elapsed: Duration) -> u64 {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        self.samples_us.push(us);
        us
    }

    pub fn len(&self) -> usize {
        self.samples_us.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples_us.is_empty()
    }

    pub fn samples_us(&self) -> &[u64] {
        &self.samples_us
    }

    /// Nearest-rank percentile (`p` in `0..=100`); `0` when no samples.
    pub fn percentile_us(&self, p: f64) -> u64 {
        if self.samples_us.is_empty() {
            return 0;
        }
        let mut sorted = self.samples_us.clone();
        sorted.sort_unstable();
        let p = p.clamp(0.0, 100.0);
        let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
        let idx = rank.saturating_sub(1).min(sorted.len() - 1);
        sorted[idx]
    }

    pub fn p50_us(&self) -> u64 {
        self.percentile_us(50.0)
    }

    pub fn p95_us(&self) -> u64 {
        self.percentile_us(95.0)
    }

    pub fn p99_us(&self) -> u64 {
        self.percentile_us(99.0)
    }

    pub fn max_us(&self) -> u64 {
        self.percentile_us(100.0)
    }

    pub fn mean_us(&self) -> f64 {
        if self.samples_us.is_empty() {
            return 0.0;
        }
        self.samples_us.iter().sum::<u64>() as f64 / self.samples_us.len() as f64
    }

    pub fn within_budget(&self, budget_ms: f64) -> bool {
        (self.p95_us() as f64) < budget_ms * 1000.0
    }
}

/// Pure presenter for one streamed event (no I/O, no state).
pub fn render_stream_event_line(ev: &StreamEvent) -> String {
    let data = ev.data.as_ref().map(|d| d.to_string()).unwrap_or_default();
    format!("#{:<4} {:<24} {}", ev.seq, ev.event, data)
}

/// Status-bar label for the router's registered catalog.
pub fn tool_count_label(router: &ToolRouter) -> String {
    format!("{} tools", router.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn diff_only_emits_dirty_rows_with_sync_markers() {
        let mut a = FrameBuffer::new(20, 4);
        a.put_str(0, 0, "hello");
        a.put_str(0, 3, "footer");
        let mut r = DiffRenderer::new();
        let first = r.render(&a);
        assert!(first.starts_with(SYNC_BEGIN) && first.ends_with(SYNC_END));
        assert!(first.contains("hello") && first.contains("footer"));

        let mut b = a.clone();
        b.put_str(0, 3, "FOOTER");
        let diff = r.render(&b);
        assert!(diff.starts_with(SYNC_BEGIN) && diff.ends_with(SYNC_END));
        assert!(diff.contains("FOOTER"));
        assert!(!diff.contains("hello"), "clean rows are not repainted");
        assert_eq!(diff.matches("\x1b[").count(), 4, "cursor move + erase-line per dirty row, and only one dirty row");

        assert_eq!(r.render(&b), "", "identical frame emits nothing");
        assert_eq!(r.frames(), 3);
    }

    #[test]
    fn wide_graphemes_and_wrapping_respect_display_width() {
        assert_eq!(wrap_display_width("你好世界", 4), vec!["你好", "世界"]);
        assert_eq!(wrap_display_width("ab你好c", 3), vec!["ab", "你", "好c"]);
        assert_eq!(wrap_display_width("a\n\nb", 5), vec!["a", "", "b"]);
        let mut fb = FrameBuffer::new(6, 2);
        fb.put_str(0, 0, "你好x");
        assert_eq!(fb.row_str(0), "你好x ");
        assert!(fb.get(1, 0).unwrap().is_continuation());
        assert_eq!(UnicodeWidthStr::width(fb.row_str(0).as_str()), 6);
        // A wide grapheme that does not fit is dropped rather than split.
        let mut fb2 = FrameBuffer::new(1, 1);
        fb2.put_str(0, 0, "你x");
        assert_eq!(fb2.row_str(0), " ");
    }

    #[test]
    fn p95_of_100_full_120x40_diff_frames_is_under_3ms() {
        const W: usize = 120;
        const H: usize = 40;
        let mut renderer = DiffRenderer::new();
        let mut tracker = FrameBudgetTracker::with_capacity(100);
        for f in 0..100usize {
            let mut fb = FrameBuffer::new(W, H);
            fb.put_str(1, 0, &format!("frame {f} — lyon personal tui 你好"));
            for y in 2..H {
                fb.put_str(1, y, &format!("row {y} payload {} abcdefghijklmnopqrstuvwxyz", f * y % 97));
            }
            let t0 = Instant::now();
            let out = renderer.render(&fb);
            tracker.record(t0.elapsed());
            assert!(out.starts_with(SYNC_BEGIN));
        }
        assert_eq!(tracker.len(), 100);
        assert_eq!(renderer.frames(), 100);
        assert!(
            tracker.p95_us() < 3_000,
            "p95 {} µs (mean {:.1} µs, max {} µs) exceeded 3.0 ms/frame budget",
            tracker.p95_us(),
            tracker.mean_us(),
            tracker.max_us()
        );
        assert!(tracker.within_budget(3.0));
    }

    #[test]
    fn percentiles_and_event_presenter() {
        let mut t = FrameBudgetTracker::new();
        assert_eq!(t.p95_us(), 0);
        for i in 1..=100u64 {
            t.record(Duration::from_micros(i * 10));
        }
        assert_eq!(t.p50_us(), 500);
        assert_eq!(t.p95_us(), 950);
        assert_eq!(t.p99_us(), 990);
        assert_eq!(t.max_us(), 1000);
        let ev = lyon_protocol::acp_jsonrpc::StreamEvent {
            stream_id: "str_1".into(),
            seq: 7,
            event: "turn_delta".into(),
            data: Some(lyon_protocol::serde_json::json!({"text": "hi"})),
            ts_ms: None,
        };
        let line = render_stream_event_line(&ev);
        assert!(line.starts_with("#7 "));
        assert!(line.contains("turn_delta"));
        assert_eq!(tool_count_label(&ToolRouter::new(Vec::new())), "0 tools");
    }
}
