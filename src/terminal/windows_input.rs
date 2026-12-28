use super::{Event, KeyCode, KeyEventKind, KeyModifiers};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Guarded prompts fold a run of key presses that no key release answers into
/// `Event::Paste`. A markerless paste from ConPTY carries no release, a typed key does, so
/// wait this long past the last key event for one before calling the run a paste.
const RELEASE_WAIT: u64 = 200;
/// A sensitive prompt (the confirmation) waits longer for the release of a key that is being
/// held: a deliberate press can stay down a quarter of a second or more before it is let go.
/// The wait is bounded and restarts on each key event, so a missing release still folds.
const SENSITIVE_WAIT: u64 = 600;
/// Presses closer together than this arrived in one batch, so they are not typing even if a
/// release is reported for them.
const TYPED_GAP: u64 = 8;
/// The fastest a held key auto-repeats: presses of the same key closer than this are two
/// presses, not a repeat of the one held down.
const REPEAT_GAP: u64 = 30;
/// Presses kept for a typed run; a longer untyped run is pasted text.
const PRESS_CAP: usize = 256;

/// A run of key presses held while it waits for its releases. A guarded prompt keeps it
/// across ignored events (mouse, resize, focus) so a typed key is not decided before its
/// release arrives.
#[derive(Default)]
struct Run {
    text: String,
    presses: Vec<Event>,
    answered: Vec<bool>,
    multiline: bool,
    continuing: bool,
    pasted: bool,
    crowded: bool,
    truncated: bool,
    /// When the last distinct key was pressed, for spotting distinct keys read as one burst.
    burst_at: Option<Instant>,
    /// For each press, when it was last pressed down; a repeat moves only its own entry.
    held_at: Vec<Instant>,
}

impl Run {
    fn all_answered(&self) -> bool {
        !self.answered.is_empty() && self.answered.iter().all(|answered| *answered)
    }

    /// The index of a press of `code` still waiting for its release that a press at `at`
    /// auto-repeats. A repeat comes no faster than the keyboard can repeat; the press of an
    /// earlier key or of another key says nothing about it.
    fn repeat_of(&self, code: KeyCode, at: Instant) -> Option<usize> {
        self.presses.iter().enumerate().position(|(index, press)| {
            !self.answered[index]
                && matches!(press, Event::Key(key) if key.code == code)
                && at.saturating_duration_since(self.held_at[index])
                    >= Duration::from_millis(REPEAT_GAP)
        })
    }

    /// Whether the run's outcome is settled: it folds as a paste, comes out as typed keys,
    /// or is a lone key. A run still waiting for a release is not settled.
    fn decided(&self, guarded: bool, require_evidence: bool) -> bool {
        if !guarded
            || self.presses.is_empty()
            || self.pasted
            || self.continuing
            || self.crowded
            || self.truncated
            || self.all_answered()
        {
            return true;
        }
        self.presses.len() < 2 && (self.multiline || !require_evidence)
    }
}

/// Events the confirmation reader ignores: they do not answer a key.
fn ignored(event: &Event) -> bool {
    matches!(event, Event::Mouse(_) | Event::Resize(..) | Event::FocusGained | Event::FocusLost)
}

#[derive(Default)]
pub(super) struct Input {
    pending: VecDeque<Event>,
    held: Option<Run>,
    guarded: bool,
    require_evidence: bool,
    paste_until: Option<Instant>,
    trailing_cr: bool,
}

impl Input {
    pub(super) fn guard(&mut self, guarded: bool) {
        if guarded && !self.guarded {
            self.pending.clear();
        }
        if !guarded
            && self.guarded
            && let Some(run) = self.held.take()
        {
            // The prompt closed before the releases arrived: the run stays a paste.
            self.pending.push_back(Event::Paste(run.text));
        }
        self.guarded = guarded;
    }

    /// Whether a key that arrives alone also needs its release to count as typed.
    pub(super) fn require_evidence(&mut self, require: bool) {
        self.require_evidence = require;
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

    // ConPTY can strip paste markers and deliver each CR as VK_RETURN. A markerless paste is
    // synthesized as key presses without their releases, so in a guarded prompt a run is
    // typed only when every key in it answers a release of its own, the Enter included. Such
    // a run comes out one key at a time, however fast the typing was. Any unpaired key makes
    // the run mixed or a paste, and it folds into one `Event::Paste`. Keys read together
    // (pre-typed before the prompt) are not typing either, and a sensitive prompt asks for the
    // release of a key that arrives alone too, waiting longer for a held key's release and
    // reading a repeat of the same key as that held press only when it comes no faster than
    // the keyboard repeats. A run still waiting for a release is kept across ignored events
    // (mouse, resize, focus), which are handed over as they arrive.
    pub(super) fn read(
        &mut self,
        wait: u64,
        now: impl Fn() -> Instant,
        mut poll: impl FnMut(u64) -> std::io::Result<Option<Event>>,
    ) -> std::io::Result<Option<Event>> {
        if let Some(event) = self.pending.pop_front() {
            return Ok(Some(event));
        }
        fn answer(presses: &[Event], answered: &mut [bool], code: KeyCode) {
            for (index, press) in presses.iter().enumerate() {
                if !answered[index]
                    && let Event::Key(key) = press
                    && key.code == code
                {
                    answered[index] = true;
                    return;
                }
            }
        }
        let resuming = self.held.is_some();
        let mut run = self.held.take().unwrap_or_default();
        let mut deferred = None;
        let quiet = |run: &Run| -> u64 {
            let wait = if self.require_evidence { SENSITIVE_WAIT } else { RELEASE_WAIT };
            if run.pasted || run.continuing || run.crowded {
                50
            } else if run.presses.len() < 2 && !run.multiline {
                if self.require_evidence && !run.all_answered() {
                    wait
                } else {
                    50
                }
            } else if run.all_answered() {
                50
            } else {
                wait
            }
        };
        let mut timeout = if resuming && self.guarded { quiet(&run) } else { wait };
        while let Some(event) = poll(timeout)? {
            if run.presses.is_empty()
                && !run.multiline
                && !matches!(&event, Event::Key(k) if k.kind == KeyEventKind::Release)
            {
                run.continuing = self.paste_until.is_some_and(|until| now() < until);
            }
            let ch = match &event {
                Event::Paste(chunk) => {
                    run.multiline = true;
                    run.pasted = true;
                    // Two bytes per normalized newline plus an overflow sentinel.
                    let room = (2 * 65_536usize + 1).saturating_sub(run.text.len());
                    run.text.push_str(&chunk[..chunk.floor_char_boundary(room.min(chunk.len()))]);
                    timeout = 50;
                    continue;
                }
                Event::Key(key) if key.kind == KeyEventKind::Release => {
                    if self.guarded && !run.continuing && !run.pasted && !run.truncated {
                        answer(&run.presses, &mut run.answered, key.code);
                    }
                    if self.guarded && !run.presses.is_empty() {
                        timeout = quiet(&run);
                    }
                    continue;
                }
                Event::Key(key) => match key.code {
                    KeyCode::Enter
                        if key.kind == KeyEventKind::Press
                            && (key.modifiers.is_empty()
                                || key.modifiers == KeyModifiers::SHIFT) =>
                    {
                        '\r'
                    }
                    KeyCode::Char('j' | 'm') if key.modifiers == KeyModifiers::CONTROL => '\n',
                    // Only fold Ctrl+Enter into a newline when it arrives inside an active
                    // paste chunk; standalone or typed Ctrl+Enter is preserved as a modified
                    // Enter key so the terminal can route it to follow-up queueing.
                    KeyCode::Enter
                        if key.modifiers == KeyModifiers::CONTROL
                            && (run.pasted || run.continuing) =>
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
                        deferred = Some(event);
                        break;
                    }
                },
                _ => {
                    deferred = Some(event);
                    break;
                }
            };
            let at = now();
            if self.guarded
                && self.require_evidence
                && let Event::Key(key) = &event
                && let Some(index) = run.repeat_of(key.code, at)
            {
                // Auto-repeat of a key still held down: it keeps its place in the run, and
                // only its own repeat timestamp and the wait for its release move. It is not
                // a distinct key in a burst. Two downs closer than the keyboard can repeat
                // are two presses and stay unpaired.
                run.held_at[index] = at;
                timeout = quiet(&run);
                continue;
            }
            if self.guarded {
                if run.burst_at.is_some_and(|prev| {
                    at.saturating_duration_since(prev) < Duration::from_millis(TYPED_GAP)
                }) {
                    run.crowded = true;
                }
                run.burst_at = Some(at);
            }
            let newline = matches!(ch, '\r' | '\n');
            let burst = !run.presses.is_empty();
            if !burst {
                run.multiline |= run.continuing
                    || matches!(&event, Event::Key(k) if matches!(k.code, KeyCode::Char('\r' | '\n')));
            }
            run.multiline |= (newline && burst) || run.text.ends_with('\r') || ch == '\n';
            if run.text.len() <= 2 * 65_536 {
                run.text.push(ch);
            }
            if run.presses.len() < PRESS_CAP {
                run.presses.push(event);
                run.answered.push(false);
                run.held_at.push(at);
            } else {
                run.truncated = true;
            }
            timeout = if !self.guarded {
                if newline || run.multiline {
                    50
                } else if burst {
                    15
                } else {
                    0
                }
            } else {
                quiet(&run)
            };
        }
        let all_answered = run.all_answered();
        if deferred.as_ref().is_some_and(ignored)
            && !run.decided(self.guarded, self.require_evidence)
        {
            // An ignored event came ahead of the release: hand it over and keep the run,
            // still waiting for the release, for the next read.
            let event = deferred.take().unwrap();
            self.held = Some(run);
            return Ok(Some(event));
        }
        let typed = self.guarded
            && !run.pasted
            && !run.continuing
            && !run.crowded
            && !run.truncated
            && run.presses.len() >= 2
            && all_answered;
        if typed {
            let mut queue: VecDeque<Event> = run.presses.into_iter().collect();
            if let Some(event) = deferred {
                queue.push_back(event);
            }
            let first = queue.pop_front();
            self.pending = queue;
            return Ok(first);
        }
        let ambiguous = self.guarded
            && self.require_evidence
            && !run.pasted
            && !run.continuing
            && !run.crowded
            && !run.truncated
            && run.presses.len() == 1
            && !all_answered;
        if let Some(event) = deferred {
            self.pending.push_back(event);
        }
        if run.multiline || run.text.chars().nth(1).is_some() || ambiguous {
            if self.trailing_cr && run.text.starts_with('\n') && run.continuing {
                run.text.remove(0);
            }
            self.trailing_cr = run.text.ends_with('\r');
            self.paste_until = Some(now() + Duration::from_millis(120));
            Ok(Some(Event::Paste(run.text)))
        } else {
            Ok(run.presses.into_iter().next().or_else(|| self.pending.pop_front()))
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
        replay_with(guarded, false, events)
    }

    fn replay_with(
        guarded: bool,
        evidence: bool,
        events: impl IntoIterator<Item = (u64, Event)>,
    ) -> Vec<Event> {
        let mut input = Input::default();
        input.guard(guarded);
        input.require_evidence(evidence);
        let start = Instant::now();
        let ms = Cell::new(0);
        let mut events = events.into_iter().peekable();
        let mut out = vec![];
        while events.peek().is_some() || !input.pending.is_empty() || input.held.is_some() {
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

    fn release(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release))
    }

    // What a keyboard delivers: a press and its release `hold` ms later, one key every `step`.
    fn typed(text: &str, step: u64, hold: u64) -> Vec<(u64, Event)> {
        let mut events = Vec::new();
        let mut at = 0;
        for c in text.chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            events.push((at, key(code)));
            events.push((at + hold, release(code)));
            at += step;
        }
        events.sort_by_key(|(at, _)| *at);
        events
    }

    #[test]
    fn guarded_typed_confirmation_stays_individual_keys() {
        for (step, hold) in [(45, 80), (30, 60), (70, 100)] {
            assert_eq!(
                replay(true, typed("confirm\r", step, hold)),
                keys("confirm\r").collect::<Vec<_>>(),
                "step {step} hold {hold}"
            );
        }
    }

    #[test]
    fn guarded_markerless_paste_folds_even_when_records_trickle() {
        for step in [0, 20, 40] {
            for text in ["confirm\r", "confirm", "5\r", "12345"] {
                assert_eq!(
                    replay(true, keys(text).enumerate().map(|(n, e)| (n as u64 * step, e))),
                    [Event::Paste(text.into())],
                    "step {step} {text:?}"
                );
            }
        }
    }

    #[test]
    fn guarded_paste_stays_a_paste_when_another_key_releases() {
        let mut events: Vec<(u64, Event)> =
            keys("confirm\r").enumerate().map(|(n, e)| (n as u64 * 30, e)).collect();
        events.push((40, release(KeyCode::Char('x'))));
        events.sort_by_key(|(at, _)| *at);
        assert_eq!(replay(true, events), [Event::Paste("confirm\r".into())]);
    }

    #[test]
    fn guarded_keys_read_together_fold_as_a_paste_even_with_releases() {
        let mut events = Vec::new();
        for c in "confirm\r".chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            events.push((0, key(code)));
            events.push((0, release(code)));
        }
        assert_eq!(replay(true, events), [Event::Paste("confirm\r".into())]);
    }

    #[test]
    fn guarded_one_release_does_not_promote_a_paste() {
        for step in [0, 20, 40] {
            let mut events: Vec<(u64, Event)> =
                keys("confirm\r").enumerate().map(|(n, e)| (n as u64 * step, e)).collect();
            events.push((step / 2, release(KeyCode::Char('c'))));
            events.sort_by_key(|(at, _)| *at);
            assert_eq!(replay(true, events), [Event::Paste("confirm\r".into())], "step {step}");
        }
    }

    #[test]
    fn guarded_mixed_run_folds_into_a_paste() {
        // Typed letters with their releases, then a pasted Enter that has none.
        let mut events = typed("confirm", 45, 80);
        events.push((320, key(KeyCode::Enter)));
        events.sort_by_key(|(at, _)| *at);
        assert_eq!(replay(true, events), [Event::Paste("confirm\r".into())]);
        // One typed key without its release among the others.
        let mut missing = typed("confirm\r", 45, 80);
        missing.retain(|(_, event)| {
            !matches!(event, Event::Key(key) if key.code == KeyCode::Char('f') && key.kind == KeyEventKind::Release)
        });
        assert_eq!(replay(true, missing), [Event::Paste("confirm\r".into())]);
    }

    fn mouse() -> Event {
        Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Moved,
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn guarded_ignored_events_keep_waiting_for_the_release() {
        let enter = key(KeyCode::Enter);
        let resize = Event::Resize(80, 24);
        assert_eq!(
            replay_with(
                true,
                true,
                [(0, enter.clone()), (50, resize.clone()), (80, release(KeyCode::Enter))]
            ),
            [resize.clone(), enter.clone()]
        );
        assert_eq!(
            replay_with(
                true,
                true,
                [
                    (0, enter.clone()),
                    (30, mouse()),
                    (60, Event::FocusLost),
                    (90, resize.clone()),
                    (120, release(KeyCode::Enter))
                ]
            ),
            [mouse(), Event::FocusLost, resize.clone(), enter.clone()]
        );
        // A release that never comes: the ignored events pass, then the Enter folds.
        assert_eq!(
            replay_with(true, true, [(0, enter), (50, mouse())]),
            [mouse(), Event::Paste("\r".into())]
        );
        // A typed word with an ignored event between a press and its release stays typed.
        let mut events = typed("co", 40, 70);
        events.push((50, mouse()));
        events.sort_by_key(|(at, _)| *at);
        assert_eq!(
            replay_with(true, true, events),
            [mouse(), key(KeyCode::Char('c')), key(KeyCode::Char('o'))]
        );
    }

    #[test]
    fn guarded_other_callers_do_not_hold_a_lone_key_across_events() {
        let five = key(KeyCode::Char('5'));
        let resize = Event::Resize(80, 24);
        assert_eq!(replay(true, [(0, five.clone()), (20, resize.clone())]), [five, resize]);
    }

    #[test]
    fn guarded_other_callers_keep_their_release_wait() {
        // A pasted answer in a normal guarded prompt folds after 200 ms, before a mouse move
        // at 300 ms, which then follows it.
        let m = mouse();
        assert_eq!(
            replay(
                true,
                [(0, key(KeyCode::Char('1'))), (20, key(KeyCode::Enter)), (300, m.clone())]
            ),
            [Event::Paste("1\r".into()), m]
        );
    }

    #[test]
    fn sensitive_confirmation_waits_for_a_held_enter() {
        let enter = key(KeyCode::Enter);
        // A deliberate Enter held for a quarter of a second in quiet still confirms.
        assert_eq!(
            replay_with(true, true, [(0, enter.clone()), (250, release(KeyCode::Enter))]),
            [enter.clone()]
        );
        // A fast typed word whose Enter is held 250 ms before its release confirms too.
        let mut events = typed("confirm", 45, 80);
        events.push((320, enter.clone()));
        events.push((570, release(KeyCode::Enter)));
        events.sort_by_key(|(at, _)| *at);
        assert_eq!(replay_with(true, true, events), keys("confirm\r").collect::<Vec<_>>());
        // Auto-repeat while Enter stays down is the same press, and one release confirms it.
        let mut held = vec![(0, enter.clone())];
        for at in (300..=600).step_by(32) {
            held.push((at, enter.clone()));
        }
        held.push((610, release(KeyCode::Enter)));
        assert_eq!(replay_with(true, true, held), [enter.clone()]);
        // Repeats that end without a release still fold as one pasted Enter.
        let mut stuck = vec![(0, enter.clone())];
        for at in (300..=500).step_by(32) {
            stuck.push((at, enter.clone()));
        }
        assert_eq!(replay_with(true, true, stuck), [Event::Paste("\r".into())]);
        // No release at all: bounded, folds as one pasted Enter, never a key on the down.
        assert_eq!(replay_with(true, true, [(0, enter)]), [Event::Paste("\r".into())]);
    }

    #[test]
    fn sensitive_confirmation_rejects_two_immediate_downs() {
        let enter = key(KeyCode::Enter);
        // Two downs of the same key too close to be a repeat, then one release: they stay
        // two presses and fold as a pasted pair, never a typed Enter.
        for gap in [0, 3, 5, 20] {
            assert_eq!(
                replay_with(
                    true,
                    true,
                    [
                        (0, enter.clone()),
                        (gap, enter.clone()),
                        (gap + 40, release(KeyCode::Enter))
                    ]
                ),
                [Event::Paste("\r\r".into())],
                "gap {gap}"
            );
        }
        // Delayed repeats of a held Enter stay valid and confirm on their one release.
        let mut held = vec![(0, enter.clone())];
        for at in (300..=500).step_by(33) {
            held.push((at, enter.clone()));
        }
        held.push((530, release(KeyCode::Enter)));
        assert_eq!(replay_with(true, true, held), [enter]);
    }

    #[test]
    fn sensitive_confirmation_keeps_a_held_repeat_before_enter() {
        let mut events = typed("confirm", 45, 80);
        // 'm' stays held: drop its release, let it repeat 300 ms after the down, and press
        // Enter 5 ms after the repeat; both are released afterwards.
        events.retain(|(_, event)| {
            !matches!(event, Event::Key(key) if key.code == KeyCode::Char('m') && key.kind == KeyEventKind::Release)
        });
        events.extend([
            (570, key(KeyCode::Char('m'))),
            (575, key(KeyCode::Enter)),
            (640, release(KeyCode::Char('m'))),
            (650, release(KeyCode::Enter)),
        ]);
        events.sort_by_key(|(at, _)| *at);
        assert_eq!(replay_with(true, true, events), keys("confirm\r").collect::<Vec<_>>());
    }

    #[test]
    fn sensitive_confirmation_needs_each_keys_release() {
        let enter = key(KeyCode::Enter);
        assert_eq!(
            replay_with(true, true, [(0, enter.clone()), (80, release(KeyCode::Enter))]),
            [enter.clone()]
        );
        assert_eq!(replay_with(true, true, [(0, enter)]), [Event::Paste("\r".into())]);
        // Other guarded prompts keep their lone key at once.
        let five = key(KeyCode::Char('5'));
        assert_eq!(replay(true, [(0, five.clone())]), [five]);
        // A slow word whose keys each carry their release stays individual.
        let mut slow = Vec::new();
        let mut at = 0;
        for c in "confirm\r".chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            slow.push((at, key(code)));
            slow.push((at + 40, release(code)));
            at += 150;
        }
        assert_eq!(replay_with(true, true, slow), keys("confirm\r").collect::<Vec<_>>());
    }

    #[test]
    fn unguarded_ordinary_typing_keeps_its_keys() {
        assert_eq!(replay(false, typed("hi\r", 80, 60)), keys("hi\r").collect::<Vec<_>>());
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

    #[test]
    fn steering_windows_conpty_preserves_alt_ctrl_shift_enter_and_guards_multiline_paste() {
        let alt_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        let ctrl_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        let shift_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));

        // Standalone modified Enter keys must pass through untouched for follow-up / newline.
        assert_eq!(replay(false, [(0, alt_enter.clone())]), [alt_enter.clone()]);
        assert_eq!(replay(false, [(0, ctrl_enter.clone())]), [ctrl_enter.clone()]);
        assert_eq!(replay(false, [(0, shift_enter.clone())]), [shift_enter.clone()]);

        // Typed text followed immediately by Ctrl+Enter or Alt+Enter preserves the modified Enter.
        let out_ctrl = replay(
            false,
            [
                (0, key(KeyCode::Char('h'))),
                (50, key(KeyCode::Char('i'))),
                (100, ctrl_enter.clone()),
            ],
        );
        assert_eq!(out_ctrl.last(), Some(&ctrl_enter));

        let out_alt = replay(
            false,
            [
                (0, key(KeyCode::Char('g'))),
                (50, key(KeyCode::Char('o'))),
                (100, alt_enter.clone()),
            ],
        );
        assert_eq!(out_alt.last(), Some(&alt_enter));

        // ConPTY markerless multi-line paste with \r must fold into Event::Paste and NEVER emit Enter.
        let paste = replay(false, keys("line one\rline two\r").map(|e| (0, e)));
        assert_eq!(paste, [Event::Paste("line one\rline two\r".into())]);
        assert!(paste.iter().all(|e| !matches!(e, Event::Key(k) if k.code == KeyCode::Enter)));
    }
}
