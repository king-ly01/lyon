use super::*;
#[derive(Default)]
pub(crate) struct Board {
    pub rows: Vec<crate::engine::Snapshot>,
    pub open: bool,
    selected: usize,
    detail: bool,
    pub cancel: Option<u64>,
    queued: usize,
}
impl Board {
    pub fn active(&self) -> bool {
        self.open || self.rows.iter().any(|a| a.status == "running")
    }
    pub fn update(&mut self, rows: Vec<crate::engine::Snapshot>) -> bool {
        if rows == self.rows {
            return false;
        }
        self.selected = self.selected.min(rows.len().saturating_sub(1));
        self.rows = rows;
        true
    }
    pub(crate) fn set_queued(&mut self, queued: usize) -> bool {
        std::mem::replace(&mut self.queued, queued) != queued
    }
    pub fn key(&mut self, k: KeyEvent) -> bool {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('a') {
            self.open = !self.open;
            self.detail = false;
            return true;
        }
        if !self.open {
            return false;
        }
        match k.code {
            KeyCode::Esc => self.open = false,
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.rows.len().saturating_sub(1))
            }
            KeyCode::Enter => self.detail = !self.detail,
            KeyCode::Char('x') => {
                self.cancel = self
                    .rows
                    .get(self.selected)
                    .filter(|a| a.status == "running")
                    .map(|a| a.id)
            }
            // Ctrl+C on an open board closes it like Esc, before the idle
            // double-Ctrl+C exit: it must never quit the process.
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => self.open = false,
            _ => (),
        }
        true
    }
    pub fn lines(&self, width: usize, rows: u16) -> Vec<String> {
        let budget = usize::from(rows.saturating_sub(FOOTER + 2));
        if !self.active() || budget == 0 {
            return vec![];
        }
        let count = |statuses: &[&str]| {
            self.rows
                .iter()
                .filter(|s| statuses.contains(&s.status.as_str()))
                .count()
        };
        let failed = count(&["failed", "cancelled", "error", "partial"]);
        let tools_done: usize = self.rows.iter().map(|s| s.tools_done).sum();
        let hint = if self.open {
            "↑↓ Enter · x 取消 · Esc"
        } else {
            "Ctrl+A 看板"
        };
        let mut lines = Vec::new();
        if !(self.open && budget == 1) {
            let mut head = format!(
                "Agents · {} running",
                count(&["running"])
            );
            if self.queued > 0 {
                head.push_str(&format!(" · {} queued", self.queued));
            }
            head.push_str(&format!(" · {} done", count(&["done"])));
            if failed > 0 {
                head.push_str(&format!(" · {failed} failed"));
            }
            if tools_done > 0 {
                head.push_str(&format!(" · {tools_done} tools"));
            }
            lines.push(format!("{head}  [{hint}]"));
        }
        let detail = self.open && self.detail;
        let n = budget
            .saturating_sub(1 + usize::from(detail) * 2)
            .max(1)
            .min(if self.open { 10 } else { 3 });
        let start = if self.open {
            (self.selected + 1).saturating_sub(n)
        } else {
            0
        };
        let mut items: Vec<_> = self.rows.iter().enumerate().collect();
        if !self.open {
            items.sort_by_key(|(_, a)| a.status != "running");
        }
        for (pos, (i, a)) in items.into_iter().skip(start).take(n).enumerate() {
            let branch = if self.open && i == self.selected {
                "▶ "
            } else if pos + 1 == n.min(self.rows.len()) {
                "└─"
            } else {
                "├─"
            };
            let spin =
                ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"][((a.elapsed_secs * 10.) as usize) % 8];
            let status = if a.status == "running" {
                spin
            } else {
                a.status.as_str()
            };
            let phase = a.current_tool.as_deref().unwrap_or(a.phase.as_str());
            lines.push(format!(
                "{branch} {status} {}   {}   {phase}   {} tools · {:.1}s",
                a.role, a.model, a.tools_done, a.elapsed_secs
            ));
        }
        if detail && let Some(a) = self.rows.get(self.selected) {
            lines.push(format!("#{} · {} · {}", a.id, a.status, a.phase));
            let tail = a.tail.split_whitespace().collect::<Vec<_>>().join(" ");
            let offset = tail
                .grapheme_indices(true)
                .rev()
                .scan(0, |used, (i, g)| {
                    *used += g.width_cjk();
                    (*used <= width).then_some(i)
                })
                .last()
                .unwrap_or(tail.len());
            lines.push(tail[offset..].to_owned());
        }
        lines
            .into_iter()
            .take(budget)
            .map(|line| {
                inline_clip(&safe(&line).replace(['\n', '\t', '\r'], " "), width).to_owned()
            })
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unfinished_board_releases_draft_on_turn_end() {
        let mut state = State::default();
        state.insert("next prompt");
        state.board.update(vec![crate::engine::Snapshot {
            id: 7, role: "review".into(), model: "local".into(), phase: "tool".into(),
            current_tool: None, tools_done: 0, elapsed_secs: 1., status: "running".into(), tail: String::new(),
        }]);
        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        state.key(ctrl_a);
        state.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(state.board.cancel, Some(7));

        SessionPeer::None.finish_turn(&mut state, Vec::new());
        state.key(ctrl_a);
        assert_eq!(state.cursor, 0, "Ctrl+A should move to the start of the draft");
        assert_eq!(state.draft, "next prompt");
        assert!(state.board.rows.is_empty() && !state.board.active());
        assert_eq!(state.board.cancel, None);
    }

    #[test]
    fn successful_turn_keeps_finished_history_for_the_board() {
        let mut state = State::default();
        let done = crate::engine::Snapshot {
            id: 1, role: "review".into(), model: "local".into(), phase: "finished".into(),
            current_tool: None, tools_done: 1, elapsed_secs: 1., status: "done".into(), tail: String::new(),
        };
        let stale = crate::engine::Snapshot { id: 2, status: "running".into(), ..done.clone() };
        SessionPeer::None.finish_turn(&mut state, vec![stale, done.clone()]);
        assert!(!state.board.active());
        state.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(state.board.open);
        assert_eq!(state.board.rows, vec![done]);
    }

    fn tri09_snapshots() -> Vec<crate::engine::Snapshot> {
        (0..2)
            .map(|id| crate::engine::Snapshot {
                id,
                role: format!("review{id}"),
                model: "local".into(),
                phase: "tool".into(),
                current_tool: None,
                tools_done: 1,
                elapsed_secs: 1.,
                status: "running".into(),
                tail: String::new(),
            })
            .collect()
    }

    #[test]
    fn tri09_single_line_budget_keeps_selected_item_visible() {
        let mut state = State::default();
        state.board.update(tri09_snapshots());
        state.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        for (code, role) in [(KeyCode::Down, "review1"), (KeyCode::Up, "review0")] {
            state.key(KeyEvent::new(code, KeyModifiers::NONE));
            let lines = state.board.lines(80, 6);
            assert_eq!(lines.len(), 1, "budget is one line: {lines:?}");
            assert!(
                lines[0].contains("▶") && lines[0].contains(role),
                "{}",
                lines[0]
            );
        }
    }

    #[test]
    fn board_keys_and_inline_resize() {
        let mut state = State::default();
        state.board.update(
            (0..3)
                .map(|id| crate::engine::Snapshot {
                    id,
                    role: format!("review{id}"),
                    model: "local".into(),
                    phase: "tool".into(),
                    current_tool: Some("read_file".into()),
                    tools_done: 1,
                    elapsed_secs: 12.3,
                    status: "running".into(),
                    tail: "unsafe\x1b[2J tail".into(),
                })
                .collect(),
        );
        let mut out = Screen::new(Vec::new(), true);
        out.inline = true;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        state.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        state.key(key(KeyCode::Down));
        state.key(key(KeyCode::Enter));
        for w in [100, 17, 66] {
            draw_input_at(&mut out, &mut state, w, 18).unwrap();
            assert!(out.inline_row_widths.len() >= 6);
        }
        let bytes = String::from_utf8(out.writer).unwrap();
        assert!(
            bytes.contains("\r\x1b[?7lAgents · 3 running")
                && bytes.contains("#1 · running")
                && !bytes.contains("unsafe\x1b[2J")
        );
        state.key(key(KeyCode::Char('x')));
        assert_eq!(state.board.cancel, Some(1));
        state.key(key(KeyCode::Esc));
        assert!(!state.board.open);
    }

    /// FS-P2-G1-C03: on an idle board Ctrl+C closes the board like the mcp,
    /// permissions, connect, picker and search panels, and never reaches the
    /// double-Ctrl+C exit. A second Ctrl+C then behaves as plain idle.
    #[test]
    fn fs_p2_g1_c03_ctrl_c_closes_idle_board() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut state = State::default();
        state.board.update((0..2).map(|id| crate::engine::Snapshot {
            id,
            role: "review".into(),
            model: "local".into(),
            phase: "tool".into(),
            current_tool: None,
            tools_done: 0,
            elapsed_secs: 1.0,
            status: "done".into(),
            tail: String::new(),
        }).collect());
        state.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(state.board.open, "Ctrl+A opens the idle board");
        assert!(!state.has_modal_or_menu() || state.board.open);
        for _ in 0..3 {
            assert!(matches!(state.key(ctrl_c), Action::None), "Ctrl+C on the board must not exit");
            assert!(!state.board.open, "Ctrl+C closes the board");
            assert_eq!(state.last_ctrl_c_at, None, "a panel close never arms the exit timer");
            state.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
            assert!(state.board.open);
        }
        // With the board closed and nothing running, Ctrl+C is the idle path
        // again: the close never arms the timer, the next press does.
        state.key(ctrl_c);
        assert!(!state.board.open);
        assert_eq!(state.last_ctrl_c_at, None, "closing the board never arms the exit timer");
        assert!(matches!(state.key(ctrl_c), Action::None));
        assert!(state.last_ctrl_c_at.is_some(), "idle Ctrl+C arms the exit timer");
    }

    #[test]
    fn board_header_lists_failed_queued_and_tools() {
        let mut state = State::default();
        let row = |id: u64, status: &str, tools: usize| crate::engine::Snapshot {
            id,
            role: "review".into(),
            model: "local".into(),
            phase: "tool".into(),
            current_tool: None,
            tools_done: tools,
            elapsed_secs: 1.0,
            status: status.to_owned(),
            tail: String::new(),
        };
        state.board.update(vec![
            row(1, "running", 2),
            row(2, "done", 3),
            row(3, "failed", 1),
            row(4, "cancelled", 0),
            row(5, "error", 1),
        ]);
        assert!(state.board.set_queued(2));
        assert!(!state.board.set_queued(2));
        let lines = state.board.lines(100, 24);
        let head = strip_ansi_line(&lines[0]);
        assert!(head.contains("1 running"), "{head}");
        assert!(head.contains("2 queued") && head.contains("1 done"), "{head}");
        assert!(head.contains("3 failed"), "{head}");
        assert!(head.contains("7 tools"), "{head}");
        assert!(head.contains("Ctrl+A"), "{head}");
    }

    #[test]
    fn board_header_counts_partial_as_failed() {
        let mut b = Board { open: true, ..Default::default() };
        b.update(vec![crate::engine::Snapshot {
            id: 1,
            role: "qa".into(),
            model: "glm-5.4".into(),
            phase: "partial".into(),
            current_tool: None,
            tools_done: 2,
            elapsed_secs: 1.5,
            status: "partial".into(),
            tail: String::new(),
        }]);
        let lines = b.lines(100, 12);
        assert!(!lines.is_empty());
        assert!(lines[0].contains("1 failed"), "board header should count partial as failed: {}", lines[0]);
    }
}
