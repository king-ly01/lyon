    use super::*;
    use std::cell::Cell;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn release(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release))
    }

    fn mouse() -> Event {
        Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Moved,
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn confirm_with(middle: Vec<Event>) -> bool {
        let mut events = [key(KeyCode::Char('c'))].into_iter().chain(middle)
            .chain("nfirm".chars().map(|c| key(KeyCode::Char(c))))
            .chain([key(KeyCode::Enter)]);
        PermissionPanel::read_confirmation(|| Ok(events.next().unwrap())).unwrap()
    }

    #[test]
    fn terminal_recovery_confirmation() {
        for invalid in [Event::Paste("o".into()), key(KeyCode::Esc), key(KeyCode::Char('x')),
            Event::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new_with_kind(KeyCode::Char('o'), KeyModifiers::NONE, KeyEventKind::Repeat))] {
            assert!(!confirm_with(vec![invalid.clone(), key(KeyCode::Char('o'))]));
            assert!(!confirm_with(vec![invalid]));
        }
        assert!(confirm_with(vec![Event::Resize(80, 24), Event::FocusLost, Event::FocusGained,
            Event::Mouse(crossterm::event::MouseEvent { kind: MouseEventKind::Moved, column: 1, row: 2, modifiers: KeyModifiers::NONE }),
            key(KeyCode::Char('o'))]));
    }

    // `confirmation_input` hands the reader the guarded adapter's events: a typed key arrives
    // as a press and its release; a markerless paste arrives folded. The two together decide.
    #[test]
    fn win_p0_3_windows_input_and_reader_confirm_typing_and_cancel_pastes() {
        // Typed at normal speed and in fast rolls inside the old 50 ms fold window.
        for (step, hold) in [(45, 80), (30, 60), (70, 100)] {
            assert!(
                confirmation_from_windows_input(typed_events("confirm\r", step, hold)),
                "typed step {step} hold {hold}"
            );
        }
        // Typed one key at a time, each with its release.
        let mut slow = Vec::new();
        let mut at = 0;
        for c in "confirm\r".chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            slow.push((at, key(code)));
            slow.push((at + 40, release(code)));
            at += 150;
        }
        assert!(confirmation_from_windows_input(slow), "slow typed");
        // A markerless paste is key presses without releases: one burst, a 20 or 40 ms
        // trickle, or two chunks separated by more than the old fold window. Each folds and
        // cancels, with or without the final Enter.
        for step in [0, 20, 40] {
            assert!(
                !confirmation_from_windows_input(press_events("confirm\r", step)),
                "paste step {step}"
            );
        }
        let chunks: Vec<(u64, Event)> = press_events("con", 5).into_iter()
            .chain(press_events("firm\r", 5).into_iter().map(|(at, event)| (at + 120, event)))
            .collect();
        assert!(!confirmation_from_windows_input(chunks), "paste chunks");
        assert!(!confirmation_from_windows_input(press_events("confirm", 0)), "paste word only");
    }

    // Every key of the confirmation needs its own release: one release does not promote the
    // unpaired keys of a paste, a mixed run is rejected, and the Enter needs one on its own.
    #[test]
    fn win_p0_3_every_confirmation_key_needs_its_own_release() {
        for step in [0, 20, 40] {
            let mut events = press_events("confirm\r", step);
            events.push((step / 2, release(KeyCode::Char('c'))));
            events.sort_by_key(|(at, _)| *at);
            assert!(!confirmation_from_windows_input(events), "one release step {step}");
        }
        // Typed letters with their releases, then a pasted Enter with none.
        let mut events = typed_events("confirm", 45, 80);
        events.push((320, key(KeyCode::Enter)));
        assert!(!confirmation_from_windows_input(events), "pasted Enter after typed word");
        // One typed letter without its release among the answered ones.
        let mut events = typed_events("confirm\r", 45, 80);
        events.retain(|(_, event)| {
            !matches!(event, Event::Key(key) if key.code == KeyCode::Char('f') && key.kind == KeyEventKind::Release)
        });
        assert!(!confirmation_from_windows_input(events), "missing letter release");
        // The confirmation's Enter on its own needs its release too.
        let mut events = typed_events("confirm", 70, 80);
        events.push((800, key(KeyCode::Enter)));
        assert!(!confirmation_from_windows_input(events.clone()), "lone unreleased Enter");
        events.push((840, release(KeyCode::Enter)));
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "released Enter");
    }

    // A resize, a focus change or a mouse move between a press and its release does not
    // decide the confirmation early: the adapter keeps waiting for the release.
    #[test]
    fn win_p0_3_ignored_events_keep_the_confirmation_waiting() {
        let slow = typed_events("confirm", 70, 80);
        // Genuine Enter down, ignored events, then the Enter release.
        let mut events = slow.clone();
        events.extend([
            (800, key(KeyCode::Enter)),
            (850, Event::Resize(80, 24)),
            (900, Event::FocusLost),
            (950, mouse()),
            (1000, release(KeyCode::Enter)),
        ]);
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "ignored events before the Enter release");
        for (at, event) in [
            (850, Event::Resize(80, 24)),
            (900, Event::FocusLost),
            (950, mouse()),
        ] {
            let mut events = slow.clone();
            events.extend([(800, key(KeyCode::Enter)), (at, event), (1000, release(KeyCode::Enter))]);
            events.sort_by_key(|(at, _)| *at);
            assert!(confirmation_from_windows_input(events), "ignored event at {at}");
        }
        // The same without the release: the ignored events pass and the Enter still cancels.
        let mut events = slow;
        events.extend([
            (800, key(KeyCode::Enter)),
            (850, Event::Resize(80, 24)),
            (900, mouse()),
        ]);
        events.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(events), "unpaired Enter with ignored events");
        // An ignored event inside a fast typed word, before any release has answered a key.
        let mut events = typed_events("confirm\r", 45, 80);
        events.push((60, mouse()));
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "ignored event inside the word");
    }

    // The sensitive confirmation waits a bounded time for a held Enter's release. A quarter
    // of a second in quiet, or auto-repeat while it stays down, still confirms; a press with
    // no release never does.
    #[test]
    fn win_p0_3_sensitive_wait_covers_a_held_enter() {
        let slow = typed_events("confirm", 70, 80);
        let mut events = slow.clone();
        events.extend([(800, key(KeyCode::Enter)), (1050, release(KeyCode::Enter))]);
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "Enter held 250 ms in quiet");
        // Held Enter with auto-repeat, released later.
        let mut events = slow.clone();
        events.push((800, key(KeyCode::Enter)));
        for at in (1100..=1400).step_by(32) {
            events.push((at, key(KeyCode::Enter)));
        }
        events.push((1410, release(KeyCode::Enter)));
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "held Enter with repeats");
        // Repeats that end without a release never confirm.
        let mut events = slow.clone();
        events.push((800, key(KeyCode::Enter)));
        for at in (1100..=1300).step_by(32) {
            events.push((at, key(KeyCode::Enter)));
        }
        events.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(events), "held Enter with no release");
        // A single Enter down, no release: not accepted on the down.
        let mut events = slow;
        events.push((800, key(KeyCode::Enter)));
        assert!(!confirmation_from_windows_input(events), "Enter down only");
        // A fast typed word with the Enter held 250 ms before its release.
        let mut events = typed_events("confirm", 45, 80);
        events.extend([(320, key(KeyCode::Enter)), (570, release(KeyCode::Enter))]);
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "fast word with held Enter");
    }

    // Two immediate downs of the Enter are two presses, so one release cannot confirm.
    // Delayed auto-repeat of a held Enter is the same press and still confirms.
    #[test]
    fn win_p0_3_two_immediate_enter_downs_cancel() {
        let slow = typed_events("confirm", 70, 80);
        for gap in [0, 3, 20] {
            let mut events = slow.clone();
            events.extend([
                (800, key(KeyCode::Enter)),
                (800 + gap, key(KeyCode::Enter)),
                (860 + gap, release(KeyCode::Enter)),
            ]);
            events.sort_by_key(|(at, _)| *at);
            assert!(!confirmation_from_windows_input(events), "two downs {gap} ms apart");
        }
        // Delayed auto-repeat of a held Enter still confirms on its release.
        let mut events = slow;
        events.push((800, key(KeyCode::Enter)));
        for at in (1100..=1300).step_by(33) {
            events.push((at, key(KeyCode::Enter)));
        }
        events.push((1330, release(KeyCode::Enter)));
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "delayed repeats");
    }

    // A held 'm' that auto-repeats 300 ms after its down, with Enter pressed 5 ms after the
    // repeat and both released: a legitimate confirmation.
    #[test]
    fn win_p0_3_held_repeat_and_enter_close_together_confirm() {
        let mut events = typed_events("confirm", 45, 80);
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
        assert!(confirmation_from_windows_input(events), "held m repeat then Enter 5 ms later");
    }

    // The other guarded callers read the same adapter without the confirmation's per-key
    // evidence: typed answers stay keys and folded pastes are dropped or inserted as text.
    #[test]
    fn win_p0_3_other_guarded_callers_keep_typed_answers_and_drop_pastes() {
        let (mut approval, _decision) = approval_state();
        let actions = guarded_actions(&mut approval, typed_events("1", 45, 80));
        assert!(matches!(actions.as_slice(), [Action::Approve(crate::engine::Decision::Once)]));
        let (mut approval, _decision) = approval_state();
        let pasted = guarded_actions(&mut approval, press_events("1\r", 20));
        assert!(pasted.is_empty() && approval.approval.is_some(), "a pasted answer is dropped");

        let (mut choice, _answer) = choice_question();
        let actions = guarded_actions(&mut choice, typed_events("2", 45, 80));
        assert!(matches!(actions.as_slice(), [Action::Answer(Some(text))] if text == "b"));
        let (mut choice, _answer) = choice_question();
        assert!(guarded_actions(&mut choice, press_events("2\r", 20)).is_empty());
        assert!(choice.question.is_some(), "a pasted option is dropped");

        let (mut custom, _answer) = choice_question();
        custom.question_input = Some(String::new());
        assert!(guarded_actions(&mut custom, typed_events("ab", 45, 80)).is_empty());
        assert_eq!(custom.question_input.as_deref(), Some("ab"), "typed answer");
        assert!(guarded_actions(&mut custom, press_events("xy", 0)).is_empty());
        assert_eq!(custom.question_input.as_deref(), Some("abxy"), "pasted answer");

        let mut update = update_prompt();
        let actions = guarded_actions(&mut update, typed_events("1", 45, 80));
        assert!(matches!(actions.as_slice(), [Action::InstallUpdate]));
        let mut update = update_prompt();
        assert!(guarded_actions(&mut update, press_events("1\r", 20)).is_empty());
        assert!(update.update.prompting(), "a pasted choice is dropped");
    }

    fn approval_state() -> (State, tokio::sync::oneshot::Receiver<(crate::engine::Decision, &'static str)>) {
        let (reply, decision) = tokio::sync::oneshot::channel();
        let state = State {
            approval: Some(crate::engine::Approval {
                rule: None,
                once_only: false,
                sandbox_choice: SandboxChoice::None,
                name: "write_file".into(),
                summary: "Write src/sample.rs".into(),
                reply: crate::engine::ApprovalReply::new(reply),
            }),
            ..State::default()
        };
        (state, decision)
    }

    fn choice_question() -> (State, tokio::sync::oneshot::Receiver<Option<String>>) {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let state = State {
            question: Some(crate::engine::Question {
                question: "which one?".into(),
                options: vec!["a".into(), "b".into()],
                multi: false,
                reply,
            }),
            question_checked: vec![false; 2],
            ..State::default()
        };
        (state, answer)
    }

    fn update_prompt() -> State {
        State {
            update: StartupUpdate::Prompt {
                notice: crate::update::UpdateNotice {
                    latest_version: "1.2.3".into(),
                    recommended: false,
                    notes: String::new(),
                },
                selected: 2,
                page: 0,
            },
            ..State::default()
        }
    }

    // Routes adapter output the way the live loops do: keys to `State::key`, folded runs to
    // `State::insert`. Keeps the actions that do something.
    fn guarded_actions(state: &mut State, events: Vec<(u64, Event)>) -> Vec<Action> {
        let mut actions = Vec::new();
        for event in drive_windows_input(main_loop_input(), events) {
            match event {
                Event::Key(key) => {
                    let action = state.key(key);
                    if !matches!(action, Action::None) {
                        actions.push(action);
                    }
                }
                Event::Paste(text) => state.insert(&text),
                _ => (),
            }
        }
        actions
    }

    fn typed_events(text: &str, step: u64, hold: u64) -> Vec<(u64, Event)> {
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

    fn press_events(text: &str, step: u64) -> Vec<(u64, Event)> {
        text.chars().enumerate().map(|(n, c)| {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            (n as u64 * step, key(code))
        }).collect()
    }

    // Guarded like the live loops, without the confirmation's per-key evidence.
    fn main_loop_input() -> windows_input::Input {
        let mut input = windows_input::Input::default();
        input.guard(true);
        input
    }

    // Drives the adapter the confirmation reads through, then hands its events to the reader.
    fn confirmation_from_windows_input(events: Vec<(u64, Event)>) -> bool {
        let mut out = drive_windows_input(PermissionPanel::confirmation_input(), events).into_iter();
        PermissionPanel::read_confirmation(|| {
            Ok(out.next().expect("input ended before the reader decided"))
        }).unwrap()
    }

    fn drive_windows_input(mut input: windows_input::Input, events: Vec<(u64, Event)>) -> Vec<Event> {
        let start = std::time::Instant::now();
        let clock = Cell::new(0u64);
        let mut events = events.into_iter().peekable();
        let mut out = Vec::new();
        loop {
            let event = input.read(100_000, || start + std::time::Duration::from_millis(clock.get()), |wait| {
                let end = clock.get() + wait;
                if let Some((at, event)) = events.next_if(|(at, _)| *at <= end) {
                    clock.set(at.max(clock.get()));
                    Ok(Some(event))
                } else {
                    clock.set(end);
                    Ok(None)
                }
            }).unwrap();
            match event {
                Some(event) => out.push(event),
                None => return out,
            }
        }
    }

    // The reader itself: pressed and released keys confirm, while a run the adapter folded
    // into one paste cancels, alone or after part of the word.
    #[test]
    fn win_p0_3_pasted_answer_cancels_while_pressed_and_released_keys_confirm() {
        let mut typed = "confirm".chars().flat_map(|c| [key(KeyCode::Char(c)), release(KeyCode::Char(c))])
            .chain([key(KeyCode::Enter), release(KeyCode::Enter)]);
        assert!(PermissionPanel::read_confirmation(|| Ok(typed.next().unwrap())).unwrap());
        for paste in ["confirm\r", "confirm", "firm\r", "\r"] {
            let mut pasted = std::iter::once(Event::Paste(paste.into()));
            assert!(
                !PermissionPanel::read_confirmation(|| Ok(pasted.next().unwrap())).unwrap(),
                "{paste:?}"
            );
        }
        assert!(!confirm_with(vec![Event::Paste("onfirm\r".into())]));
    }

    // [WIN-P0-3] The old unconditional 50 ms fold is gone, but the edges it used to get wrong
    // stay pinned: presses 49, 50 and 51 ms apart each keep their own release and confirm, a
    // release that lands before the next press or inside its gap both count, and a fast roll
    // inside 8 ms (one batch) is pre-typing and never confirms, whatever its releases.
    #[test]
    fn win_p0_3_presses_around_the_old_fold_window_keep_their_releases() {
        for step in [49, 50, 51] {
            for hold in [20, step - 1, step + 10] {
                assert!(
                    confirmation_from_windows_input(typed_events("confirm\r", step, hold)),
                    "step {step} hold {hold}"
                );
            }
        }
        for step in [8, 9, 12, 16] {
            assert!(
                confirmation_from_windows_input(typed_events("confirm\r", step, 3)),
                "batch boundary step {step}"
            );
        }
    }

    // [WIN-P0-3] Presses less than 8 ms apart were queued before the prompt (the adapter
    // stamps keys when it reads them), so a whole word read that way is not a typed
    // confirmation whatever its releases say: it folds, and the prompt cancels.
    #[test]
    fn win_p0_3_presses_inside_the_batch_gap_never_confirm() {
        for step in [0, 1, 4, 7] {
            assert!(
                !confirmation_from_windows_input(typed_events("confirm\r", step, 1)),
                "presses {step} ms apart with their releases are a batch, not typing"
            );
        }
        // Keys read in one batch without their releases are a paste whatever their spacing,
        // and one key of a typed word kept held turns the whole run into a paste.
        for step in [0, 1, 4, 7, 8, 20, 60] {
            assert!(
                !confirmation_from_windows_input(press_events("confirm\r", step)),
                "presses {step} ms apart without releases are a paste"
            );
        }
        let mut mixed = vec![(0, key(KeyCode::Char('c'))), (0, key(KeyCode::Char('o')))];
        mixed.extend(typed_events("nfirm\r", 60, 20).into_iter().map(|(at, e)| (at + 100, e)));
        mixed.extend([(5, release(KeyCode::Char('c')))]);
        mixed.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(mixed), "a batched pair with one key held is a paste");

        // The same batched pair, both released, followed by the typed rest still cancels: a
        // batch delivered together is pre-typing, not evidence of a keyboard.
        let mut batched = vec![(0, key(KeyCode::Char('c'))), (0, key(KeyCode::Char('o')))];
        batched.extend(typed_events("nfirm\r", 60, 20).into_iter().map(|(at, e)| (at + 100, e)));
        batched.extend([(5, release(KeyCode::Char('c'))), (5, release(KeyCode::Char('o')))]);
        batched.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(batched), "a released batched pair is still a batch");
        // Keys 8 ms apart or more, each with its release, confirm.
        for step in [8, 20, 60] {
            assert!(
                confirmation_from_windows_input(typed_events("confirm\r", step, 1)),
                "presses {step} ms apart with their releases are typing"
            );
        }
    }

    // A confirmation interrupted by an Esc, a resize or a mouse move is over; the next prompt
    // starts clean, so a typed answer after the interruption confirms on its own evidence and a
    // paste after it still cancels.
    #[test]
    fn win_p0_3_interrupted_confirmation_then_a_fresh_one() {
        let mut interrupted = typed_events("confi", 60, 20);
        interrupted.push((350, key(KeyCode::Esc)));
        assert!(!confirmation_from_windows_input(interrupted), "Esc cancels the pending prompt");

        // A fresh confirmation after the interruption: the first attempt's keys are not reused.
        let mut again = typed_events("confirm\r", 60, 20);
        for (at, _) in again.iter_mut() {
            *at += 1_000;
        }
        assert!(confirmation_from_windows_input(again), "a fresh prompt confirms typing");

        let mut pasted_later = press_events("confirm\r", 20);
        for (at, _) in pasted_later.iter_mut() {
            *at += 1_000;
        }
        assert!(!confirmation_from_windows_input(pasted_later), "a fresh prompt still cancels a paste");

        // Evidence mixed with a paste in either order: the typed part is real, the paste is not,
        // and the combination can never stand in for a whole typed confirmation.
        let mut typed_then_paste = typed_events("con", 60, 20);
        typed_then_paste.push((250, Event::Paste("firm\r".into())));
        assert!(!confirmation_from_windows_input(typed_then_paste), "typed then pasted tail");
        let mut paste_then_typed = vec![(0, Event::Paste("con".into()))];
        paste_then_typed.extend(typed_events("firm\r", 60, 20).into_iter().map(|(at, e)| (at + 100, e)));
        assert!(!confirmation_from_windows_input(paste_then_typed), "pasted head then typed");

        // The reader itself ends on Esc and on an ended input; neither authorizes.
        let mut cut = typed_events("confirm\r", 60, 20).into_iter().map(|(_, e)| e);
        let _ = cut.next();
        assert!(!PermissionPanel::read_confirmation(|| Ok(cut.next().unwrap())).unwrap());
    }

    // A held key's release after the 600 ms sensitive wait is too late: the run has folded
    // already. Inside it, a release up to the wait still confirms.
    #[test]
    fn win_p0_3_sensitive_wait_boundary() {
        let slow = typed_events("confirm", 60, 20);
        // Enter held for 599 ms then released confirms; held past 600 ms without a release does not.
        let enter_at = 60 * 7;
        let mut held_ok = slow.clone();
        held_ok.push((enter_at, key(KeyCode::Enter)));
        held_ok.push((enter_at + 599, release(KeyCode::Enter)));
        held_ok.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(held_ok), "release inside the sensitive wait");

        let mut held_long = slow;
        held_long.push((enter_at, key(KeyCode::Enter)));
        held_long.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(held_long), "Enter never released folds");
    }

    fn panel(global_auto: bool) -> PermissionPanel {
        PermissionPanel {
            book: None,
            global_auto,
            choosing_auto: false,
            workspace: std::path::PathBuf::new(),
            cli: Default::default(),
            opened: Default::default(),
            values: Default::default(),
            global_edits: [false; 7],
            edit: Some(Scope::Session),
            notice: None,
            saved: None,
        }
    }

    #[test]
    fn round46_scope_paths_render_without_writes() {
        let root = std::env::temp_dir().join(format!("scope46-{}", std::process::id()));
        let mut panel = panel(false);
        for path in [root.clone(), root.join("不存在"), root.join("a".repeat(5000))] {
            panel.workspace = path.clone();
            let scopes = panel.scopes();
            assert_eq!(scopes.len(), 4);
            assert!(scopes[0].1.contains(".lyon"));
            assert!(!path.exists());
        }
    }

    /// Zero menu height: the footer is the only place the pending ON/OFF choice shows.
    fn assert_zero_height_hint(global_auto: bool) {
        let mut panel = panel(global_auto);
        panel.choosing_auto = true;
        let mut selected = usize::from(global_auto);
        let entries = panel.entries();
        assert_eq!(entries.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(), ["OFF", "ON"]);
        let label = crate::permissions::auto_label(global_auto);
        assert_eq!(panel.hint(&entries, 0, selected, 80), format!("[{}] · ↑↓ ON/OFF · Enter · Esc", entries[selected].0));
        assert!(panel.hint(&entries, 1, selected, 200).starts_with(label), "roomy menus keep the label");
        let other = usize::from(!global_auto);
        panel.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &mut selected);
        assert_eq!(selected, other);
        assert_eq!(panel.hint(&entries, 0, selected, 80), format!("[{}] · ↑↓ ON/OFF · Enter · Esc", entries[other].0));
        panel.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut selected);
        assert_eq!(selected, usize::from(global_auto));
        assert_eq!(panel.hint(&entries, 0, selected, 80), format!("[{}] · ↑↓ ON/OFF · Enter · Esc", entries[selected].0));
    }

    #[test]
    fn tri14_zero_height_hint_shows_pending_on_when_global_auto_off() {
        assert_zero_height_hint(false);
    }

    #[test]
    fn tri14_zero_height_hint_shows_pending_off_when_global_auto_on() {
        assert_zero_height_hint(true);
    }
