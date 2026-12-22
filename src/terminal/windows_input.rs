use super::{Event, KeyCode, KeyEventKind, KeyModifiers};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Input {
    pending: Option<Event>,
    guarded: bool,
    paste_until: Option<Instant>,
    trailing_cr: bool,
}

impl Input {
    pub(super) fn guard(&mut self, guarded: bool) {
        if guarded && !self.guarded {
            self.pending = None;
        }
        self.guarded = guarded;
    }

    #[cfg(windows)]
    pub(super) fn next(&mut self, wait: u64) -> std::io::Result<Option<Event>> {
        use crossterm::event;
        self.read(wait, Instant::now, |ms| {
            if event::poll(Duration::from_millis(ms))? {
                event::read().map(Some)
            } else {
                Ok(None)
            }
        })
    }

    // ConPTY can strip paste markers and deliver each CR as VK_RETURN.
    fn read(
        &mut self,
        wait: u64,
        now: impl Fn() -> Instant,
        mut poll: impl FnMut(u64) -> std::io::Result<Option<Event>>,
    ) -> std::io::Result<Option<Event>> {
        if self.pending.is_some() {
            return Ok(self.pending.take());
        }
        let mut text = String::new();
        let mut first = None;
        let mut multiline = false;
        let mut continuing = false;
        let mut timeout = wait;
        while let Some(event) = poll(timeout)? {
            if first.is_none()
                && !multiline
                && !matches!(&event, Event::Key(k) if k.kind == KeyEventKind::Release)
            {
                continuing = self.paste_until.is_some_and(|until| now() < until);
            }
            let ch = match &event {
                Event::Paste(chunk) => {
                    multiline = true;
                    // Two bytes per normalized newline plus an overflow sentinel.
                    let room = (2 * 65_536usize + 1).saturating_sub(text.len());
                    text.push_str(&chunk[..chunk.floor_char_boundary(room.min(chunk.len()))]);
                    timeout = 50;
                    continue;
                }
                Event::Key(key) if key.kind == KeyEventKind::Release => continue,
                Event::Key(key) => match key.code {
                    KeyCode::Enter
                        if key.kind == KeyEventKind::Press
                            && (key.modifiers.is_empty()
                                || key.modifiers == KeyModifiers::SHIFT) =>
                    {
                        '\r'
                    }
                    KeyCode::Enter | KeyCode::Char('j' | 'm')
                        if key.modifiers == KeyModifiers::CONTROL =>
                    {
                        '\n'
                    }
                    KeyCode::Char(c @ ('\r' | '\n' | '\t')) => c,
                    KeyCode::Char(c)
                        if !c.is_control()
                            && !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        c
                    }
                    KeyCode::Tab if key.modifiers.is_empty() => '\t',
                    _ => {
                        self.pending = Some(event);
                        break;
                    }
                },
                _ => {
                    self.pending = Some(event);
                    break;
                }
            };
            let newline = matches!(ch, '\r' | '\n');
            let burst = first.is_some();
            if !burst {
                multiline |= continuing
                    || matches!(&event, Event::Key(k) if matches!(k.code, KeyCode::Char('\r' | '\n')));
                first = Some(event);
            }
            multiline |= (newline && burst) || text.ends_with('\r') || ch == '\n';
            if text.len() <= 2 * 65_536 {
                text.push(ch);
            }
            timeout = if self.guarded || newline || multiline {
                50
            } else if burst {
                15
            } else {
                0
            };
        }
        if multiline || text.chars().nth(1).is_some() {
            if self.trailing_cr && text.starts_with('\n') && continuing {
                text.remove(0);
            }
            self.trailing_cr = text.ends_with('\r');
            self.paste_until = Some(now() + Duration::from_millis(120));
            Ok(Some(Event::Paste(text)))
        } else {
            Ok(first.or_else(|| self.pending.take()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use std::cell::Cell;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn keys(text: &str) -> impl Iterator<Item = Event> + '_ {
        text.chars().map(|c| {
            key(if c == '\r' {
                KeyCode::Enter
            } else {
                KeyCode::Char(c)
            })
        })
    }

    // Absolute arrival times let a gap span multiple reads without sleeping.
    fn replay(guarded: bool, events: impl IntoIterator<Item = (u64, Event)>) -> Vec<Event> {
        let mut input = Input::default();
        input.guard(guarded);
        let start = Instant::now();
        let ms = Cell::new(0);
        let mut events = events.into_iter().peekable();
        let mut out = vec![];
        while events.peek().is_some() || input.pending.is_some() {
            let event = input
                .read(
                    500,
                    || start + Duration::from_millis(ms.get()),
                    |wait| {
                        let end = ms.get() + wait;
                        if let Some((at, event)) = events.next_if(|(at, _)| *at <= end) {
                            ms.set(at.max(ms.get()));
                            Ok(Some(event))
                        } else {
                            ms.set(end);
                            Ok(None)
                        }
                    },
                )
                .unwrap();
            out.extend(event);
        }
        out
    }

    #[test]
    fn chunked_chinese_crlf_only_inserts_paste() {
        let mut events = Vec::new();
        let mut expected = String::new();
        let mut at = 0;
        for n in 1..=15 {
            let line = format!("第{n}行：丰收农场智能体平台\r\n");
            expected.push_str(&line);
            for event in keys(&line) {
                if event == key(KeyCode::Char('\n')) && n == 8 {
                    at += 80;
                }
                events.push((at, event));
            }
            at += [30, 40, 80][n % 3];
        }
        let out = replay(false, events);
        assert!(out.len() > 1);
        let mut state = super::super::State::default();
        for event in out {
            let Event::Paste(text) = event else {
                panic!("unexpected {event:?}")
            };
            state.insert(&text);
        }
        assert_eq!(state.draft, expected.replace("\r\n", "\n"));
    }

    #[test]
    fn trailing_enter_stays_in_draft_even_after_a_gap() {
        for ending in ["\r", "\r\n", "\n"] {
            for gap in [0, 12, 80] {
                let out = replay(
                    false,
                    keys("周报")
                        .map(|e| (0, e))
                        .chain(keys(ending).map(|e| (gap, e))),
                );
                let mut pasted = String::new();
                for event in out {
                    let Event::Paste(s) = event else {
                        panic!("unexpected {event:?}")
                    };
                    pasted.push_str(&s);
                }
                assert_eq!(pasted, format!("周报{ending}"));
            }
        }
    }

    #[test]
    fn paste_cannot_submit_a_following_command_or_approval() {
        let text = "周报\r\r/exit\r5\r";
        assert_eq!(
            replay(false, keys(text).map(|e| (0, e))),
            [Event::Paste(text.into())]
        );
    }

    #[test]
    fn approval_and_confirmation_require_individual_keys() {
        for text in ["5\r", "confirm\r", "12345"] {
            assert_eq!(
                replay(
                    true,
                    keys(text).enumerate().map(|(n, e)| (n as u64 * 40, e))
                ),
                [Event::Paste(text.into())]
            );
        }
        let single = key(KeyCode::Char('5'));
        assert_eq!(replay(true, [(0, single.clone())]), [single]);
    }

    #[test]
    fn normal_send_and_shortcuts_are_not_swallowed() {
        let a = key(KeyCode::Char('a'));
        let enter = key(KeyCode::Enter);
        let esc = key(KeyCode::Esc);
        assert_eq!(
            replay(
                false,
                [(0, a.clone()), (150, enter.clone()), (220, esc.clone())]
            ),
            [a, enter.clone(), esc.clone()]
        );
        assert_eq!(
            replay(
                false,
                [
                    (0, Event::Paste("好".into())),
                    (200, enter.clone()),
                    (201, esc.clone())
                ]
            ),
            [Event::Paste("好".into()), enter, esc]
        );
    }

    #[test]
    fn mixed_windows_whitespace_and_native_chunks_merge() {
        let ctrl = |code| Event::Key(KeyEvent::new(code, KeyModifiers::CONTROL));
        let events = [
            key(KeyCode::Char('甲')),
            key(KeyCode::Enter),
            Event::Paste("乙".into()),
            key(KeyCode::Char('\r')),
            key(KeyCode::Char('\n')),
            key(KeyCode::Char('\t')),
            key(KeyCode::Tab),
            ctrl(KeyCode::Char('j')),
            ctrl(KeyCode::Char('m')),
            ctrl(KeyCode::Enter),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
        ];
        assert_eq!(
            replay(false, events.into_iter().map(|e| (0, e))),
            [Event::Paste("甲\r乙\r\n\t\t\n\n\n\r".into())]
        );
    }
}
