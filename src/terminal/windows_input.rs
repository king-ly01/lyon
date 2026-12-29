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
/// The longest a guarded run waits for releases at all, from its first press: a stream of
/// events (repeats of a held key, releases that answer nothing, a slow markerless paste)
/// can keep re-arming the per-event wait, and the prompt must still settle. A run cut off
/// here is one whose keys never all answered, so it folds as a paste and the prompt cancels.
const RUN_DEADLINE: u64 = 3000;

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
    continuation_inferred: bool,
    pasted: bool,
    crowded: bool,
    truncated: bool,
    /// Plain draft Enter presses provisionally read as auto-repeat; kept as text
    /// unless a release of the original press proves they were a held key.
    tentative_enters: usize,
    /// When the last distinct key was pressed, for spotting distinct keys read as one burst.
    burst_at: Option<Instant>,
    /// For each press, when it was last pressed down; a repeat moves only its own entry.
    held_at: Vec<Instant>,
    /// When the run stops waiting for releases, however many events keep arriving.
    deadline: Option<Instant>,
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
    fn decided(&self, guarded: bool, require_evidence: bool, at: Instant) -> bool {
        if !guarded {
            return self.draft_enter_index(at).is_none();
        }
        if self.presses.is_empty()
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

    /// Structure of a draft run whose trailing keyboard Enter can be split from the
    /// inferred single-line burst (or continuation chunk) before it. Returns the Enter
    /// press index and the text before its `\r`.
    fn draft_enter_prefix(&self) -> Option<(usize, &str)> {
        if self.pasted || self.truncated {
            return None;
        }
        if self.continuing && !self.continuation_inferred {
            return None;
        }
        let index = self.presses.len().checked_sub(1)?;
        let Event::Key(key) = &self.presses[index] else {
            return None;
        };
        if key.kind != KeyEventKind::Press
            || key.code != KeyCode::Enter
            || !key.modifiers.is_empty()
        {
            return None;
        }
        let prefix = self.text.strip_suffix('\r')?;
        if prefix.contains(['\r', '\n']) {
            return None;
        }
        if prefix.is_empty() && !self.continuing && !self.multiline {
            return None;
        }
        Some((index, prefix))
    }

    /// Index of a trailing plain Enter still waiting inside its bounded release window.
    fn draft_enter_index(&self, at: Instant) -> Option<usize> {
        let (index, _) = self.draft_enter_prefix()?;
        if self.answered.get(index).copied().unwrap_or(false) {
            return None;
        }
        let deadline = self.held_at[index] + Duration::from_millis(RELEASE_WAIT);
        (at <= deadline).then_some(index)
    }

    /// Trailing draft Enter with release evidence, ready to become a queued key.
    fn draft_enter_submit(&self) -> Option<(usize, String)> {
        let (index, prefix) = self.draft_enter_prefix()?;
        self.answered
            .get(index)
            .copied()
            .unwrap_or(false)
            .then(|| (index, prefix.to_owned()))
    }

    fn answer_draft_enter(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        at: Instant,
    ) -> bool {
        if code != KeyCode::Enter || !modifiers.is_empty() {
            return false;
        }
        let Some((index, _)) = self.draft_enter_prefix() else {
            return false;
        };
        if self.answered[index]
            || at > self.held_at[index] + Duration::from_millis(RELEASE_WAIT)
        {
            return false;
        }
        self.answered[index] = true;
        self.tentative_enters = 0;
        true
    }

    /// Hold an auto-repeat of a draft Enter aside without moving the release deadline:
    /// a release collapses it onto the original press, while a release-less burst keeps
    /// every spaced Enter as text once the absolute deadline settles the run.
    fn repeat_draft_enter(&mut self, code: KeyCode, modifiers: KeyModifiers, at: Instant) -> bool {
        if code != KeyCode::Enter || !modifiers.is_empty() {
            return false;
        }
        let Some((index, _)) = self.draft_enter_prefix() else {
            return false;
        };
        if self.answered[index]
            || at.saturating_duration_since(self.held_at[index])
                < Duration::from_millis(REPEAT_GAP)
        {
            return false;
        }
        self.tentative_enters = self.tentative_enters.saturating_add(1);
        true
    }

    fn materialize_tentative_enters(&mut self) {
        if self.tentative_enters == 0 {
            return;
        }
        let room = (2 * 65_536usize + 1).saturating_sub(self.text.len());
        let added = self.tentative_enters.min(room);
        for _ in 0..added {
            self.text.push('\r');
        }
        if added < self.tentative_enters {
            self.truncated = true;
        }
        self.tentative_enters = 0;
        self.multiline = true;
    }
}

/// Events the confirmation reader ignores: they do not answer a key.
fn ignored(event: &Event) -> bool {
    matches!(event, Event::Mouse(_) | Event::Resize(..) | Event::FocusGained | Event::FocusLost)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Continuation {
    /// A plain single-line unpaired key burst, eligible for a following physical
    /// Enter press/release to be split off as a queued key.
    Inferred,
    /// Explicit paste or multiline text; a following Enter is paste content only.
    Paste,
}

#[derive(Default)]
pub(super) struct Input {
    pending: VecDeque<Event>,
    held: Option<Run>,
    guarded: bool,
    require_evidence: bool,
    paste_until: Option<(Instant, Continuation)>,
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
        // How long to wait for the next event of a guarded run. While any press is still
        // unanswered the full release wait holds, whatever the press count: a queued press
        // never shortens the wait for the releases already owed ([WIN-P0-3]). Only a run
        // that owes nothing (all answered), or one already folding (paste, continuing,
        // crowded), settles quickly; the run deadline bounds the total.
        let quiet = |run: &Run| -> u64 {
            let wait = if self.require_evidence { SENSITIVE_WAIT } else { RELEASE_WAIT };
            if run.pasted || run.continuing {
                50
            } else if run.crowded {
                // [WIN-P0-3] Keys queued less than 8 ms apart still owe their releases: the
                // batch settles quickly only once every key of it has answered.
                if run.all_answered() { 50 } else { wait }
            } else if run.presses.is_empty() || run.all_answered() {
                50
            } else {
                wait
            }
        };
        let mut timeout = if resuming && self.guarded { quiet(&run) } else { wait };
        loop {
            if self.guarded && let Some(deadline) = run.deadline {
                let remaining = deadline.saturating_duration_since(now());
                if remaining.is_zero() {
                    break;
                }
                timeout = timeout.min(remaining.as_millis() as u64);
            } else if !self.guarded {
                let at = now();
                if let Some(index) = run.draft_enter_index(at) {
                    let deadline = run.held_at[index] + Duration::from_millis(RELEASE_WAIT);
                    let remaining = deadline.saturating_duration_since(at);
                    if remaining.is_zero() {
                        break;
                    }
                    timeout = timeout.min(remaining.as_millis() as u64);
                }
            }
            let Some(event) = poll(timeout)? else { break };
            if run.presses.is_empty()
                && !run.multiline
                && !matches!(&event, Event::Key(k) if k.kind == KeyEventKind::Release)
            {
                run.continuing = false;
                run.continuation_inferred = false;
                if let Some((until, continuation)) = self.paste_until
                    && now() < until
                {
                    run.continuing = true;
                    run.continuation_inferred = continuation == Continuation::Inferred;
                }
            }
            let ch = match &event {
                Event::Paste(chunk) => {
                    run.multiline = true;
                    run.pasted = true;
                    // Two bytes per normalized newline plus an overflow sentinel.
                    run.materialize_tentative_enters();
                    let room = (2 * 65_536usize + 1).saturating_sub(run.text.len());
                    run.text.push_str(&chunk[..chunk.floor_char_boundary(room.min(chunk.len()))]);
                    timeout = 50;
                    continue;
                }
                Event::Key(key) if key.kind == KeyEventKind::Release => {
                    // [WIN-P0-2] A release is a key event of the run too: a stream of only
                    // releases (none answering a press) must still meet the run deadline,
                    // so it is stamped here exactly as a press is below.
                    if self.guarded {
                        run.deadline.get_or_insert_with(|| now() + Duration::from_millis(RUN_DEADLINE));
                    }
                    if self.guarded && !run.continuing && !run.pasted && !run.truncated {
                        answer(&run.presses, &mut run.answered, key.code);
                    }
                    if self.guarded {
                        timeout = quiet(&run);
                    } else if run.answer_draft_enter(key.code, key.modifiers, now()) {
                        timeout = 0;
                    }
                    continue;
                }
                Event::Key(key) => match key.code {
                    KeyCode::Enter
                        if key.kind == KeyEventKind::Press
                            && key.modifiers == KeyModifiers::SHIFT
                            && run.continuing =>
                    {
                        deferred = Some(event);
                        break;
                    }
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
                            && run.pasted =>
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
            if !self.guarded
                && let Event::Key(key) = &event
                && key.kind == KeyEventKind::Press
                && run.repeat_draft_enter(key.code, key.modifiers, at)
            {
                timeout = RELEASE_WAIT;
                continue;
            }
            if self.guarded {
                run.deadline.get_or_insert_with(|| at + Duration::from_millis(RUN_DEADLINE));
            }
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
            // A spaced repeat of a draft Enter is already text: it must stay in
            // front of whatever arrives after it, not pile up at the end.
            run.materialize_tentative_enters();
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
                if run.draft_enter_submit().is_some() {
                    0
                } else if run.draft_enter_prefix().is_some()
                    && run.answered.last().copied() == Some(false)
                {
                    RELEASE_WAIT
                } else if newline || run.multiline {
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
            && !run.decided(self.guarded, self.require_evidence, now())
        {
            // An ignored event came ahead of the release: hand it over and keep the run,
            // still waiting for the release, for the next read.
            let event = deferred.take().unwrap();
            self.held = Some(run);
            return Ok(Some(event));
        }
        if !self.guarded
            && let Some((index, prefix)) = run.draft_enter_submit()
        {
            // [WIN-P1-1] IME commit keys arrive without releases, then a physical Enter
            // press/release. Keep the burst as draft text and preserve Enter as a queued
            // key so ordinary draft input submits once; release-less markerless paste
            // stays folded at the conservative branch below.
            let enter = run.presses.remove(index);
            self.paste_until = None;
            self.trailing_cr = false;
            if prefix.is_empty() {
                if let Some(event) = deferred {
                    self.pending.push_back(event);
                }
                return Ok(Some(enter));
            }
            self.pending.push_back(enter);
            if let Some(event) = deferred {
                self.pending.push_back(event);
            }
            return Ok(Some(Event::Paste(prefix)));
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
        run.materialize_tentative_enters();
        if run.multiline || run.text.chars().nth(1).is_some() || ambiguous {
            if self.trailing_cr && run.text.starts_with('\n') && run.continuing {
                run.text.remove(0);
            }
            self.trailing_cr = run.text.ends_with('\r');
            let inferred = !run.pasted
                && !(run.continuing && !run.continuation_inferred)
                && !run.text.contains(['\r', '\n']);
            let continuation = if inferred {
                Continuation::Inferred
            } else {
                Continuation::Paste
            };
            self.paste_until = Some((now() + Duration::from_millis(120), continuation));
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

    /// Drives one `read` to its first answer and returns it with the simulated clock then:
    /// how long the prompt waited before settling the run in front of it.
    fn first_answer_at(guarded: bool, evidence: bool, events: Vec<(u64, Event)>) -> (Option<Event>, u64) {
        let mut input = Input::default();
        input.guard(guarded);
        input.require_evidence(evidence);
        let start = Instant::now();
        let ms = Cell::new(0);
        let mut events = events.into_iter().peekable();
        let answer = input
            .read(
                500,
                || start + Duration::from_millis(ms.get()),
                |wait| {
                    let end = ms.get() + wait;
                    match events.next_if(|(at, _)| *at <= end) {
                        Some((at, event)) => {
                            ms.set(at.max(ms.get()));
                            Ok(Some(event))
                        }
                        None => {
                            ms.set(end);
                            Ok(None)
                        }
                    }
                },
            )
            .unwrap();
        (answer, ms.get())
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

    fn draft_outcome(out: &[Event]) -> (String, Vec<String>) {
        let mut draft = String::new();
        let mut submitted = Vec::new();
        for event in out {
            match event {
                Event::Paste(text) => draft.push_str(text),
                Event::Key(k)
                    if k.kind == KeyEventKind::Press
                        && k.modifiers.is_empty()
                        && let KeyCode::Char(c) = k.code =>
                {
                    draft.push(c);
                }
                Event::Key(k)
                    if k.kind == KeyEventKind::Press
                        && k.code == KeyCode::Enter
                        && k.modifiers.is_empty() =>
                {
                    submitted.push(std::mem::take(&mut draft));
                }
                Event::Key(_)
                | Event::Mouse(_)
                | Event::Resize(..)
                | Event::FocusGained
                | Event::FocusLost => {}
            }
        }
        (draft, submitted)
    }

    #[test]
    fn win_p1_1_ime_commit_and_physical_enter_submits_exact_draft_once() {
        for commit in ["a", "好", "周报", "张三 abc 123", "混合输入 abc"] {
            for offset in [0, 12, 15, 50, 80, 119, 120, 121] {
                for hold in [0, 12, 60, 121] {
                    let mut events: Vec<(u64, Event)> =
                        keys(commit).map(|event| (0, event)).collect();
                    events.push((offset, key(KeyCode::Enter)));
                    events.push((offset + hold, release(KeyCode::Enter)));
                    let out = replay(false, events);
                    assert_eq!(
                        draft_outcome(&out),
                        (String::new(), vec![commit.to_string()]),
                        "commit {commit:?} offset {offset} hold {hold} out {out:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn win_p1_1_release_window_is_bounded_and_ambiguous_paste_stays_in_draft() {
        let commit: Vec<(u64, Event)> = keys("周报").map(|event| (0, event)).collect();
        let mut exact = commit.clone();
        exact.extend([(50, key(KeyCode::Enter)), (250, release(KeyCode::Enter))]);
        assert_eq!(
            draft_outcome(&replay(false, exact)),
            (String::new(), vec!["周报".to_string()])
        );

        let mut late = commit.clone();
        late.extend([(50, key(KeyCode::Enter)), (251, release(KeyCode::Enter))]);
        let out = replay(false, late);
        assert_eq!(
            draft_outcome(&out),
            ("周报\r".to_string(), vec![]),
            "late release must stay markerless paste: {out:?}"
        );
        assert!(!out.iter().any(|event| matches!(
            event,
            Event::Key(k) if k.code == KeyCode::Enter && k.kind == KeyEventKind::Press
        )));

        for commit in ["a", "周报"] {
            let events: Vec<(u64, Event)> = keys(&format!("{commit}\r"))
                .map(|event| (0, event))
                .collect();
            assert_eq!(
                draft_outcome(&replay(false, events)),
                (format!("{commit}\r"), vec![]),
                "release-less paste must stay draft"
            );
        }
    }

    #[test]
    fn win_p1_1_resize_focus_and_cancel_preserve_pending_enter_evidence() {
        let mut events: Vec<(u64, Event)> = keys("周报").map(|event| (0, event)).collect();
        events.extend([
            (20, key(KeyCode::Enter)),
            (30, Event::Resize(80, 24)),
            (40, Event::FocusLost),
            (50, Event::FocusGained),
            (70, release(KeyCode::Enter)),
        ]);
        let out = replay(false, events);
        assert!(out.iter().any(|event| matches!(event, Event::Resize(80, 24))));
        assert!(out.iter().any(|event| matches!(event, Event::FocusGained)));
        assert_eq!(draft_outcome(&out), (String::new(), vec!["周报".into()]));

        let mut cancelled: Vec<(u64, Event)> = keys("周报").map(|event| (0, event)).collect();
        cancelled.extend([(20, key(KeyCode::Enter)), (40, key(KeyCode::Esc))]);
        let out = replay(false, cancelled);
        assert!(out.iter().any(|event| matches!(
            event,
            Event::Key(k) if k.code == KeyCode::Esc && k.kind == KeyEventKind::Press
        )));
        assert_eq!(draft_outcome(&out), ("周报\r".into(), vec![]));
    }

    #[test]
    fn win_p1_1_held_enter_repeat_and_modified_enter_never_double_submit() {
        let mut held: Vec<(u64, Event)> = keys("周报").map(|event| (0, event)).collect();
        held.extend([
            (20, key(KeyCode::Enter)),
            (60, key(KeyCode::Enter)),
            (90, key(KeyCode::Enter)),
            (120, key(KeyCode::Enter)),
            (150, release(KeyCode::Enter)),
        ]);
        let out = replay(false, held);
        assert_eq!(draft_outcome(&out), (String::new(), vec!["周报".into()]));
        assert_eq!(
            out.iter()
                .filter(|event| matches!(event, Event::Key(k) if k.code == KeyCode::Enter))
                .count(),
            1
        );

        for modifiers in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SHIFT,
        ] {
            let modified = Event::Key(KeyEvent::new(KeyCode::Enter, modifiers));
            let with_release = Event::Key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                modifiers,
                KeyEventKind::Release,
            ));
            for at in [40, 80, 120, 200] {
                let mut events: Vec<(u64, Event)> = keys("周报").map(|event| (0, event)).collect();
                events.extend([(at, modified.clone()), (at + 60, with_release.clone())]);
                let out = replay(false, events);
                let (_, submitted) = draft_outcome(&out);
                assert!(
                    submitted.is_empty(),
                    "{modifiers:?} at {at} ms must not submit: {out:?}"
                );
                assert!(out.iter().any(|event| matches!(
                    event,
                    Event::Key(k) if k.code == KeyCode::Enter && k.modifiers == modifiers
                )), "{modifiers:?} at {at} ms must stay a modified key: {out:?}");
                assert!(
                    !out.iter().any(|event| matches!(
                        event,
                        Event::Key(k) if k.code == KeyCode::Enter
                            && k.modifiers.is_empty()
                            && k.kind == KeyEventKind::Press
                    )),
                    "{modifiers:?} at {at} ms became a plain Enter: {out:?}"
                );
            }
        }
    }

    #[test]
    fn win_p1_1_spaced_release_less_enters_are_replayed_without_refreshing_deadline() {
        let mut events: Vec<(u64, Event)> = keys("周报\r").map(|event| (0, event)).collect();
        events.push((40, key(KeyCode::Enter)));
        let out = replay(false, events);
        let pasted: String = out
            .iter()
            .filter_map(|event| match event {
                Event::Paste(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(pasted, "周报\r\r", "{out:?}");
        assert!(!out.iter().any(|event| matches!(
            event,
            Event::Key(k) if k.code == KeyCode::Enter && k.modifiers.is_empty()
        )));

        let mut held = Vec::new();
        for n in 0..=10 {
            held.push((20 + n * 40, key(KeyCode::Enter)));
        }
        let mut events: Vec<(u64, Event)> = keys("周报").map(|event| (0, event)).collect();
        events.extend(held);
        events.sort_by_key(|(at, _)| *at);
        let (first, waited) = first_answer_at(false, false, events);
        assert!(matches!(first, Some(Event::Paste(_))), "{first:?}");
        assert!(
            waited <= 240,
            "repeats extended the deadline: waited {waited} ms"
        );
    }

    #[test]
    fn win_p1_1_release_less_enter_repeats_stay_before_later_text() {
        let mut events: Vec<(u64, Event)> = keys("周报\r").map(|event| (0, event)).collect();
        events.extend([(40, key(KeyCode::Enter)), (60, key(KeyCode::Char('X')))]);
        let out = replay(false, events);
        assert_eq!(draft_outcome(&out), ("周报\r\rX".into(), vec![]), "{out:?}");
        assert!(
            !out.iter().any(|event| matches!(
                event,
                Event::Key(k) if k.code == KeyCode::Enter && k.modifiers.is_empty()
            )),
            "{out:?}"
        );
    }

    #[test]
    fn win_p1_1_explicit_or_multiline_continuation_does_not_promote_enter() {
        for continuation in ["pasted", "lines"] {
            let mut events: Vec<(u64, Event)> = if continuation == "pasted" {
                vec![(0, Event::Paste("周报".into()))]
            } else {
                keys("周报\r第二").map(|event| (0, event)).collect()
            };
            events.extend([
                (80, key(KeyCode::Enter)),
                (140, release(KeyCode::Enter)),
            ]);
            let out = replay(false, events);
            let (draft, submitted) = draft_outcome(&out);
            assert!(submitted.is_empty(), "{continuation} submitted: {out:?}");
            assert!(!out.iter().any(|event| matches!(
                event,
                Event::Key(k) if k.code == KeyCode::Enter && k.kind == KeyEventKind::Press
            )));
            let pasted: String = out
                .iter()
                .filter_map(|event| match event {
                    Event::Paste(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(pasted, draft, "{continuation}");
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

    // [WIN-P0-3] Keys pre-typed before a sensitive prompt, then delivered as one batch with
    // their releases, are not a typed confirmation: the crowded fold stands even when every
    // key has answered. Only keys read apart (8 ms or more) with their releases are typing.
    #[test]
    fn win_p0_3_released_batch_is_not_a_typed_confirmation() {
        let mut batched = Vec::new();
        for c in "confirm\r".chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            batched.push((0, key(code)));
            batched.push((2, release(code)));
        }
        for evidence in [false, true] {
            assert_cannot_confirm(replay_with(true, evidence, batched.clone()), "released batch");
        }
        // Batched presses whose releases come one read later fold the same way.
        let mut late = Vec::new();
        for c in "confirm\r".chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            late.push((0, key(code)));
        }
        for c in "confirm\r".chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            late.push((2, release(code)));
        }
        assert_cannot_confirm(replay_with(true, true, late), "released batch, late releases");
        // The same batch with a release missing stays a paste too.
        let mut missing = Vec::new();
        for c in "confirm\r".chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            missing.push((0, key(code)));
            if c != 'f' {
                missing.push((0, release(code)));
            }
        }
        assert_eq!(replay(true, missing), [Event::Paste("confirm\r".into())]);
        // Keys read apart with their releases are typing, and a non-word batch is harmless.
        assert_eq!(
            replay(true, typed("ok\r", 8, 1)),
            keys("ok\r").collect::<Vec<_>>()
        );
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

    // Nothing the adapter emitted can finish a confirmation on key evidence alone: the text
    // carried as individual key presses is strictly shorter than `confirm\r`, and a paste is
    // still a paste, which the reader cancels on.
    fn assert_cannot_confirm(out: Vec<Event>, case: &str) {
        let mut typed = String::new();
        for event in &out {
            match event {
                Event::Paste(_) => (),
                Event::Key(k) if k.kind == KeyEventKind::Press => typed.push(match k.code {
                    KeyCode::Char(c) => c,
                    KeyCode::Enter => '\r',
                    _ => '?',
                }),
                other => panic!("{case}: unexpected {other:?}"),
            }
        }
        assert!(typed != "confirm\r", "{case}: keys alone read {typed:?}");
    }

    // [WIN-P0-3] Keys are judged by the gaps the adapter reads them at. Keys queued less
    // than 8 ms apart were pre-typed before the prompt, so they fold whatever their
    // releases say; 8 ms apart or more with their releases they are typing, without their
    // releases they fold whatever the gap, and a 49/50/51 ms roll stays individual keys.
    #[test]
    fn win_p0_3_batch_gap_boundary_is_eight_milliseconds() {
        for step in [0, 1, 7] {
            for evidence in [false, true] {
                assert_eq!(
                    replay_with(true, evidence, typed("ok\r", step, 1)),
                    [Event::Paste("ok\r".into())],
                    "step {step} evidence {evidence}"
                );
            }
        }
        for step in [0, 1, 7, 8, 9, 49, 50, 51] {
            assert_eq!(
                replay_with(true, true, keys("ok\r").enumerate().map(|(n, e)| (n as u64 * step, e))),
                [Event::Paste("ok\r".into())],
                "unreleased step {step}"
            );
        }
        for step in [8, 9, 49, 50, 51] {
            assert_eq!(replay(true, typed("ok\r", step, 1)), keys("ok\r").collect::<Vec<_>>(), "step {step}");
        }
        // A release that arrives before the next press does not make the next press a batch.
        let mut gapped = typed("ab", 8, 7);
        gapped.push((16, release(KeyCode::Char('b'))));
        gapped.sort_by_key(|(at, _)| *at);
        assert_eq!(replay(true, gapped), keys("ab").collect::<Vec<_>>());
    }

    // Pasted text can never become a confirmation: a paste chunk carrying `confirm\r`, a paste
    // before typed letters, typed letters before a paste, and a paste whose Enter is followed by
    // a real Enter press all stay a paste, with or without the sensitive wait.
    #[test]
    fn win_p0_3_paste_cannot_authorize_in_any_order() {
        for guarded_sensitive in [(true, false), (true, true)] {
            let paste = [(0, Event::Paste("confirm\r".into()))];
            assert_eq!(replay_with(guarded_sensitive.0, guarded_sensitive.1, paste), [Event::Paste("confirm\r".into())]);
            let mut before = vec![(0, Event::Paste("con".into()))];
            before.extend(typed("firm\r", 60, 20).into_iter().map(|(at, e)| (at + 100, e)));
            assert_cannot_confirm(replay_with(guarded_sensitive.0, guarded_sensitive.1, before), "paste then typing");
            let mut after = typed("con", 60, 20);
            after.push((250, Event::Paste("firm\r".into())));
            assert_cannot_confirm(replay_with(guarded_sensitive.0, guarded_sensitive.1, after), "typing then paste");
        }
        // A pasted Enter followed by a pressed Enter with its release: still a paste.
        let mut enter_twice = typed("confirm", 45, 80);
        enter_twice.push((320, Event::Paste("\r".into())));
        enter_twice.push((400, key(KeyCode::Enter)));
        enter_twice.push((420, release(KeyCode::Enter)));
        enter_twice.sort_by_key(|(at, _)| *at);
        assert_eq!(replay(true, enter_twice), [Event::Paste("confirm\r\r".into())]);
    }

    // Missing releases never authorize: one key of the word without its release, the Enter
    // without its release, and a release for a key that was never pressed all fold or cancel.
    #[test]
    fn win_p0_3_missing_releases_never_authorize() {
        for missing_code in [KeyCode::Char('c'), KeyCode::Char('f'), KeyCode::Enter] {
            let mut events = typed("confirm\r", 45, 80);
            events.retain(|(_, event)| {
                !matches!(event, Event::Key(k) if k.code == missing_code && k.kind == KeyEventKind::Release)
            });
            assert_eq!(replay_with(true, true, events), [Event::Paste("confirm\r".into())], "missing {missing_code:?}");
        }
        // A stray release before anything is pressed does not count as evidence for what follows.
        let mut stray = vec![(0, release(KeyCode::Char('c')))];
        stray.extend(keys("confirm\r").enumerate().map(|(n, e)| (10 + n as u64 * 60, e)));
        assert_eq!(replay_with(true, true, stray), [Event::Paste("confirm\r".into())]);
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
            std::slice::from_ref(&enter)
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
        assert_eq!(replay_with(true, true, held), std::slice::from_ref(&enter));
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
            std::slice::from_ref(&enter)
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
        assert_eq!(replay(false, [(0, alt_enter.clone())]), std::slice::from_ref(&alt_enter));
        assert_eq!(replay(false, [(0, ctrl_enter.clone())]), std::slice::from_ref(&ctrl_enter));
        assert_eq!(replay(false, [(0, shift_enter.clone())]), std::slice::from_ref(&shift_enter));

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

    // [WIN-P0-2] A guarded run has an absolute deadline from its first press. Each release
    // or repeat re-arms the per-event wait, so without one a stream of them keeps the prompt
    // polling forever (every poll returns at once, so it spins too). Past the deadline the run
    // settles as what it is, a paste, whatever comes after: the prompt is cancelled and the
    // late events are handed over on the following reads.
    #[test]
    fn win_p0_2_repeated_releases_cannot_stall_a_guarded_run() {
        for evidence in [false, true] {
            let mut events = vec![(0, key(KeyCode::Char('o'))), (10, key(KeyCode::Char('k')))];
            // A release for a key that was never pressed every 40 ms (inside both waits), for 20 s.
            for n in 1..=500 {
                events.push((n * 40, release(KeyCode::Char('x'))));
            }
            let out = replay_with(true, evidence, events.clone());
            assert_eq!(out, [Event::Paste("ok".into())], "evidence {evidence}");
            // The stream runs for 20 s; the prompt settled at the deadline, not at its end.
            let (first, waited) = first_answer_at(true, evidence, events);
            assert_eq!(first, Some(Event::Paste("ok".into())), "evidence {evidence}");
            assert!(waited <= super::RUN_DEADLINE + 1, "evidence {evidence}: waited {waited} ms");
        }
    }

    #[test]
    fn win_p0_2_deadline_counts_from_the_first_press_and_cuts_a_slow_paste() {
        // Presses without releases 150 ms apart, for 10 s (evidence mode: a lone press waits
        // 600 ms): the run folds 3 s after the first press with the keys read by then, and the
        // rest comes as further pastes.
        let events: Vec<(u64, Event)> = (0..68)
            .map(|n| (n * 150, key(KeyCode::Char((b'a' + (n % 26) as u8) as char))))
            .collect();
        let out = replay_with(true, true, events);
        assert!(out.len() >= 2, "{out:?}");
        assert!(out.iter().all(|e| matches!(e, Event::Paste(_))), "{out:?}");
        let total: String = out.iter().map(|e| match e { Event::Paste(t) => t.clone(), _ => unreachable!() }).collect();
        assert_eq!(total.chars().count(), 68);
        // A held key that keeps repeating is bounded too: 10 s of repeats of Enter ends as
        // three pastes of a lone Enter, each cut off 3 s after its first press, rather than a
        // confirmation that waits for a release that never comes.
        let mut held = vec![(0, key(KeyCode::Enter))];
        for n in 1..=300 {
            held.push((n * 30, key(KeyCode::Enter)));
        }
        let lone = Event::Paste("\r".into());
        assert_eq!(replay_with(true, true, held), vec![lone; 3]);
    }

    // [WIN-P0-2] A stream that begins with releases only: the run has no press to stamp, so
    // the deadline was never set and each release re-armed the wait. The prompt must settle
    // at the deadline from the first release, as a paste of nothing (an empty run), not
    // poll for as long as releases keep coming.
    #[test]
    fn win_p0_2_release_only_stream_meets_the_run_deadline() {
        for evidence in [false, true] {
            // Releases answering nothing, every 40 ms for 20 s, then a key typed afterwards.
            let mut events: Vec<(u64, Event)> = (1..=500).map(|n| (n * 40, release(KeyCode::Char('x')))).collect();
            events.push((20_100, key(KeyCode::Char('k'))));
            events.push((20_180, release(KeyCode::Char('k'))));
            // The deadline is stamped at the first release (40 ms) and the last poll before
            // it may overshoot by one 50 ms wait; 20 s of releases must not be replayed.
            let (first, waited) = first_answer_at(true, evidence, events);
            assert!(waited <= 40 + super::RUN_DEADLINE + 100, "evidence {evidence}: waited {waited} ms, first {first:?}");
            // Nothing was pressed, so nothing is owed: the settled run is empty (no event)
            // and the next read delivers the late key, not a stale paste.
            assert!(first.is_none(), "evidence {evidence}: {first:?}");
        }
    }

    // [WIN-P0-3] A guarded prompt that does not require evidence (an ordinary question) used
    // to wait only 50 ms for the release of a lone press: a key typed deliberately, whose
    // release comes 100 ms later, read as a paste of one key. A queued press must never
    // shorten the wait for the releases already owed.
    #[test]
    fn win_p0_3_a_lone_press_keeps_the_full_release_wait() {
        let (first, waited) = first_answer_at(true, false, vec![(0, key(KeyCode::Char('y'))), (100, release(KeyCode::Char('y')))]);
        assert_eq!(first, Some(key(KeyCode::Char('y'))), "the release inside RELEASE_WAIT pairs");
        assert!(waited >= 100, "the prompt waited for the release: {waited} ms");
        // Two presses queued closely, each released later: both waits are the full ones.
        let events = vec![(0, key(KeyCode::Char('y'))), (10, key(KeyCode::Enter)), (120, release(KeyCode::Char('y'))), (230, release(KeyCode::Enter))];
        assert_eq!(replay(true, events), vec![key(KeyCode::Char('y')), key(KeyCode::Enter)]);
    }

    // [WIN-P0-3] A crowded run (presses less than 8 ms apart) used to settle after 50 ms
    // even while some of its keys still owed a release, cutting off releases that arrive
    // later and ending the run before its keys have answered. Crowding ends the wait only
    // once every key of the run has answered; the run still folds as a paste.
    #[test]
    fn win_p0_3_crowded_run_keeps_the_full_release_wait() {
        for evidence in [false, true] {
            let events = vec![
                (0, key(KeyCode::Char('y'))),
                (5, key(KeyCode::Char('n'))),
                (100, release(KeyCode::Char('y'))),
                (160, release(KeyCode::Char('n'))),
            ];
            let (first, waited) = first_answer_at(true, evidence, events);
            assert_eq!(first, Some(Event::Paste("yn".into())), "evidence {evidence}");
            assert!(waited >= 160, "evidence {evidence}: the prompt waited {waited} ms");
        }
    }

    // [WIN-P0-3] The deadline, not the queued presses, bounds a stream of presses whose
    // releases never come in a prompt that does not require evidence.
    #[test]
    fn win_p0_3_unanswered_presses_settle_at_the_deadline_without_evidence() {
        let events: Vec<(u64, Event)> = (0..=400).map(|n| (n * 40, key(KeyCode::Char('a')))).collect();
        let (first, waited) = first_answer_at(true, false, events);
        assert!(waited <= super::RUN_DEADLINE + 1, "waited {waited} ms");
        assert!(matches!(first, Some(Event::Paste(_))), "{first:?}");
    }

    #[test]
    fn win_p0_2_a_run_within_the_deadline_is_unaffected() {
        // A key held under the deadline, repeating all the while, still confirms once released.
        let mut events = typed("confirm", 45, 80);
        events.retain(|(_, event)| {
            !matches!(event, Event::Key(key) if key.code == KeyCode::Char('m') && key.kind == KeyEventKind::Release)
        });
        let mut held = vec![];
        for n in 1..=20 {
            held.push((270 + n * 100, key(KeyCode::Char('m'))));
        }
        held.push((2500, release(KeyCode::Char('m'))));
        held.push((2520, key(KeyCode::Enter)));
        held.push((2650, release(KeyCode::Enter)));
        events.extend(held);
        events.sort_by_key(|(at, _)| *at);
        assert_eq!(replay_with(true, true, events), keys("confirm\r").collect::<Vec<_>>());
    }
}
