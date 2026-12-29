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
pub(crate) struct Input {
    pending: VecDeque<Event>,
    held: Option<Run>,
    guarded: bool,
    require_evidence: bool,
    paste_until: Option<(Instant, Continuation)>,
    trailing_cr: bool,
}

impl Input {
    pub(crate) fn guard(&mut self, guarded: bool) {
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
    pub(crate) fn require_evidence(&mut self, require: bool) {
        self.require_evidence = require;
    }

    #[cfg(windows)]
    pub(crate) fn next(&mut self, wait: u64) -> std::io::Result<Option<Event>> {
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
    pub(crate) fn read(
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
mod tests;
