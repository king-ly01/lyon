use super::*;

#[test]
fn attached_turn_done_after_canceled_thought_restores_next_header() {
    let mut out = Screen::new(Vec::new(), true);
    out.density = Density::Rich;
    out.expanded = true;
    out.width = 100;
    let mut status = String::new();
    let mut reply = Reply::default();
    reply
        .update(&mut out, Update::Thinking("canceled thought".into()), &mut status)
        .unwrap();
    attached_turn_done(&mut out, &mut reply).unwrap();
    reply
        .update(&mut out, Update::Thinking("next thought".into()), &mut status)
        .unwrap();
    reply
        .update(
            &mut out,
            Update::Thought(crate::progress::ThoughtEvent::new(
                std::time::Duration::from_millis(420),
                3,
            )),
            &mut status,
        )
        .unwrap();
    reply.finish(&mut out).unwrap();
    let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
    assert_eq!(text.matches("tokens").count(), 2, "{text:?}");
    assert!(text.contains("0.4s"), "{text:?}");
}

/// FS-P2-G1-C04: while `/voice live` records, Enter and Esc belong to an
/// open approval, question or update prompt; the recorder keeps running
/// and the dialog consumes the key exactly as without a recording.
#[test]
fn fs_p2_g1_c04_voice_live_yields_to_dialogs() {
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
    let yields = |state: &State, key: &KeyEvent| voice_key_yields_to_dialog(state, key);
    // No dialog: the recorder keeps Enter/Esc for finish/cancel.
    let idle = State { live: true, ..State::default() };
    assert!(!yields(&idle, &enter) && !yields(&idle, &esc));
    // A picker or a board is not a dialog; the picker keeps its own Esc handling.
    let picker = State { picker: Some(Picker::sessions(vec![], None, &Default::default())), ..State::default() };
    assert!(!yields(&picker, &enter) && !yields(&picker, &esc));
    // Only Enter and Esc yield; any other key still reaches the recorder.
    let approval = sandboxed(SandboxChoice::None);
    assert!(yields(&approval, &enter) && yields(&approval, &esc));
    assert!(!yields(&approval, &space), "only Enter/Esc yield");
    // Approval: Enter approves, Esc denies; the dialog closes either way and
    // nothing is left that a later Enter could submit.
    // A plain approval answers Enter with a decision and Esc with Deny; the
    // action belongs to the dialog, so the key never reaches the draft.
    let mut approval = sandboxed(SandboxChoice::None);
    assert!(yields(&approval, &enter));
    assert!(matches!(approval.key(enter), Action::Approve(crate::engine::Decision::Once)));
    assert!(approval.draft.is_empty(), "Enter never reached the draft");
    assert!(yields(&approval, &esc));
    assert!(matches!(approval.key(esc), Action::Approve(crate::engine::Decision::Deny)));
    // Question: Esc answers None; Enter picks the highlighted option.
    let (mut q, mut answer) = question(false, &OPTIONS);
    assert!(yields(&q, &esc));
    // With the custom row open, Esc closes that row and nothing reaches
    // the recorder; the question stays for its numbered options.
    q.question_input = Some(String::new());
    assert!(!matches!(q.key(esc), Action::Run(_)), "Esc on the question must not run a command");
    assert!(q.question_input.is_none(), "Esc closed the custom row");
    assert!(!matches!(answer.try_recv(), Ok(Some(_))), "Esc on the row never sends the typed text");
    // The dialog owns Esc all the way down: on the options it answers
    // None (cancel), which the main loop turns into closing the question.
    assert!(matches!(q.key(esc), Action::Answer(None)), "Esc on the options cancels the question");
    let (mut q, answer) = question(false, &OPTIONS);
    assert!(yields(&q, &enter));
    // The main loop forwards that answer; `State::key` only routes the key.
    assert!(matches!(q.key(enter), Action::Answer(Some(_))), "Enter answers with the highlighted option");
    assert!(q.draft.is_empty(), "Enter never reached the draft");
    drop(answer);
    // Update prompt: Enter installs (or downloads), Esc dismisses; the prompt
    // closes either way, and the key never reaches the recorder.
    for key in [enter, esc] {
        let mut update = State::default();
        update.update = StartupUpdate::Prompt {
            notice: crate::update::UpdateNotice { latest_version: "1.2.3".into(), recommended: false, notes: String::new() },
            selected: 0,
            page: 0,
        };
        assert!(yields(&update, &key));
        // Enter installs (the dialog's own action, never a draft submit or
        // exit); Esc dismisses. Both close the prompt.
        let action = update.key(key);
        assert!(
            matches!(action, Action::InstallUpdate | Action::None),
            "{key:?} on the prompt must not run or exit"
        );
        assert!(!update.update.prompting(), "{key:?} closed the update prompt");
    }
}

/// SM-12: a remote Cancel on an attached session ends the turn like the local
/// Ctrl+C (thought thread, page state, dialogs, `TurnDone`), a mode cycle
/// drops the unsent preset, `/clear` leaves no scroll, selection or held
/// page, and `/goal` consumes the attached `-f` files exactly once.
#[test]
fn sm_12_attached_cancel_cycle_clear_goal() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let mut f = BusyFixture::new(&[]).unwrap();
    let mut state = State::default();
    let mut reply = Reply::default();
    let mut status = String::new();
    let mut out = Screen::new(Vec::new(), true);
    out.width = 80;
    // The turn is mid-thought with open dialogs when the remote client cancels it.
    reply.update(&mut out, Update::Thinking("half thought".into()), &mut status).unwrap();
    state.turn_active = true;
    state.task_steps.push(TaskStep { text: "step".into(), status: "pending".into() });
    state.checklist.push('x');
    state.open_approval(pending(SandboxChoice::None));
    let (question, _answer) = tokio::sync::oneshot::channel();
    state.question = Some(crate::engine::Question { question: "q".into(), options: vec![], multi: false, reply: question });
    // (a) The production path for RemoteCommand::Cancel is cancel_turn: the
    // host peer's pending ids are cleared and TurnDone is published once.
    let mut peer = match crate::broker::SessionHost::start(&f.a, rt.handle()) {
        Some(broker) => SessionPeer::Host { broker, pending_approval_id: Some(7), pending_question_id: Some(9) },
        None => SessionPeer::None,
    };
    // The broker broadcast is live-only: a client attached before the cancel
    // is what receives the TurnDone it publishes.
    let mut client = if matches!(peer, SessionPeer::Host { .. }) {
        Some(crate::broker::SessionClient::try_attach(&f.a, rt.handle()).expect("attach to the host"))
    } else {
        None
    };
    // `try_attach` only spawns the SSE reader; the host-side subscription is live once
    // the server answers `/events`, replaying the initial `State` frame. The broadcast is
    // live-only (no subscribers means a dropped send), so wait for that frame before the
    // cancel publishes `TurnDone`, otherwise the publish can race the connection and the
    // attached client legitimately never sees it.
    if let Some(client) = client.as_mut() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut subscribed = false;
        while !subscribed && std::time::Instant::now() < deadline {
            match client.try_recv() {
                Some(crate::broker::WireEvent::State { .. }) => subscribed = true,
                Some(_) => {}
                None => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        assert!(subscribed, "the attached client's event stream is live before the cancel");
    }
    let mut running = f.running.take();
    cancel_turn(&mut out, &f.chat, &mut running, &mut reply, &mut state, &mut peer, true).unwrap();
    assert!(running.is_none(), "the turn is cancelled");
    assert!(!state.turn_active && state.task_steps.is_empty() && state.checklist.is_empty());
    assert!(state.approval.is_none() && state.question.is_none(), "dialogs end with the turn");
    assert!(state.status.is_empty() && !state.board.open);
    assert!(!reply.thought_shown, "the thought thread ends with the turn");
    if let SessionPeer::Host { pending_approval_id, pending_question_id, .. } = &peer {
        assert_eq!((*pending_approval_id, *pending_question_id), (None, None));
        let client = client.as_mut().expect("the host accepted a client");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut done = 0;
        while std::time::Instant::now() < deadline {
            match client.try_recv() {
                Some(crate::broker::WireEvent::TurnDone) => done += 1,
                Some(_) => {}
                None if done == 0 => std::thread::sleep(std::time::Duration::from_millis(20)),
                None => break,
            }
        }
        assert!(done == 1, "the host publishes TurnDone once to the attached client, got {done}");
    }
    drop(client);
    drop(peer);
    // (b) Shift+Tab drops the unsent preset like the permission switch does.
    crate::commands::permission_mode(&mut f.chat, Some("plan"), false, false).unwrap();
    assert!(f.chat.preset.is_some(), "/plan leaves a pending preset");
    cycle_mode(&mut out, &mut f.chat, &mut state).unwrap();
    assert!(f.chat.preset.is_none(), "a mode cycle drops the unsent preset");
    assert!(state.status.is_empty());
    // (c) /clear resets scroll, selection and the held page, inline or not.
    for inline in [false, true] {
        let mut state = State {
            scroll: Some(12),
            scroll_anchor: Some(TextAnchor { line_abs: 3, byte: 4 }),
            selection: Some(Selection { start: TextAnchor { line_abs: 1, byte: 1 }, end: TextAnchor { line_abs: 2, byte: 2 }, dragging: true }),
            ..State::default()
        };
        // No color keeps the clear on the plain path, which needs no tty.
        let mut out = Screen::new(Vec::new(), false);
        out.held = true;
        out.inline = inline;
        clear_view(&mut out, &mut state, None).unwrap();
        assert!(state.scroll.is_none() && state.scroll_anchor.is_none() && state.selection.is_none(), "inline={inline}");
        assert!(!out.held, "inline={inline}");
    }
    // (d) /goal consumes the attached -f files like /plan and /swarm.
    let chat = &mut f.chat;
    chat.settings.files.push("notes.txt".into());
    let mut schedule = BoundSchedule::new();
    let mut queue = std::collections::VecDeque::new();
    let mut out = Screen::new(Vec::new(), true);
    goal(&mut out, chat, &mut schedule, &mut queue, "ship it").unwrap();
    assert!(chat.settings.files.is_empty(), "/goal takes the -f files once");
    assert_eq!(queue.len(), 1);
    goal(&mut out, chat, &mut schedule, &mut queue, "").unwrap_err();
    assert!(queue.len() == 1, "an empty /goal queues nothing");
}

/// BZR-NEW-G1#1: a `Reply` outlives the turn. However the previous turn ended
/// (completed after a `Delta`-flushed thought, cancelled mid-thought, or
/// finished by its `Thought` event), the next turn's first `Thinking` opens
/// exactly one new header and never continues or hides behind the old one.
#[test]
fn bzr_new_g1_1_cross_turn_thinking_header() {
    fn run_turn(reply: &mut Reply, out: &mut Screen<Vec<u8>>, events: &[&str]) -> String {
        let mut status = String::new();
        for event in events {
            match *event {
                "think" => reply.update(out, Update::Thinking("idea".into()), &mut status).unwrap(),
                "thought" => reply
                    .update(out, Update::Thought(crate::progress::ThoughtEvent::new(
                        std::time::Duration::from_millis(300), 2)), &mut status)
                    .unwrap(),
                "delta" => reply.update(out, Update::Delta("answer".into()), &mut status).unwrap(),
                other => panic!("unknown event {other}"),
            }
        }
        attached_turn_done(out, reply).unwrap();
        let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
        out.lines.clear();
        text
    }
    for first in [
        &["think", "thought", "delta"][..],
        &["think", "delta"][..],
        &["think"][..],
        &["think", "thought"][..],
    ] {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut reply = Reply::default();
        let text = run_turn(&mut reply, &mut out, first);
        assert_eq!(text.matches("tokens").count(), 1, "turn 1 {first:?}: {text:?}");
        let text = run_turn(&mut reply, &mut out, &["think", "thought", "delta"][..]);
        assert_eq!(text.matches("tokens").count(), 1, "turn 2 after {first:?}: {text:?}");
        assert!(text.contains("answer"), "{text:?}");
        // A third turn that only answers must not inherit a header either.
        let text = run_turn(&mut reply, &mut out, &["delta"][..]);
        assert!(!text.contains("tokens"), "a turn without thinking has no header: {text:?}");
    }
    // The cancelled-turn path (`cancel_turn`) ends the thread the same way:
    // the canceled thought keeps its own header and body, the next one gets a
    // fresh header, and the answer follows.
    let mut out = Screen::new(Vec::new(), true);
    out.density = Density::Rich;
    out.expanded = true;
    out.width = 100;
    let mut status = String::new();
    let mut reply = Reply::default();
    reply.update(&mut out, Update::Thinking("canceled".into()), &mut status).unwrap();
    attached_turn_done(&mut out, &mut reply).unwrap();
    reply.update(&mut out, Update::Thinking("fresh".into()), &mut status).unwrap();
    reply.update(&mut out, Update::Delta("answer".into()), &mut status).unwrap();
    reply.finish(&mut out).unwrap();
    let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
    assert_eq!(text.matches("tokens").count(), 2, "{text:?}");
    assert!(text.contains("fresh") && text.contains("canceled"), "{text:?}");
}
fn key(state: &mut State, code: KeyCode) -> Action {
    state.key(KeyEvent::new(code, KeyModifiers::NONE))
}

#[test]
fn r48_model_reasons_are_worded_in_the_interface_language() {
    let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
    assert_eq!(
        model_reason("truncated model stream"),
        "model output incomplete: the connection ended before the finish"
    );
    assert_eq!(
        model_reason("invalid model stream JSON"),
        "the model returned corrupt or unrecognized data"
    );
    assert_eq!(
        model_reason("model stream error (overloaded_error): Overloaded"),
        "the provider refused this request"
    );
    assert_eq!(
        model_reason("model response blocked (SAFETY)"),
        "the provider refused this request"
    );
    assert_eq!(
        model_reason("invalid tool call arguments"),
        "invalid tool definition or call arguments"
    );
    assert_eq!(
        model_reason("unsupported user input"),
        "invalid or unsupported image"
    );
    assert_eq!(
        model_reason("invalid native history"),
        "native history from another provider was ignored"
    );
    assert_eq!(
        model_reason("max_tokens must exceed the thinking budget"),
        "max_tokens must exceed the thinking budget"
    );
    assert_eq!(
        model_reason("model HTTP 503: overloaded"),
        "the provider is temporarily unavailable or rate limiting · model HTTP 503: overloaded"
    );
    assert_eq!(
        model_reason("model HTTP 401: bad key"),
        "the provider refused this request · model HTTP 401: bad key"
    );
    assert_eq!(
        model_reason("model request failed: connection timed out"),
        "model request failed: connection timed out",
        "an unrecognized reason is shown as it came"
    );
}

#[test]
fn r48_model_reasons_default_to_simplified_chinese() {
    assert_eq!(
        model_reason("truncated model stream"),
        "模型输出不完整：连接在结束前中断"
    );
    assert_eq!(
        model_reason("model HTTP 429: Rate limit exceeded"),
        "供应商暂时不可用或已限流 · model HTTP 429: Rate limit exceeded"
    );
}

#[test]
fn r43_task_divider_respects_cells_and_completion() {
    use crate::progress::Event::TasksUpdated;
    let mut state = State::default();
    let tasks = vec![serde_json::json!({"status":"in_progress","text":"中文 review"})];
    state.task_progress(&TasksUpdated { tasks, done: 0 });
    assert_eq!(state.input_divider(12, false), "[0/1] ▸ 中文");
    state.task_progress(&TasksUpdated { tasks: vec![serde_json::json!({"status":"completed"})], done: 1 });
    assert_eq!(state.input_divider(30, false), "[1/1] ✓");
}

#[test]
fn agent_divider_tracks_nine_running_and_clears_with_foreground_job() {
    let mut state = State::default();
    let mut titles = vec![
        "整理真实 NPC 与场景素材".to_owned(),
        "右手移动左手视角".to_owned(),
        "准备手机实机联动验证".to_owned(),
    ];
    titles.resize(9, "未展示".to_owned());
    assert!(state.set_running_agent_titles(titles.clone()));
    assert!(!state.set_running_agent_titles(titles.clone()));
    assert_eq!(
        state.input_divider(120, false),
        "Agents · 9 running · 整理真实 NPC 与场景素材  /  右手移动左手视角  /  准备手机实机联动验证  /  +6"
    );
    titles[0] = "检查地图".to_owned();
    assert!(state.set_running_agent_titles(titles));
    assert!(state.input_divider(120, false).contains("检查地图"));
    assert!(state.set_running_agent_titles(Vec::new()));
    assert_eq!(state.input_divider(12, false), "─".repeat(12));
    assert!(!state.set_running_agent_titles(Vec::new()));
}

#[test]
fn agent_divider_preserves_counts_on_narrow_cjk_rows() {
    let mut state = State::default();
    state.set_running_agent_titles(vec!["准备手机实机联动验证".to_owned(); 9]);
    assert_eq!(state.input_divider(1, false), "9");
    assert_eq!(state.input_divider(9, false), "9 running");
    assert_eq!(state.input_divider(31, false), "Agents · 9 running · 准…  /  +8");
    assert_eq!(
        state.input_divider(47, false),
        "Agents · 9 running · 准…  /  准…  /  准…  /  +6"
    );
    for width in 0..=100 {
        let row = state.input_divider(width, false);
        assert!(row.width() <= width, "{width}: {row}");
        assert!(!row.chars().any(char::is_control));
    }
}

#[test]
fn agent_divider_keeps_titles_on_one_line_without_terminal_controls() {
    let mut state = State::default();
    state.set_running_agent_titles(vec!["整\x1b理\n场景\t素材\r\x07\u{009b}".to_owned()]);
    assert_eq!(state.input_divider(80, false), "Agents · 1 running · 整理 场景 素材");
}

fn pending_update(recommended: bool) -> State {
    State {
        update: StartupUpdate::Pending(crate::update::UpdateNotice {
            latest_version: "1.2.3".into(),
            recommended, notes: String::new() }),
        ..State::default()
    }
}

#[test]
fn audit_ui_multiline_update_pages_preserve_text_and_option_rows() {
    let mut state = pending_update(true);
    if let StartupUpdate::Pending(notice) = &mut state.update {
        notice.notes = "alpha\rbravo\n\ncharlie\tdelta\x07".into();
    }
    assert!(state.show_update(false));
    let mut pages = String::new();
    for index in 0..100 {
        let StartupUpdate::Prompt { page, .. } = &mut state.update else { unreachable!() };
        *page = index;
        let (view, items) = update_view(&mut state, 14).unwrap();
        if !matches!(state.update, StartupUpdate::Prompt { page, .. } if page == index) { break; }
        assert!(!view.page.chars().any(char::is_control), "{:?}", view.page);
        assert!(view.page.width() <= 14);
        assert_eq!(items.len(), 3);
        pages.push_str(&view.page);
    }
    assert!(pages.split_whitespace().collect::<Vec<_>>().join(" ").contains("alpha bravo charlie delta"));
}

#[test]
fn audit_ui_short_resize_settles_and_recovers() {
    let mut out = Screen::new(Vec::new(), true);
    let mut state = State::default();
    out.append("history\n").unwrap();
    state.insert("draft");
    for rows in 1..=4 {
        let cols = 60 + rows;
        out.writer.clear();
        draw_input_at(&mut out, &mut state, cols, rows).unwrap();
        assert!(!grid_changed(&out, cols, rows), "height {rows}");
        let frame = std::str::from_utf8(&out.writer).unwrap();
        assert!(frame.contains("\x1b[r") && !frame.contains("\x1b[1;1r"));
        out.writer.clear();
        draw_input_at(&mut out, &mut state, cols, rows).unwrap();
        assert!(!out.writer.windows(3).any(|w| w == b"\x1b[r"));
    }
    out.writer.clear();
    draw_input_at(&mut out, &mut state, 64, 24).unwrap();
    let frame = std::str::from_utf8(&out.writer).unwrap();
    assert!(frame.contains("\x1b[1;21r") && frame.contains("history") && frame.contains("draft"));
}

#[test]
fn startup_update_waits_for_idle_without_changing_the_draft() {
    let mut state = pending_update(false);
    assert!(!state.show_update(true));
    state.insert("/up");
    assert!(!state.show_update(false));
    assert_eq!(state.draft, "/up");
    state.fill_draft(String::new());
    state.search = Some(Search::default());
    assert!(!state.show_update(false));
    state.search = None;
    state.scroll = Some(0);
    assert!(!state.show_update(false));
    state.scroll = None;
    state.picker = Some(Picker::view("test", String::new()));
    assert!(!state.show_update(false));
    state.picker = None;
    assert!(state.show_update(false));
    state.insert("1");
    assert!(state.draft.is_empty());
    assert!(
        !choice_view(&mut state, 100)
            .unwrap()
            .0
            .page
            .contains(crate::t!("包含重要修复"))
    );
}

#[test]
fn startup_update_shortcuts_and_wrapping_confirm_once() {
    use KeyCode::*;
    for (keys, choice) in [
        (vec![Char('1')], 1),
        (vec![Char('2')], 2),
        (vec![Char('3')], 3),
        (vec![Esc], 2),
        (vec![Up, Enter], 3),
        (vec![Down, Enter], 2),
        (vec![Up, Down, Enter], 1),
    ] {
        let mut state = pending_update(true);
        assert!(state.show_update(false));
        let (last, arrows) = keys.split_last().unwrap();
        for &code in arrows {
            assert!(matches!(key(&mut state, code), Action::None));
        }
        match key(&mut state, *last) {
            Action::InstallUpdate => assert_eq!(choice, 1),
            Action::None => assert_eq!(choice, 2),
            Action::IgnoreUpdate(version) => {
                assert_eq!(choice, 3);
                assert_eq!(version, "1.2.3");
            }
            _ => panic!("unexpected update action"),
        }
        assert!(choice_view(&mut state, 100).is_none());
        assert!(!state.show_update(false));
    }
}

#[test]
fn startup_update_renders_in_both_layouts_and_plain_output() {
    let mut state = pending_update(true);
    assert!(state.show_update(false));
    key(&mut state, KeyCode::Up);
    let (view, items) = choice_view(&mut state, 100).unwrap();
    for mode in 0..3 {
        let mut out = Screen::new(Vec::new(), mode != 2);
        match mode {
            0 => list_rows(&mut out, &view, &items, true, Theme::default(), 24, 100),
            1 => list_inline(&mut out, &view, &items, true, Theme::default(), 24, 100),
            _ => plain_input(&mut out, &mut state),
        }
        .unwrap();
        let text = String::from_utf8(out.writer).unwrap();
        for part in [
            "v1.2.3",
            env!("CARGO_PKG_VERSION"),
            crate::t!("包含重要修复"),
            "SHA-256",
            "1. ",
            "2. ",
            "3. ",
            "Esc",
        ] {
            assert!(text.contains(part), "{text:?}");
        }
        assert!(text.contains(if mode == 2 { "> 3." } else { "[3." }));
    }
}

#[test]
fn startup_update_background_tasks_only_report_once() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut state = State::default();
    for available in [false, true] {
        state.update = StartupUpdate::Checking(rt.spawn(async move {
            available.then(|| crate::update::UpdateNotice {
                latest_version: "1.2.3".into(),
                recommended: true, notes: String::new() })
        }));
        assert!(state.update.poll(rt.handle()).is_none());
        assert!(!state.show_update(false));
        rt.block_on(tokio::task::yield_now());
        assert!(state.update.poll(rt.handle()).is_none());
        assert_eq!(state.show_update(false), available);
    }
    assert!(matches!(
        key(&mut state, KeyCode::Enter),
        Action::InstallUpdate
    ));
    state.update = StartupUpdate::Installing(rt.spawn(async { Ok("installed".into()) }));
    assert!(state.update.poll(rt.handle()).is_none());
    assert!(!state.show_update(false));
    assert!(!matches!(
        key(&mut state, KeyCode::Char('1')),
        Action::InstallUpdate
    ));
    rt.block_on(tokio::task::yield_now());
    assert_eq!(
        state.update.poll(rt.handle()).unwrap().unwrap(),
        "installed"
    );
    assert!(state.update.poll(rt.handle()).is_none());
}

#[test]
fn startup_update_displays_install_success_and_failure() {
    let mut out = Screen::new(Vec::new(), false);
    update_result(&mut out, Ok("installed".into())).unwrap();
    update_result(&mut out, Err("checksum mismatch".into())).unwrap();
    let text = String::from_utf8(out.writer).unwrap();
    assert!(text.contains("· installed"));
    assert!(text.contains('✗') && text.contains("checksum mismatch"));
}

#[test]
fn untrusted_output_and_bounded_drafts() {
    assert_eq!(safe("a\x1b[2J\r\x07\u{009b}\nb\t"), "a[2J\nb\t");
    let mut state = State::default();
    state.insert(&"中".repeat(30_000));
    assert!(state.draft.is_empty() && state.paste_overflow);
    assert!(matches!(key(&mut state, KeyCode::Enter), Action::None));
    let mut output = Screen::new(Vec::new(), true);
    output.width = 120;
    output.density = Density::Compact;
    user_line(&mut output, "test\x1b[2J").unwrap();
    assert!(output.writer.starts_with(b"\r\n\x1b[94m"));
    assert!(!output.writer.windows(4).any(|bytes| bytes == b"\x1b[2J"));

    let mut rich = Screen::new(Vec::new(), true);
    rich.width = 120;
    rich.density = Density::Rich;
    user_line(&mut rich, "test\x1b[2J").unwrap();
    let text = String::from_utf8(rich.writer).unwrap();
    assert!(text.contains("test[2J"));
    assert!(!text.contains("\x1b[2J"));
}

#[test]
fn plain_status_repaints_between_lines_without_overwriting_fragments() {
    let mut out = Screen::new(Vec::new(), false);
    out.width = 25;
    let mut state = State {
        status: "思考中".into(),
        ..State::default()
    };
    let mut reply = Reply::default();
    plain_input(&mut out, &mut state).unwrap();
    out.restore().unwrap();
    reply
        .update(&mut out, Update::Thinking("先看".into()), &mut state.status)
        .unwrap();
    state.insert("草稿");
    plain_input(&mut out, &mut state).unwrap();
    out.restore().unwrap();
    reply
        .update(&mut out, Update::Thinking("文件".into()), &mut state.status)
        .unwrap();
    reply
        .update(
            &mut out,
            Update::Thought(std::time::Duration::from_millis(350).into()),
            &mut state.status,
        )
        .unwrap();
    let text = String::from_utf8(out.writer).unwrap();
    assert!(text.starts_with("\r思考中\r      \r"));
    assert!(text.contains("先看文件\r\n") && (text.contains("▾ 思考 · ") || text.contains("▾ 思考过程 · ")));
    assert!(!text.contains('\x1b'));
}

#[test]
fn plain_input_erases_agent_divider_and_restores_status() {
    let mut out = Screen::new(Vec::new(), false);
    out.width = 25;
    let mut state = State {
        status: "思考中".into(),
        ..State::default()
    };
    state.set_running_agent_titles(vec!["检查地图".into()]);
    plain_input(&mut out, &mut state).unwrap();
    let divider = "Agents · 1 running · 检…";
    assert_eq!(out.plain_draft, divider.width());

    state.set_running_agent_titles(Vec::new());
    plain_input(&mut out, &mut state).unwrap();
    assert_eq!(
        String::from_utf8(out.writer).unwrap(),
        format!("\r{divider}\r{}\r\r思考中", " ".repeat(divider.width()))
    );
}

#[test]
fn plain_running_draft_erases_old_cells() {
    let mut out = Screen::new(Vec::new(), false);
    out.width = 25;
    let mut state = State {
        status: "思考中".into(),
        ..State::default()
    };
    state.insert("中文");
    plain_input(&mut out, &mut state).unwrap();
    key(&mut state, KeyCode::Backspace);
    plain_input(&mut out, &mut state).unwrap();
    assert_eq!(
        String::from_utf8(out.writer).unwrap(),
        "\r› 中文\r      \r\r› 中"
    );
}

#[test]
fn live_completion_keeps_resume_arguments() {
    let mut state = State {
        live: true,
        ..State::default()
    };
    state.insert("/resume saved-id");
    assert!(
        matches!(key(&mut state, KeyCode::Enter), Action::Preview(text) if text == "/resume saved-id")
    );
    state.insert("/com");
    assert!(matches!(key(&mut state, KeyCode::Enter), Action::None));
    assert_eq!(state.draft, "/compact");
    assert!(matches!(
        key(&mut state, KeyCode::Enter),
        Action::Run(Command::Compact)
    ));
}

#[test]
fn completion_never_executes_until_exact_enter() {
    let mut s = State::default();
    s.insert("/");
    key(&mut s, KeyCode::Down);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.draft, "/exit");
    assert!(matches!(
        s.key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Repeat
        )),
        Action::None
    ));
    assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Run(Command::Exit)
    ));
    s.insert("/he");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.draft, "/help");
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Run(Command::Help)
    ));
}

#[test]
fn exact_slash_name_outranks_longer_prefix_for_tab_and_enter() {
    let mut s = State::default();
    s.insert("/MODE");
    assert_eq!(s.entries()[s.selected].0, "/mode");
    key(&mut s, KeyCode::Tab);
    assert_eq!(s.draft, "/mode ");
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Run(Command::Local("/mode"))
    ));

    s.insert("/q");
    assert_eq!(s.entries()[s.selected].0, "/q");
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Down);
    assert_eq!(s.entries()[s.selected].0, "/queue");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.draft, "/queue");
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Run(Command::Queue)
    ));
}

#[test]
fn slash_picker_esc_hides_and_tab_or_typing_reopens_like_agy() {
    let mut s = State::default();
    s.insert("/co");
    assert_eq!(s.shown(), Some(Menu::Slash));
    assert_eq!(s.entries()[0].0, "/connect");

    // The first Esc hides the picker and keeps the draft; Tab brings it back untouched.
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.draft, "/co");
    assert_eq!(s.shown(), None, "Esc hides the picker");
    assert!(
        s.entries().is_empty(),
        "nothing is drawn while it is hidden"
    );
    assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
    assert_eq!(
        s.shown(),
        Some(Menu::Slash),
        "Tab reopens the hidden picker"
    );
    assert_eq!(s.draft, "/co", "without completing");
    assert_eq!(s.selected, 0, "the reopened picker starts at the top");

    // Typing and editing reopen it as well.
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.shown(), None);
    key(&mut s, KeyCode::Backspace);
    assert_eq!(s.draft, "/c");
    assert_eq!(
        s.shown(),
        Some(Menu::Slash),
        "editing brings the picker back"
    );
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.shown(), None);
    key(&mut s, KeyCode::Char('o'));
    assert_eq!(s.draft, "/co");
    assert_eq!(
        s.shown(),
        Some(Menu::Slash),
        "typing brings the picker back"
    );

    // A hidden picker never completes: Enter sends the draft as typed, and the
    // second Esc clears it like before.
    key(&mut s, KeyCode::Esc);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/co"));
    s.insert("/co");
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.draft, "/co");
    key(&mut s, KeyCode::Esc);
    assert!(s.draft.is_empty(), "the second Esc clears the draft");

    // Enter completes the highlighted entry first and runs only an exact name; the
    // completion hides the picker and Tab reopens it without touching the draft.
    s.insert("/co");
    key(&mut s, KeyCode::Down);
    let highlighted = s.entries()[s.selected].0.clone();
    assert_eq!(highlighted, "/copy");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.draft, highlighted);
    assert_eq!(s.shown(), None, "the completion hides the picker");
    assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
    assert_eq!(
        s.shown(),
        Some(Menu::Slash),
        "Tab reopens it after a completion too"
    );
    assert_eq!(s.draft, highlighted);
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Run(Command::Copy)
    ));
    assert!(s.draft.is_empty());
    assert_eq!(s.history.last(), Some(&highlighted));
}

#[test]
fn history_browses_past_slash_commands_and_restores_the_draft() {
    let mut s = State::default();
    for command in ["/pwd", "/status"] {
        s.insert(command);
        key(&mut s, KeyCode::Enter);
    }
    s.insert("草稿");
    for (code, expected) in [
        (KeyCode::Up, "/status"),
        (KeyCode::Left, "/status"),
        (KeyCode::Up, "/pwd"),
        (KeyCode::Down, "/status"),
        (KeyCode::Down, "草稿"),
    ] {
        key(&mut s, code);
        assert_eq!(s.draft, expected);
    }
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Esc);
    key(&mut s, KeyCode::Esc);
    key(&mut s, KeyCode::Down);
    assert!(s.draft.is_empty());
}

#[test]
fn unicode_editing_paste_and_cancel() {
    let mut s = State::default();
    s.insert("中文\x1b\n\r\t\x03");
    assert_eq!(s.draft, "中文\n\n\t");
    key(&mut s, KeyCode::Backspace);
    key(&mut s, KeyCode::Backspace);
    key(&mut s, KeyCode::Backspace);
    assert_eq!(s.draft, "中文");
    key(&mut s, KeyCode::Backspace);
    assert_eq!(s.draft, "中");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "中"));
    s.insert("/help");
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.draft, "/help", "the first Esc only hides the picker");
    key(&mut s, KeyCode::Esc);
    assert!(s.draft.is_empty());
    assert!(matches!(
        s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Action::None
    ));
    assert!(matches!(
        s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Action::Run(Command::Exit)
    ));
}

#[test]
fn cursor_editing_and_history_restore_unsent_draft() {
    let mut s = State::default();
    s.insert("中🙂文");
    key(&mut s, KeyCode::Left);
    key(&mut s, KeyCode::Backspace);
    s.insert("好\n");
    assert_eq!(s.draft, "中好\n文");
    key(&mut s, KeyCode::Home);
    key(&mut s, KeyCode::Delete);
    key(&mut s, KeyCode::End);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "好\n文"));
    s.insert("未发送🙂");
    key(&mut s, KeyCode::Up);
    assert_eq!(s.draft, "好\n文");
    key(&mut s, KeyCode::Down);
    assert_eq!(s.draft, "未发送🙂");
    assert_eq!(s.cursor, s.draft.len());
}

#[test]
fn connect_completion_does_not_execute_and_arguments_survive() {
    let mut s = State::default();
    s.insert("/conn");
    s.complete(0);
    assert_eq!(s.draft, "/connect ");
    assert_eq!(s.cursor, s.draft.len());
    s.insert("local");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/connect local"));
}

#[test]
fn effort_and_thinking_complete_with_argument_space_and_keep_typed_levels() {
    let mut s = State::default();
    s.insert("/effo");
    s.complete(0);
    assert_eq!(s.draft, "/effort ");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Local("/effort"))));
    s.insert("/effort high");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/effort high"));
    s.insert("/thin");
    s.complete(0);
    assert_eq!(s.draft, "/thinking ");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Local("/thinking"))));
    s.insert("/thinking off");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/thinking off"));
    assert_eq!(s.parse("/effort high"), Some((Command::Local("/effort"), "high")));
    assert_eq!(s.parse("/variants low"), Some((Command::Local("/variants"), "low")));
    assert_eq!(s.parse("/thinking off"), Some((Command::Local("/thinking"), "off")));
    assert_eq!(s.parse("/effort"), Some((Command::Local("/effort"), "")));
    assert_eq!(s.parse("/thinking"), Some((Command::Local("/thinking"), "")));
}

#[test]
fn required_argument_commands_complete_on_enter_instead_of_running_empty() {
    for (typed, full) in [
        ("/ren", "/rename"),
        ("/rename", "/rename"),
        ("/plan", "/plan"),
        ("/goal", "/goal"),
        ("/btw", "/btw"),
        ("/boost", "/boost"),
        ("/read", "/read"),
        ("/remember", "/remember"),
        ("/forget", "/forget"),
    ] {
        let mut s = State::default();
        s.insert(typed);
        assert!(s.shown().is_some(), "{typed}: menu must be open");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None), "{typed}");
        assert_eq!(s.draft, format!("{full} "), "{typed}");
        assert_eq!(s.cursor, s.draft.len());
        assert_eq!(s.shown(), None, "{typed}: menu must close");
        assert!(s.history.is_empty(), "{typed}: nothing was submitted");
        s.insert("我的标题");
        let action = key(&mut s, KeyCode::Enter);
        let Action::Preview(text) = &action else {
            panic!("{typed} + argument: unexpected action")
        };
        assert_eq!(text.as_str(), format!("{full} 我的标题").as_str(), "{typed}");
        assert_eq!(
            s.parse(text),
            Some((s.parse(&format!("{full} x")).unwrap().0, "我的标题")),
            "{typed}"
        );
    }
    assert_eq!(
        State::default().parse("/rename\u{3000}我的标题"),
        Some((Command::Local("/rename"), "我的标题"))
    );
    for typed in ["/rename", "/rename "] {
        let mut s = State::default();
        s.insert(typed);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None), "{typed:?}");
        assert_eq!(s.draft, "/rename ", "{typed:?}");
        assert_eq!(s.cursor, s.draft.len());
        s.insert("我的标题");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/rename 我的标题"));
    }
}

#[test]
fn optional_argument_commands_keep_enter_behavior() {
    assert!(!command_requires_arg(Command::Models));
    assert!(!command_requires_arg(Command::Resume));
    assert!(!command_requires_arg(Command::Local("/mode")));
    assert!(!command_requires_arg(Command::Help));
    assert!(!command_requires_arg(Command::Exit));
    let mut s = State::default();
    s.insert("/mode");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Local("/mode"))));
    assert_eq!(s.draft, "");
    s.insert("/help");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Help)));
    s.insert("/exit");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Exit)));
    s.insert("/models");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Models)));
    s.insert("/resume");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Resume)));
}

#[test]
fn menu_keeps_core_order_and_registers_every_extra_after_quit() {
    let names: Vec<&str> = COMMANDS.iter().map(|(_, name, _)| *name).collect();
    assert_eq!(
        names[..DEFAULT_HELP_COUNT],
        [
            "/help",
            "/exit",
            "/clear",
            "/connect",
            "/list",
            "/new",
            "/resume",
            "/history",
            "/copy",
            "/copy-mode",
            "/compact",
            "/sessions",
            "/models",
            "/status",
            "/agents",
            "/timeline",
            "/continue",
            "/quit",
        ]
    );
    // The canonical extras in order; an alias row points at one of them and is
    // covered by the registered check below.
    let extras: Vec<&str> = COMMANDS[DEFAULT_HELP_COUNT..]
        .iter()
        .filter_map(|(command, name, _)| match command {
            Command::Local(extra) if *extra == *name => Some(*name),
            _ => None,
        })
        .collect();
    assert_eq!(
        extras,
        [
            "/rename",
            "/fork",
            "/undo",
            "/redo",
            "/export",
            "/effort",
            "/thinking",
            "/mode",
            "/tasks",
            "/cd",
            "/diff",
            "/context",
            "/read",
            "/memory",
            "/remember",
            "/forget",
            "/skills",
            "/voice",
            "/desktop",
            "/live",
            "/mcps",
            "/mcp",
            "/verbose",
            "/stats",
            "/usage",
            "/cost",
            "/settings",
            "/permissions",
            "/update",
            "/trust",
            "/doctor",
            "/pwd",
            "/pin",
            "/unpin",
            "/density",
            "/add-dir",
            "/hooks",
            "/open",
            "/project",
            "/projects",
            "/debug",
            "/variants",
            "/plugins",
            "/plugin",
            "/workflow",
            "/reload",
            "/language",
        ]
    );
    for (command, name, description) in COMMANDS {
        let registered = match command {
            // An alias carries the command it stands for, which the table registers.
            Command::Local(extra) => *extra == *name || names.contains(extra),
            _ => true,
        };
        assert!(registered, "{name} must carry its own slash name");
        assert!(
            name.starts_with('/') && !description.is_empty()
                && (!name.contains(' ') || matches!(*name, "/mcp doctor" | "/permissions mode autosafe")
                    && State::default().parse(name).is_some_and(|(cmd, arg)| cmd == *command && !arg.is_empty())),
            "{name}"
        );
    }
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "slash names must be unique");
    assert_eq!(
        State {
            snapshot: true,
            ..State::default()
        }
        .commands()
        .iter()
        .map(|(_, name, _)| *name)
        .collect::<Vec<_>>(),
        ["/help", "/exit", "/clear", "/connect", "/list"]
    );
    assert_eq!(parse("/q", COMMANDS), Some((Command::Exit, "")));
    assert_eq!(
        parse("/quit now", COMMANDS),
        Some((Command::Exit, "now")),
        "arguments are passed through; Exit ignores them"
    );
    assert_eq!(parse("/models", COMMANDS), Some((Command::Models, "")));
    assert_eq!(parse("/continue", COMMANDS), Some((Command::Continue, "")));
    assert_eq!(
        names[COMMANDS.len() - 26..],
        [
            "/density",
            "/themes",
            "/add-dir",
            "/hooks",
            "/hook",
            "/open",
            "/project",
            "/projects",
            "/debug",
            "/variants",
            "/plugins",
            "/plugin",
            "/workflow",
            "/worktrees",
            "/reload",
            "/init",
            "/handoff",
            "/boost",
            "/schedule",
            "/title",
            "/language",
            "/lang",
            "/model",
            "/theme",
            "/agent",
            "/q"
        ],
        "the engine lane's commands sit before the /q alias"
    );
    assert_eq!(parse("/title on", COMMANDS), Some((Command::Title, "on")));
    assert_eq!(
        parse("/hooks", COMMANDS),
        Some((Command::Local("/hooks"), ""))
    );
}

#[test]
fn parse_splits_registered_names_from_arguments() {
    let state = State::default();
    assert_eq!(
        state.parse("  /help   关键词  "),
        Some((Command::Help, "关键词"))
    );
    assert_eq!(
        state.parse("/connect local"),
        Some((Command::Connect, "local"))
    );
    assert_eq!(
        state.parse("/connect default local"),
        Some((Command::Connect, "default local"))
    );
    assert_eq!(
        state.parse("/connect remove local"),
        Some((Command::Connect, "remove local"))
    );
    assert_eq!(state.parse("/models beta"), Some((Command::Models, "beta")));
    assert_eq!(
        state.parse("/models default beta"),
        Some((Command::Models, "default beta"))
    );
    assert_eq!(
        state.parse("/rename 我的标题"),
        Some((Command::Local("/rename"), "我的标题"))
    );
    assert_eq!(state.parse("/btw"), Some((Command::Btw, "")));
    assert_eq!(
        state.parse("/settings"),
        Some((Command::Local("/settings"), ""))
    );
    assert_eq!(state.parse("普通输入"), None);
    assert_eq!(state.parse("/unknown"), None);
    let snapshot = State {
        snapshot: true,
        ..State::default()
    };
    assert_eq!(snapshot.parse("/list x"), Some((Command::List, "x")));
    assert_eq!(
        snapshot.parse("/quit"),
        None,
        "snapshot offers five commands only"
    );
}

fn custom(name: &str, body: &str) -> CustomCommand {
    CustomCommand {
        name: name.to_owned(),
        description: body.to_owned(),
        path: format!(".lyon/commands/{name}.md"),
        body: body.to_owned(),
    }
}

fn skill(dir: &str, name: &str, global: bool) -> crate::context::Skill {
    crate::context::Skill {
        name: name.to_owned(),
        description: String::new(),
        location: if global {
            format!("/home/u/.config/lyon-rust/skills/{dir}/SKILL.md")
        } else {
            format!(".lyon/skills/{dir}/SKILL.md")
        },
        global,
        dir: dir.to_owned(),
    }
}

#[test]
fn aliases_resolve_to_the_command_they_stand_for() {
    assert_eq!(
        parse("/skill", COMMANDS),
        Some((Command::Local("/skills"), ""))
    );
    assert_eq!(
        parse("/skill demo", COMMANDS),
        Some((Command::Local("/skills"), "demo"))
    );
    assert_eq!(
        parse("/agent off", COMMANDS),
        Some((Command::Local("/agents"), "off"))
    );
    assert_eq!(
        parse("/hook", COMMANDS),
        Some((Command::Local("/hooks"), ""))
    );
    assert_eq!(
        parse("/worktrees", COMMANDS),
        Some((Command::Worktrees, ""))
    );
    assert_eq!(
        parse("/reload", COMMANDS),
        Some((Command::Local("/reload"), ""))
    );
    let mut s = State::default();
    s.insert("/hook");
    assert!(s.entries()[0].1.starts_with("[需连接]"));
    s.live = true;
    assert_eq!(
        s.entries(),
        [
            ("/hook".to_owned(), "查看工具钩子（/hooks 别名）".to_owned()),
            (
                "/hooks".to_owned(),
                "查看工具钩子（pre_tool / post_tool）".to_owned()
            )
        ],
        "the exact alias ranks first, right beside what it stands for"
    );
    assert!(
        matches!(
            key(&mut s, KeyCode::Enter),
            Action::Run(Command::Local("/hooks"))
        ),
        "Enter on the alias runs the command it stands for"
    );
    let state = State::default();
    for query in ["/reload", "worktree"] {
        assert_eq!(
            help_lines(&state, query).len(),
            1,
            "/help lists the new commands: {query}"
        );
    }
    assert_eq!(help_lines(&state, "reload").len(), 2, "also finds /plugins reload");
    assert_eq!(
        help_lines(&state, "别名").len(),
        7,
        "every alias is listed: mcp, plugin, skill, hook, agent, lang, q"
    );
}

#[test]
fn resolve_answers_builtins_first_then_custom_commands_then_skills() {
    let state = State {
        catalog: Catalog {
            custom: vec![
                custom("notes", "请记录：$ARGUMENTS"),
                custom("help", "not the builtin"),
            ],
            skills: vec![
                skill("demo", "Demo Skill", false),
                skill("demo", "Global demo", true),
                skill("notes", "Shadowed by the command", false),
            ],
            ..Catalog::default()
        },
        ..State::default()
    };
    assert!(
        matches!(state.resolve("/help"), Resolved::Builtin(Command::Help, "")),
        "a builtin shadows a custom command of the same name"
    );
    assert!(matches!(state.resolve("/notes"), Resolved::Custom(c, "") if c.name == "notes"));
    assert!(
        matches!(state.resolve("/notes 今天"), Resolved::Custom(c, "今天") if c.path == ".lyon/commands/notes.md")
    );
    assert!(
        matches!(state.resolve("/demo"), Resolved::Skill(s, "") if s.dir == "demo" && !s.global),
        "the project skill shadows the global one of the same directory"
    );
    assert!(matches!(
        state.resolve("  /demo   请这样做  "),
        Resolved::Skill(s, "请这样做") if s.location == ".lyon/skills/demo/SKILL.md"
    ));
    assert!(matches!(
        state.resolve("/nosuch"),
        Resolved::Unknown("/nosuch")
    ));
    assert_eq!(
        state.parse("/notes"),
        None,
        "parse still answers built-ins only"
    );
    let snapshot = State {
        snapshot: true,
        catalog: state.catalog.clone(),
        ..State::default()
    };
    assert!(
        matches!(snapshot.resolve("/notes"), Resolved::Unknown("/notes")),
        "a snapshot offers five commands only"
    );
    assert_eq!(
        skill_prompt("Demo Skill", ".lyon/skills/demo/SKILL.md", ""),
        "/Demo Skill"
    );
    assert_eq!(
        skill_prompt("Demo Skill", ".lyon/skills/demo/SKILL.md", "请这样做"),
        "/Demo Skill 请这样做"
    );
}

#[test]
fn unknown_names_get_the_nearest_few_instead_of_a_failure() {
    let state = State {
        catalog: Catalog {
            custom: vec![custom("notes", "x")],
            ..Catalog::default()
        },
        ..State::default()
    };
    assert_eq!(
        state.unknown("/hlep"),
        "未找到命令 /hlep，你是不是想输入：/help（输入 /help 查看全部）"
    );
    assert_eq!(
        state.unknown("/note"),
        "未找到命令 /note，你是不是想输入：/notes、/mode（输入 /help 查看全部）",
        "custom commands are suggested too, nearest first"
    );
    assert_eq!(
        state.unknown("/zzzzzzzzzz"),
        "未找到命令 /zzzzzzzzzz（输入 /help 查看全部）"
    );
    let snapshot = State {
        snapshot: true,
        catalog: Catalog {
            custom: vec![custom("notes", "x")],
            ..Catalog::default()
        },
        ..State::default()
    };
    assert_eq!(
        snapshot.unknown("/lis"),
        "未找到命令 /lis，你是不是想输入：/list（输入 /help 查看全部）"
    );
}

/// A project with a `.lyon/skills` directory, removed when the test ends.
struct SkillProject(std::path::PathBuf);

impl SkillProject {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "lyon-terminal-skill-slash-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join(".lyon/skills")).unwrap();
        Self(path)
    }

    /// Writes `.lyon/skills/<dir>/SKILL.md` whose `name` is `name`; the folder.
    fn install(&self, dir: &str, name: &str, description: &str, body: &str) -> std::path::PathBuf {
        let folder = self.0.join(".lyon/skills").join(dir);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
        )
        .unwrap();
        folder
    }

    /// Writes `.lyon/commands/<name>.md`, a custom command taking `$ARGUMENTS`.
    fn command(&self, name: &str, description: &str, body: &str) {
        let folder = self.0.join(".lyon/commands");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join(format!("{name}.md")),
            format!("---\ndescription: {description}\n---\n{body}\n"),
        )
        .unwrap();
    }
}

impl Drop for SkillProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A live state over `project` with the catalog read now, through `project`'s tools.
fn skill_state(project: &SkillProject) -> Result<State> {
    let tools = crate::tools::Tools::new(&project.0, false, false)?;
    Ok(State {
        live: true,
        tools: Some(tools.clone()),
        catalog: Catalog::load(&project.0, Some(&tools)),
        ..State::default()
    })
}

fn skill_index(state: &State, dir: &str) -> usize {
    state.catalog.skills.iter().position(|skill| skill.dir == dir).unwrap_or_else(|| panic!("{dir} is in the catalog"))
}

#[test]
fn skill_slash_25_skill_installed_mid_session_answers_by_name_without_reload() -> Result<()> {
    let project = SkillProject::new("live");
    let tools = crate::tools::Tools::new(&project.0, false, false)?;
    let mut state = State {
        live: true,
        tools: Some(tools.clone()),
        catalog: Catalog::load(&project.0, Some(&tools)),
        ..State::default()
    };
    // The session opened before the skill existed: neither spelling is known.
    for text in ["/ss25-office-assistant", "/办公小助理 整理周报"] {
        assert!(matches!(state.resolve(text), Resolved::Unknown(_)), "{text}");
    }
    // Installed while the session runs: an English directory, a Chinese name. What
    // the loader refuses stays out: a linked folder, a linked SKILL.md, a hidden one.
    project.install(
        "ss25-office-assistant",
        "办公小助理",
        "整理周报",
        "1. 收集本周完成事项\n2. 输出周报",
    );
    #[cfg(unix)]
    {
        let real = project.0.join("elsewhere");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("SKILL.md"), "---\nname: ss25-link-dir\n---\nlinked\n").unwrap();
        std::os::unix::fs::symlink(&real, project.0.join(".lyon/skills/ss25-link-dir")).unwrap();
        std::fs::write(project.0.join("target.md"), "---\nname: ss25-link-file\n---\nlinked\n").unwrap();
        let linked = project.install("ss25-link-file", "ss25-link-file", "d", "linked");
        std::fs::remove_file(linked.join("SKILL.md")).unwrap();
        std::os::unix::fs::symlink(project.0.join("target.md"), linked.join("SKILL.md")).unwrap();
    }
    project.install(".ss25-hidden", "ss25-hidden", "d", "hidden");

    // Keystrokes never reread the disk: typing the line and submitting it from the
    // draft leave the catalog as it was.
    let before = state.catalog.clone();
    state.insert("/办公小助理 整理周报");
    assert!(matches!(
        key(&mut state, KeyCode::Enter),
        Action::Preview(text) if text == "/办公小助理 整理周报"
    ));
    assert_eq!(state.catalog, before, "typing does not reread the project");

    // The submitted line rereads once, through the loader: both spellings reach the
    // skill and the task text after the name is kept.
    state.reread_if_unknown("/办公小助理 整理周报", &project.0, Some(&tools));
    for (text, argument) in [
        ("/办公小助理 整理周报", "整理周报"),
        ("/ss25-office-assistant 整理周报", "整理周报"),
        ("  /办公小助理   整理 周报  ", "整理 周报"),
        ("/办公小助理 ", ""),
    ] {
        assert!(
            matches!(state.resolve(text), Resolved::Skill(skill, found) if skill.dir == "ss25-office-assistant"
                && skill.name == "办公小助理"
                && !skill.global
                && found == argument),
            "{text}"
        );
    }
    let dirs: Vec<&str> = state.catalog.skills.iter().map(|skill| skill.dir.as_str()).collect();
    for refused in ["ss25-link-dir", "ss25-link-file", ".ss25-hidden"] {
        assert!(!dirs.contains(&refused), "the reread keeps the loader's rules: {dirs:?}");
    }

    // A line something already answers does not reread: the skill is gone from disk
    // yet still known; one nothing answers does.
    std::fs::remove_dir_all(project.0.join(".lyon/skills/ss25-office-assistant")).unwrap();
    for text in ["/help", "/办公小助理 整理周报"] {
        state.reread_if_unknown(text, &project.0, Some(&tools));
    }
    assert!(matches!(state.resolve("/办公小助理"), Resolved::Skill(..)));
    state.reread_if_unknown("/ss25-nothing", &project.0, Some(&tools));
    assert!(matches!(state.resolve("/办公小助理"), Resolved::Unknown("/办公小助理")));
    Ok(())
}

#[test]
fn skill_slash_25_skill_name_is_an_alias_below_commands_and_the_directory() {
    let state = State {
        catalog: Catalog {
            custom: vec![custom("notes", "x")],
            skills: vec![
                skill("ss25-office-assistant", "办公小助理", false),
                skill("weekly-report", "周报助手", true),
                skill("help", "help-alias", false),
                skill("skill", "alias-killer", false),
                skill("anything", "notes", false),
                skill("report", "日报", false),
                skill("daily", "report", true),
            ],
            ..Catalog::default()
        },
        ..State::default()
    };
    // The built-in table with its aliases, then the custom commands, keep precedence.
    assert!(matches!(state.resolve("/help"), Resolved::Builtin(Command::Help, "")));
    assert!(matches!(state.resolve("/skill"), Resolved::Builtin(Command::Local("/skills"), "")));
    assert!(matches!(state.resolve("/notes"), Resolved::Custom(c, "") if c.name == "notes"));
    // The frontmatter name addresses the skill like its directory does.
    for name in ["/办公小助理", "/ss25-office-assistant"] {
        assert!(
            matches!(state.resolve(name), Resolved::Skill(s, "") if s.dir == "ss25-office-assistant" && s.name == "办公小助理"),
            "{name}"
        );
    }
    assert!(
        matches!(state.resolve("/周报助手"), Resolved::Skill(s, "") if s.dir == "weekly-report" && s.global),
        "a global skill by name"
    );
    // A directory outranks another skill's name, so `/report` keeps its meaning.
    assert!(matches!(state.resolve("/report"), Resolved::Skill(s, "") if s.dir == "report"));
    assert!(matches!(state.resolve("/日报"), Resolved::Skill(s, "") if s.dir == "report"));
    assert!(matches!(state.resolve("/daily"), Resolved::Skill(s, "") if s.dir == "daily" && s.name == "report"));
    // The match is exact, as `load_skill` is.
    assert!(matches!(state.resolve("/办公小助理x"), Resolved::Unknown("/办公小助理x")));
    assert_eq!(
        state.unknown("/办公小助理x"),
        "未找到命令 /办公小助理x（输入 /help 查看全部）"
    );
    // A snapshot offers its five commands only, by either spelling, and never rereads.
    let project = SkillProject::new("snapshot");
    project.install("ss25-office-assistant", "办公小助理", "d", "body");
    let mut snapshot = State {
        snapshot: true,
        catalog: state.catalog.clone(),
        ..State::default()
    };
    for text in ["/办公小助理", "/ss25-office-assistant", "/notes"] {
        assert!(
            matches!(snapshot.resolve(text), Resolved::Unknown(name) if name == text),
            "{text}"
        );
    }
    snapshot.reread_if_unknown("/办公小助理", &project.0, None);
    assert_eq!(snapshot.catalog, state.catalog, "a snapshot stays read-only");
}

#[test]
fn skill_slash_25_picker_fill_and_typed_name_reach_the_same_turn() -> Result<()> {
    let project = SkillProject::new("picker");
    project.install(
        "ss25-office-assistant",
        "办公小助理",
        "整理周报",
        "1. 收集本周完成事项\n2. 输出周报",
    );
    let tools = crate::tools::Tools::new(&project.0, false, false)?;
    let skills = crate::context::skill_list(&tools);
    let office = skills
        .iter()
        .find(|skill| skill.dir == "ss25-office-assistant")
        .cloned()
        .expect("the project skill is listed");
    let fresh = || State {
        live: true,
        tools: Some(tools.clone()),
        catalog: Catalog::load(&project.0, Some(&tools)),
        ..State::default()
    };
    // `/skills` lists the name; Enter fills the draft with it.
    let mut picked = fresh();
    picked.picker = Some(Picker::skills(skills, String::new()));
    picked.selected = picked
        .picker
        .as_ref()
        .unwrap()
        .entries()
        .iter()
        .position(|(label, _)| label == "办公小助理")
        .unwrap();
    assert!(matches!(key(&mut picked, KeyCode::Enter), Action::None));
    assert!(picked.picker.is_none());
    assert_eq!(picked.draft, "/办公小助理 ");
    picked.insert("整理周报");
    assert_eq!(picked.draft, "/办公小助理 整理周报");
    // The same line typed from scratch, submitted from the draft.
    let mut typed = fresh();
    typed.insert("/办公小助理 整理周报");
    let Action::Preview(text) = key(&mut typed, KeyCode::Enter) else {
        panic!("Enter submits the draft as typed")
    };
    // What the preview fills for the directory spelling: the name, then the task text.
    let prompt = skill_prompt(&office.name, &office.location, "整理周报");

    let (_rt, chat) =
        crate::commands::fixture_chat(&project.0, &project.0.join("sessions.db"), "http://127.0.0.1:1")?;
    let turn = |state: &State, text: &str| match state.resolve(text) {
        Resolved::Skill(skill, argument) => expand_skill_turn(&chat, skill, argument),
        _ => panic!("{text:?} did not reach the skill"),
    };
    let from_picker = turn(&picked, &picked.draft);
    assert_eq!(
        from_picker,
        "[Skill: 办公小助理]\n---\nname: 办公小助理\ndescription: 整理周报\n---\n\
         1. 收集本周完成事项\n2. 输出周报\n\n整理周报",
        "the skill's file, then the task text as typed"
    );
    assert_eq!(turn(&typed, &text), from_picker, "typed directly");
    assert_eq!(prompt, "/办公小助理 整理周报");
    assert_eq!(turn(&typed, &prompt), from_picker, "through the preview's fill");
    assert_eq!(turn(&typed, "/ss25-office-assistant 整理周报"), from_picker, "by directory");
    Ok(())
}

#[test]
fn skill_slash_25_skills_picker_avoids_custom_and_crossed_name_conflicts() -> Result<()> {
    let project = SkillProject::new("slash-conflicts");
    project.command("notes", "自定义笔记", "CUSTOM-BODY $ARGUMENTS");
    project.command("blocked", "重名命令", "BLOCKED-CUSTOM $ARGUMENTS");
    project.install("ss25-memo", "notes", "备忘录", "SKILL-MEMO-BODY");
    project.install("report", "日报", "日报技能", "SKILL-DAILY-BODY");
    project.install("daily", "report", "日报别名", "SKILL-DAILY-ALIAS-BODY");
    project.install("notes", "办公小助理", "目录冲突", "SKILL-NOTES-DIR-BODY");
    project.install("blocked", "blocked", "完全重名", "SKILL-BLOCKED-BODY");
    let tools = crate::tools::Tools::new(&project.0, false, false)?;
    let mut state = State {
        live: true,
        tools: Some(tools.clone()),
        catalog: Catalog::load(&project.0, Some(&tools)),
        ..State::default()
    };
    let (_rt, chat) =
        crate::commands::fixture_chat(&project.0, &project.0.join("sessions.db"), "http://127.0.0.1:1")?;
    let pick = |state: &mut State, label: &str, extra: &str| -> Result<String> {
        state.picker = Some(Picker::skills(state.catalog.skills.clone(), String::new()));
        state.selected = state
            .picker
            .as_ref()
            .unwrap()
            .entries()
            .iter()
            .position(|(entry, _)| entry == label)
            .unwrap_or_else(|| panic!("{label} is listed in /skills"));
        assert!(matches!(key(state, KeyCode::Enter), Action::None));
        assert!(state.picker.is_none());
        assert!(state.draft.starts_with('/') && state.draft.ends_with(' '), "picked draft: {:?}", state.draft);
        state.insert(extra);
        let draft = state.draft.clone();
        let Action::Preview(text) = key(state, KeyCode::Enter) else {
            panic!("{draft:?} submits on Enter")
        };
        assert_eq!(text, draft, "the selected line is submitted as edited");
        let Resolved::Skill(skill, argument) = state.resolve(&text) else {
            panic!("{text:?} reaches a skill instead of a custom command")
        };
        assert_eq!(argument, extra.trim(), "{text:?} keeps the task arguments");
        Ok(expand_skill_turn(&chat, skill, argument))
    };

    // A skill named like a custom command is selected through its directory alias.
    let body = pick(&mut state, "notes", "整理 周报")?;
    assert!(body.contains("SKILL-MEMO-BODY") && body.ends_with("整理 周报"), "{body}");
    assert!(!body.contains("CUSTOM-BODY"), "{body}");

    // Crossed directory/display names must resolve to the selected skill's own file.
    let body = pick(&mut state, "report", "别名任务")?;
    assert!(body.contains("SKILL-DAILY-ALIAS-BODY") && body.ends_with("别名任务"), "{body}");
    assert!(!body.contains("SKILL-DAILY-BODY"), "{body}");
    let body = pick(&mut state, "日报", "日报任务")?;
    assert!(body.contains("SKILL-DAILY-BODY") && body.ends_with("日报任务"), "{body}");
    assert!(!body.contains("SKILL-DAILY-ALIAS-BODY"), "{body}");
    let body = pick(&mut state, "办公小助理", "目录任务")?;
    assert!(body.contains("SKILL-NOTES-DIR-BODY") && body.ends_with("目录任务"), "{body}");

    // A skill whose name and directory both collide with a custom command still runs
    // its own content through the exact reference fallback.
    let body = pick(&mut state, "blocked", "精确任务")?;
    assert!(body.contains("SKILL-BLOCKED-BODY") && body.ends_with("精确任务"), "{body}");
    assert!(!body.contains("BLOCKED-CUSTOM"), "{body}");

    // Direct typing keeps the documented precedence: built-ins, then custom commands.
    assert!(matches!(state.resolve("/notes"), Resolved::Custom(c, "") if c.name == "notes"));
    assert!(matches!(state.resolve("/blocked x"), Resolved::Custom(c, "x") if c.name == "blocked"));
    assert!(matches!(state.resolve("/report"), Resolved::Skill(s, "") if s.dir == "report"));
    assert!(matches!(state.resolve("/daily"), Resolved::Skill(s, "") if s.dir == "daily"));
    Ok(())
}

#[test]
fn skill44_slash_menu_lists_a_skill_installed_mid_session_and_never_takes_over_a_command() -> Result<()> {
    let project = SkillProject::new("slash-menu");
    project.command("notes", "笔记", "记录：$ARGUMENTS");
    let mut state = skill_state(&project)?;
    let tools = state.tools.clone();
    // Installed after the session read its catalog: a Chinese name in an English
    // directory, one without a name, and three whose names would take over a command
    // or another skill's directory.
    project.install("ss25-office-assistant", "办公小助理", "整理周报", "1. 收集\n2. 输出");
    project.install("ss25-plain", "", "没有名字的技能", "plain");
    project.install("ss25-rescue", "help", "d", "body");
    project.install("ss25-memo", "notes", "d", "body");
    project.install("report", "日报", "d", "body");
    project.install("daily", "report", "d", "body");

    // The menu does not know them yet.
    state.fill_draft("/".to_owned());
    let names: Vec<String> = state.entries().into_iter().map(|(name, _)| name).collect();
    assert!(names.iter().any(|name| name == "/notes"), "the custom command read at start-up");
    for missing in ["/办公小助理", "/日报", "/ss25-plain"] {
        assert!(!names.iter().any(|name| name == missing), "{missing} is not known before the menu opens");
    }

    // Typing `/` is what opens the menu: the loop rereads the catalog once for that,
    // and the menu lists built-ins, then the custom command, then the skills.
    state.fill_draft(String::new());
    assert!(matches!(key(&mut state, KeyCode::Char('/')), Action::None));
    state.reread_on_slash_open(false, &project.0, tools.as_ref());
    let rows = state.entries();
    let at = |label: &str| {
        rows.iter().position(|(name, _)| name == label).unwrap_or_else(|| panic!("{label} is listed: {rows:?}"))
    };
    let notes = at("/notes");
    let last_builtin =
        rows.iter().rposition(|(name, _)| state.commands().iter().any(|(_, builtin, _)| builtin == name)).unwrap();
    assert!(last_builtin < notes, "the built-ins come first");
    for (label, description) in [
        ("/办公小助理", "整理周报"),
        ("/ss25-plain", "没有名字的技能"),
        ("/ss25-rescue", "d"),
        ("/ss25-memo", "d"),
        ("/日报", "d"),
        ("/daily", "d"),
    ] {
        assert!(notes < at(label), "{label} comes after the custom command");
        assert_eq!(rows[at(label)].1, description);
    }
    assert_eq!(rows.iter().filter(|(name, _)| name == "/help").count(), 1, "`/help` stays the built-in's");
    assert_eq!(rows.iter().filter(|(name, _)| name == "/notes").count(), 1, "`/notes` stays the custom command's");

    // The search finds a skill by its name and by its directory alike.
    for (query, dir, label) in [
        ("/办公", "ss25-office-assistant", "/办公小助理"),
        ("/ss25-of", "ss25-office-assistant", "/办公小助理"),
        ("/日报", "report", "/日报"),
        ("/report", "report", "/日报"),
        ("/daily", "daily", "/daily"),
        ("/ss25-plain", "ss25-plain", "/ss25-plain"),
    ] {
        state.fill_draft(query.to_owned());
        assert_eq!(state.candidates().first(), Some(&Entry::Skill(skill_index(&state, dir))), "{query}");
        assert_eq!(state.entries()[0].0, label, "{query}");
    }
    // A skill named like a command, or like another skill's directory, is not listed
    // under that word: the query is answered by what owns the word and the skill
    // stays reachable only through its directory.
    for (query, hidden, shown) in [
        ("/help", "ss25-rescue", "/help"),
        ("/notes", "ss25-memo", "/notes"),
        ("/report", "daily", "/日报"),
    ] {
        state.fill_draft(query.to_owned());
        let found = state.candidates();
        assert!(!found.contains(&Entry::Skill(skill_index(&state, hidden))), "{query}: {found:?}");
        assert_eq!(state.entries()[0].0, shown, "{query}");
    }
    state.fill_draft("/report".to_owned());
    assert_eq!(state.candidates().first(), Some(&Entry::Skill(skill_index(&state, "report"))));

    // A keystroke after the opening does not reread: the skill is gone from disk and
    // the menu keeps it; opening the menu again is what drops it.
    std::fs::remove_dir_all(project.0.join(".lyon/skills/ss25-office-assistant")).unwrap();
    let before = state.catalog.clone();
    let was_slash = state.draft.starts_with('/');
    assert!(matches!(key(&mut state, KeyCode::Char('x')), Action::None));
    state.reread_on_slash_open(was_slash, &project.0, tools.as_ref());
    assert_eq!(state.catalog, before, "a keystroke after the opening reads nothing");
    state.fill_draft("/办公".to_owned());
    assert_eq!(state.entries()[0].0, "/办公小助理");
    state.fill_draft(String::new());
    key(&mut state, KeyCode::Char('/'));
    state.reread_on_slash_open(false, &project.0, tools.as_ref());
    assert_ne!(state.catalog, before, "opening the menu rereads once");
    state.fill_draft("/办公".to_owned());
    assert!(!state.candidates().iter().any(|entry| matches!(entry, Entry::Skill(_))));

    // A snapshot offers its five built-ins only and rereads nothing.
    let mut snapshot = State { snapshot: true, catalog: before.clone(), ..State::default() };
    snapshot.fill_draft("/".to_owned());
    let names: Vec<String> = snapshot.entries().into_iter().map(|(name, _)| name).collect();
    assert!(
        names.iter().all(|name| snapshot.commands().iter().any(|(_, builtin, _)| builtin == name)),
        "a snapshot lists built-ins only: {names:?}"
    );
    snapshot.fill_draft("/办公".to_owned());
    assert!(!snapshot.candidates().iter().any(|entry| matches!(entry, Entry::Skill(_))));
    let read_only = snapshot.catalog.clone();
    snapshot.reread_on_slash_open(false, &project.0, None);
    assert_eq!(snapshot.catalog, read_only, "a snapshot stays read-only");
    Ok(())
}

#[test]
fn skill44_chinese_directory_named_like_its_display_name_works_on_all_paths() -> Result<()> {
    let project = SkillProject::new("slash-chinese-dir");
    let mut state = skill_state(&project)?;
    let tools = state.tools.clone();
    project.install("周报小助理", "周报小助理", "整理周报", "1. 收集\n2. 输出");
    // Bare `/` rereads when it opens the menu and lists the skill once.
    state.fill_draft(String::new());
    key(&mut state, KeyCode::Char('/'));
    state.reread_on_slash_open(false, &project.0, tools.as_ref());
    assert_eq!(
        state.entries().iter().filter(|(name, _)| name == "/周报小助理").count(),
        1,
        "a Chinese directory equal to the display name is listed once"
    );
    // `/办公` style prefix + Tab completes to the display name with a space for a task.
    state.fill_draft("/周报".to_owned());
    assert_eq!(state.entries()[0].0, "/周报小助理");
    assert!(matches!(key(&mut state, KeyCode::Tab), Action::None));
    assert_eq!(state.draft, "/周报小助理 ");
    // Direct input and directory spelling reach the same skill and keep the task text.
    let Resolved::Skill(by_name, argument) = state.resolve("/周报小助理 整理周报") else {
        panic!("the Chinese name reaches the skill")
    };
    assert_eq!((by_name.dir.as_str(), argument), ("周报小助理", "整理周报"));
    assert!(matches!(state.resolve("/周报小助理"), Resolved::Skill(skill, "") if skill.dir == "周报小助理"));
    // `/skills` lists the same skill; its fill is the same line direct input uses.
    let list = crate::context::skill_list(tools.as_ref().unwrap());
    let picker = Picker::skills(list, String::new());
    assert!(picker.items.iter().any(|choice| choice.label == "周报小助理"));
    // A snapshot still offers only built-ins for the Chinese directory.
    let mut snapshot = State { snapshot: true, catalog: state.catalog.clone(), ..State::default() };
    snapshot.fill_draft("/".to_owned());
    assert!(snapshot.entries().iter().all(|(name, _)| snapshot.commands().iter().any(|(_, b, _)| b == name)));
    assert!(matches!(snapshot.resolve("/周报小助理"), Resolved::Unknown("/周报小助理")));
    Ok(())
}

#[test]
fn skill44_tab_completes_the_chinese_name_and_enter_dispatches_the_skill() -> Result<()> {
    let project = SkillProject::new("slash-tab");
    project.install("ss25-office-assistant", "办公小助理", "整理周报", "1. 收集\n2. 输出");
    project.install("ss25-plain", "", "d", "plain");
    let mut state = skill_state(&project)?;
    // Tab on the Chinese prefix completes the name, with room for the task.
    state.fill_draft("/办公".to_owned());
    assert_eq!(state.candidates().first(), Some(&Entry::Skill(skill_index(&state, "ss25-office-assistant"))));
    assert!(matches!(key(&mut state, KeyCode::Tab), Action::None));
    assert_eq!(state.draft, "/办公小助理 ");
    assert_eq!(state.cursor, state.draft.len());
    // Tab on the directory spelling completes the row's word, the name the picker
    // shows; a skill without a name of its own completes to its directory.
    for (typed, completed) in [("/ss25-of", "/办公小助理 "), ("/ss25-pl", "/ss25-plain ")] {
        state.fill_draft(String::new());
        state.insert(typed);
        assert!(matches!(key(&mut state, KeyCode::Tab), Action::None), "{typed}");
        assert_eq!(state.draft, completed);
    }
    // Enter on the name typed in full dispatches the line as typed, in either spelling,
    // with a task or without: nothing of the menu is substituted for it.
    for text in ["/办公小助理", "/ss25-office-assistant", "/办公小助理 整理周报"] {
        state.fill_draft(text.to_owned());
        let Action::Preview(submitted) = key(&mut state, KeyCode::Enter) else {
            panic!("{text}: Enter dispatches the line")
        };
        assert_eq!(submitted, text);
        assert!(state.draft.is_empty(), "{text}");
    }
    // Enter on the menu's row while the name is still partial completes it, the way a
    // custom command's row does.
    state.fill_draft(String::new());
    state.insert("/办公");
    assert!(matches!(key(&mut state, KeyCode::Enter), Action::None));
    assert_eq!(state.draft, "/办公小助理 ");
    // No-argument Enter: the first Enter prepares the line, the second sends the skill
    // with an empty task instead of leaving an unknown or bare command.
    state.fill_draft("/办公小助理".to_owned());
    let Action::Preview(first) = key(&mut state, KeyCode::Enter) else {
        panic!("first Enter prepares the no-argument line")
    };
    assert_eq!(first, "/办公小助理");
    let Resolved::Skill(_, "") = state.resolve(&first) else {
        panic!("{first:?} reaches the skill without an argument")
    };
    let (name, _) = split(&first);
    state.fill_draft(format!("{name} "));
    let Action::Preview(second) = key(&mut state, KeyCode::Enter) else {
        panic!("second Enter sends the prepared no-argument line")
    };
    assert_eq!(second, "/办公小助理 ");
    let Resolved::Skill(skill, argument) = state.resolve(&second) else {
        panic!("{second:?} reaches the skill on the second Enter")
    };
    assert_eq!((skill.dir.as_str(), argument), ("ss25-office-assistant", ""));
    let (_rt, chat) =
        crate::commands::fixture_chat(&project.0, &project.0.join("sessions.db"), "http://127.0.0.1:1")?;
    let body = expand_skill_turn(&chat, skill, argument);
    assert!(
        body.starts_with("[Skill: 办公小助理]\n") && body.ends_with("请直接按此技能规范协助处理当前工作区任务。"),
        "no-argument Enter sends the skill file: {body}"
    );
    Ok(())
}

#[test]
fn skill44_pasted_slash_line_opens_the_menu_on_a_skill_installed_mid_session() -> Result<()> {
    let project = SkillProject::new("slash-paste");
    let mut partial = skill_state(&project)?;
    let mut whole = skill_state(&project)?;
    let tools = partial.tools.clone();
    project.install("ss25-office-assistant", "办公小助理", "整理周报", "1. 收集\n2. 输出");
    // `Event::Paste` inserts the text; the loop rereads when that turns the draft into
    // a `/` line, so a pasted prefix offers the skill and Tab completes it.
    let was_slash = partial.draft.starts_with('/');
    partial.insert("/办公");
    partial.reread_on_slash_open(was_slash, &project.0, tools.as_ref());
    assert_eq!(partial.entries()[0].0, "/办公小助理");
    assert!(matches!(key(&mut partial, KeyCode::Tab), Action::None));
    assert_eq!(partial.draft, "/办公小助理 ");
    // A whole line pasted is known before it is submitted: submitting it rereads
    // nothing, even once the file is gone from disk.
    let was_slash = whole.draft.starts_with('/');
    whole.insert("/办公小助理 整理周报");
    whole.reread_on_slash_open(was_slash, &project.0, tools.as_ref());
    std::fs::remove_dir_all(project.0.join(".lyon/skills/ss25-office-assistant")).unwrap();
    let before = whole.catalog.clone();
    whole.reread_if_unknown("/办公小助理 整理周报", &project.0, tools.as_ref());
    assert_eq!(whole.catalog, before, "a known line is not reread on submission");
    assert!(matches!(whole.resolve("/办公小助理 整理周报"), Resolved::Skill(skill, "整理周报")
        if skill.dir == "ss25-office-assistant"));
    // A paste that does not make the draft a `/` line rereads nothing.
    whole.fill_draft("见 /办公".to_owned());
    whole.reread_on_slash_open(false, &project.0, tools.as_ref());
    assert_eq!(whole.catalog, before);
    Ok(())
}

#[test]
fn skill44_skills_picker_lists_a_skill_installed_mid_session_and_its_fill_answers() -> Result<()> {
    let project = SkillProject::new("skills-picker");
    let mut state = skill_state(&project)?;
    let tools = state.tools.clone();
    project.install(
        "ss25-office-assistant",
        "办公小助理",
        "整理周报",
        "1. 收集本周完成事项\n2. 输出周报",
    );
    // `/skills` is a built-in; it rereads the catalog its picker lists from.
    state.fill_draft("/skills".to_owned());
    assert!(matches!(key(&mut state, KeyCode::Enter), Action::Run(Command::Local("/skills"))));
    let mut out = Screen::new(Vec::new(), true);
    handle_skills_local(&mut out, &mut state, &project.0, tools.as_ref(), String::new(), true)?;
    assert!(
        state.catalog.skills.iter().any(|skill| skill.dir == "ss25-office-assistant"),
        "/skills rereads the catalog"
    );
    let row = state
        .picker
        .as_ref()
        .unwrap()
        .entries()
        .iter()
        .position(|(label, _)| label == "办公小助理")
        .expect("listed by name");
    state.selected = row;
    assert!(matches!(key(&mut state, KeyCode::Enter), Action::None));
    assert!(state.picker.is_none());
    assert_eq!(state.draft, "/办公小助理 ");
    // The loop rereads for the fill too; Enter submits it without a direct line ever
    // naming the skill, and the turn is the skill's file with no task.
    state.reread_on_slash_open(false, &project.0, tools.as_ref());
    let Action::Preview(text) = key(&mut state, KeyCode::Enter) else {
        panic!("Enter submits the filled line")
    };
    state.reread_if_unknown(&text, &project.0, tools.as_ref());
    let Resolved::Skill(skill, argument) = state.resolve(&text) else {
        panic!("{text:?} reaches the skill")
    };
    assert_eq!((skill.dir.as_str(), argument), ("ss25-office-assistant", ""));
    let (_rt, chat) =
        crate::commands::fixture_chat(&project.0, &project.0.join("sessions.db"), "http://127.0.0.1:1")?;
    let body = expand_skill_turn(&chat, skill, argument);
    assert!(
        body.starts_with("[Skill: 办公小助理]\n") && body.ends_with("请直接按此技能规范协助处理当前工作区任务。"),
        "{body}"
    );
    // A snapshot's `/skills` lists without touching its catalog.
    let mut snapshot = State { snapshot: true, catalog: state.catalog.clone(), ..State::default() };
    let read_only = snapshot.catalog.clone();
    let mut out = Screen::new(Vec::new(), false);
    handle_skills_local(&mut out, &mut snapshot, &project.0, None, String::new(), false)?;
    assert_eq!(snapshot.catalog, read_only, "a snapshot stays read-only");
    Ok(())
}

#[test]
fn menu_lists_custom_commands_after_the_builtins_and_completes_them() {
    let mut s = State {
        catalog: Catalog {
            custom: vec![
                custom("notes", "请记录：$ARGUMENTS"),
                custom("deploy", "发布"),
                custom("exit", "shadowed"),
            ],
            ..Catalog::default()
        },
        ..State::default()
    };
    s.insert("/");
    let rows = s.entries();
    let count = COMMANDS.iter().filter(|(_, name, _)| primary(name)).count();
    assert_eq!(count, 76);
    assert_eq!(rows.len(), count + 2);
    assert!(rows[1].1.contains("/quit, /q"));
    assert_eq!(
        rows[..count]
            .iter()
            .map(|row| row.0.clone())
            .collect::<Vec<_>>(),
        COMMANDS
            .iter()
            .filter(|(_, name, _)| primary(name))
            .map(|(_, name, _)| name.to_string())
            .collect::<Vec<_>>(),
        "the table keeps its order; the catalog follows"
    );
    assert_eq!(
        &rows[count..],
        [
            ("/notes".to_owned(), "请记录：$ARGUMENTS".to_owned()),
            ("/deploy".to_owned(), "发布".to_owned())
        ]
    );
    s.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    s.insert("/depl");
    assert_eq!(s.entries(), [("/deploy".to_owned(), "发布".to_owned())]);
    key(&mut s, KeyCode::Tab);
    assert_eq!(s.draft, "/deploy", "Tab completes a custom command");
    assert!(
        matches!(
            key(&mut s, KeyCode::Enter),
            Action::Preview(text) if text == "/deploy"
        ),
        "Enter on the exact name previews it, which fills the draft with its body"
    );
    s.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    s.insert("/deploy x");
    assert!(s.entries().is_empty(), "an argument closes the menu");
}

#[test]
fn empty_session_answers_softly_for_the_commands_that_need_one() {
    let stats = "0 轮 · 0 字符 · 未返回 usage，估算约 0 tokens · 已记录耗时 0 ms · 无计费单价";
    assert_eq!(
        empty_session(Command::Local("/usage"), 196_608).as_deref(),
        Some(stats)
    );
    assert_eq!(
        empty_session(Command::Local("/stats"), 0),
        empty_session(Command::Local("/cost"), 0)
    );
    assert_eq!(
        empty_session(Command::Local("/context"), 196_608).as_deref(),
        Some("消息 0 · 上下文 0 字节 · 阈值 196608 · 0.0%")
    );
    assert_eq!(
        empty_session(Command::Local("/tasks"), 0).as_deref(),
        Some("当前暂无任务清单")
    );
    let hint = "当前还没有对话记录，发送一条消息后即可使用";
    for command in [
        Command::Timeline,
        Command::History,
        Command::Copy,
        Command::Compact,
        Command::Local("/undo"),
        Command::Local("/redo"),
        Command::Local("/export"),
        Command::Local("/fork"),
        Command::Local("/rename"),
    ] {
        assert_eq!(
            empty_session(command, 0).as_deref(),
            Some(hint),
            "{command:?}"
        );
    }
    for command in [
        Command::Help,
        Command::Exit,
        Command::List,
        Command::New,
        Command::Status,
        Command::Worktrees,
        Command::Editor,
        Command::Terminal,
        Command::Init,
        Command::Handoff,
        Command::Boost,
        Command::Schedule,
        Command::Local("/reload"),
        Command::Local("/open"),
        Command::Local("/skills"),
        Command::Local("/pin"),
        Command::Local("/unpin"),
    ] {
        assert_eq!(
            empty_session(command, 0),
            None,
            "{command:?} needs no session"
        );
    }
    for (command, _, _) in COMMANDS {
        assert!(
            !empty_session(*command, 0).unwrap_or_default().contains('✗'),
            "{command:?} never fails for lack of a session"
        );
    }
}

#[test]
fn session_picker_marks_pinned_sessions_and_still_finds_them_by_title() {
    let pinned = std::collections::BTreeSet::from(["a1".to_owned(), "b2".to_owned()]);
    let mut s = State {
        live: true,
        picker: Some(Picker::sessions(
            vec![
                ("a1".to_owned(), "修复登录问题".to_owned()),
                ("b2".to_owned(), "写文档".to_owned()),
                ("c3".to_owned(), "另一会话".to_owned()),
            ],
            Some("b2"),
            &pinned,
        )),
        ..State::default()
    };
    let entries = s.entries();
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries
            .iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>(),
        ["📌 修复登录问题", "📌 写文档 · 当前", "另一会话"],
        "the pin goes before the title, the current marker after it"
    );
    s.insert("title:写文档");
    assert_eq!(
        s.entries()
            .iter()
            .map(|(_, id)| id.as_str())
            .collect::<Vec<_>>(),
        ["b2"],
        "a title search looks past the pin and the current marker"
    );
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.entries().len(), 3, "the first Esc clears the search");
    s.insert("title:修复");
    assert_eq!(
        s.entries()
            .iter()
            .map(|(_, id)| id.as_str())
            .collect::<Vec<_>>(),
        ["a1"],
        "a pinned title without the current marker is searched without the pin"
    );
    key(&mut s, KeyCode::Esc);
    s.insert("title:另一");
    assert_eq!(s.entries().len(), 1, "an unpinned title still matches");
    assert_eq!(s.entries()[0].1, "c3");
    key(&mut s, KeyCode::Esc);
    key(&mut s, KeyCode::Esc);
    assert!(s.picker.is_none());
}

#[test]
fn editor_file_is_private_prefilled_and_read_again_by_name() -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let file = EditorFile::create("草稿\r\n")?;
    let path = file.path();
    // The editor runs from the project: the path must not depend on where that is,
    // even under a relative TMPDIR.
    assert!(path.is_absolute(), "{}", path.display());
    assert_eq!(
        path.parent(),
        Some(std::path::absolute(std::env::temp_dir())?.as_path()),
        "{path:?}"
    );
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with(&format!("lyon-editor-{}-", std::process::id()))
            && name.ends_with(".md"),
        "{name}"
    );
    // Only Unix has mode bits; Windows keeps the file private by its directory.
    #[cfg(unix)]
    {
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert_eq!(std::fs::read_to_string(&path)?, "草稿\r\n");

    // An editor that appends: one trailing newline is dropped.
    let mut open = std::fs::OpenOptions::new().append(true).open(&path)?;
    open.write_all("补充\n".as_bytes())?;
    drop(open);
    assert_eq!(file.read()?, Left::Text("草稿\n补充".to_owned(), false));

    // An editor that replaces the file: the new file is read, not the old one.
    let replaced = path.with_extension("md.new");
    std::fs::write(&replaced, "替换后的内容\n\n")?;
    std::fs::rename(&replaced, &path)?;
    assert_eq!(file.read()?, Left::Text("替换后的内容\n".to_owned(), false));

    // An editor that empties the file left a file, an empty one.
    std::fs::write(&path, "")?;
    assert_eq!(file.read()?, Left::Text(String::new(), false));

    // More than 64 KiB is cut at a character boundary and said so.
    let mut open = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)?;
    open.write_all("中".repeat(30_000).as_bytes())?;
    open.seek(SeekFrom::Start(0))?;
    let mut written = String::new();
    open.read_to_string(&mut written)?;
    drop(open);
    assert_eq!(written.len(), 90_000);
    let Left::Text(text, truncated) = file.read()? else {
        panic!("90 KiB is a file");
    };
    assert!(truncated, "90 KiB does not fit the draft");
    assert_eq!(
        text.len(),
        65_535,
        "cut at a boundary: 65536 falls inside a character"
    );
    assert_eq!(text, "中".repeat(21_845));

    // Nothing under the name is nothing left; so is a link planted there, where a
    // test may plant one.
    std::fs::remove_file(&path)?;
    assert_eq!(file.read()?, Left::Nothing);
    #[cfg(unix)]
    {
        let elsewhere = path.with_extension("elsewhere");
        std::fs::write(&elsewhere, "别处")?;
        std::os::unix::fs::symlink(&elsewhere, &path)?;
        assert_eq!(file.read()?, Left::Nothing, "a link is not followed");
        drop(file);
        assert!(!path.exists(), "the name is removed, the link included");
        assert_eq!(std::fs::read_to_string(&elsewhere)?, "别处");
        std::fs::remove_file(&elsewhere)?;
    }
    Ok(())
}

/// Runs `sh -c` in the foreground of this process, without a terminal: the path a
/// test takes. The child still gets a group of its own, and one that stops is ended.
#[cfg(unix)]
#[test]
fn foreground_child_runs_in_its_own_group_and_a_stopped_one_is_reaped() -> io::Result<()> {
    fn sh(script: &str) -> std::process::Command {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }
    // The dispositions before, probed by setting them and putting them back.
    fn probe() -> (libc::sighandler_t, libc::sighandler_t) {
        let found = unsafe {
            (
                libc::signal(libc::SIGTTOU, libc::SIG_IGN),
                libc::signal(libc::SIGTTIN, libc::SIG_IGN),
            )
        };
        unsafe {
            libc::signal(libc::SIGTTOU, found.0);
            libc::signal(libc::SIGTTIN, found.1);
        }
        found
    }
    let before = probe();
    assert_eq!(foreground(&mut sh("exit 3"))?, Exited::Code(3));
    assert_eq!(foreground(&mut sh("exit 0"))?, Exited::Code(0));
    assert_eq!(
        foreground(&mut sh("kill -TERM $$"))?,
        Exited::Code(128 + libc::SIGTERM),
        "a signalled death is reported the way a shell reports it"
    );
    assert_eq!(
        foreground(&mut sh("kill -STOP $$"))?,
        Exited::Stopped,
        "a child that stops itself is killed and reaped, not left behind"
    );
    assert!(
        foreground(&mut std::process::Command::new("/nonexistent/lyon-editor")).is_err(),
        "a child that cannot start fails"
    );
    assert_eq!(probe(), before, "the dispositions are back on every path");
    // The child is the leader of its own process group.
    let report =
        std::env::temp_dir().join(format!("lyon-foreground-{}.txt", std::process::id()));
    let script = format!(
        "pgid=$(ps -o pgid= -p $$ | tr -d ' '); echo \"$$ $pgid\" > '{}'",
        report.display()
    );
    assert_eq!(foreground(&mut sh(&script))?, Exited::Code(0));
    let ids: Vec<i32> = std::fs::read_to_string(&report)?
        .split_whitespace()
        .map(|id| id.parse().unwrap())
        .collect();
    std::fs::remove_file(&report)?;
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_eq!(ids[0], ids[1], "the child's group is led by the child");
    assert_ne!(
        ids[1],
        rustix::process::getpgrp().as_raw_pid(),
        "and is not this process's group"
    );
    Ok(())
}

#[test]
fn edited_draft_follows_the_editor_exit_and_the_file_is_gone() -> io::Result<()> {
    let mut state = State::default();
    state.insert("旧草稿");
    let mut out = Screen::new(Vec::new(), false);
    // Exit 0: the file becomes the draft, minus one trailing newline; nothing is sent.
    let file = EditorFile::create("旧草稿\n")?;
    let path = file.path();
    std::fs::write(&path, "第一行\n第二行\n")?;
    edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
    assert_eq!(state.draft, "第一行\n第二行");
    assert_eq!(state.cursor, state.draft.len());
    assert!(!path.exists(), "the temp file is removed on success");
    assert_eq!(
        String::from_utf8(out.writer.clone()).unwrap(),
        "· 已载入编辑内容，按 Enter 发送。\r\n"
    );

    // Exit 1: the draft is untouched and the failure is red.
    let file = EditorFile::create(&state.draft)?;
    let path = file.path();
    edited(&mut out, &mut state, file, Ok(Exited::Code(1)))?;
    assert_eq!(state.draft, "第一行\n第二行");
    assert!(!path.exists(), "and on failure");
    assert!(
        String::from_utf8(out.writer.clone())
            .unwrap()
            .ends_with("✗ 编辑器以 1 退出；草稿未改动。\r\n")
    );

    // A stopped editor and one that could not start say so.
    #[cfg(unix)]
    {
        let file = EditorFile::create("x")?;
        edited(&mut out, &mut state, file, Ok(Exited::Stopped))?;
    }
    let file = EditorFile::create("x")?;
    edited(
        &mut out,
        &mut state,
        file,
        Err(io::Error::other("No such file")),
    )?;
    assert_eq!(state.draft, "第一行\n第二行");
    let text = String::from_utf8(out.writer).unwrap();
    #[cfg(unix)]
    assert!(
        text.contains("· 编辑器被挂起，已结束；草稿保持不变。\r\n"),
        "{text}"
    );
    assert!(
        text.contains("✗ 无法启动编辑器：No such file\r\n"),
        "{text}"
    );

    // Exit 0 without a file: an editor that deleted it edited nothing, so the draft
    // stays as it was and the line says so, dim.
    let mut out = Screen::new(Vec::new(), false);
    let file = EditorFile::create("x")?;
    let path = file.path();
    std::fs::remove_file(&path)?;
    edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
    assert_eq!(state.draft, "第一行\n第二行", "the draft is not cleared");
    assert_eq!(state.cursor, state.draft.len());
    assert_eq!(
        String::from_utf8(out.writer).unwrap(),
        "· 编辑器没有留下文件；草稿未改动。\r\n"
    );

    // Exit 0 with an emptied file: the user emptied it on purpose, and so is the
    // draft, with the usual line.
    let mut out = Screen::new(Vec::new(), false);
    let file = EditorFile::create("x")?;
    std::fs::write(file.path(), "")?;
    edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
    assert_eq!(state.draft, "", "an emptied file empties the draft");
    assert_eq!(state.cursor, 0);
    assert_eq!(
        String::from_utf8(out.writer).unwrap(),
        "· 已载入编辑内容，按 Enter 发送。\r\n"
    );

    // More than 64 KiB: the clip is announced before the load.
    let mut state = State::default();
    let mut out = Screen::new(Vec::new(), false);
    let file = EditorFile::create("x")?;
    std::fs::write(file.path(), "a".repeat(65_537))?;
    edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
    assert_eq!(state.draft.len(), 65_536);
    assert_eq!(
        String::from_utf8(out.writer).unwrap(),
        "· 编辑内容超过 64 KiB，已截断。\r\n· 已载入编辑内容，按 Enter 发送。\r\n"
    );
    Ok(())
}

#[test]
fn reload_reports_what_it_reread() {
    assert_eq!(
        reloaded(1, 2, 3, 4),
        "已重载配置：1 模型 · 2 技能 · 3 Agent · 4 自定义命令"
    );
}

#[test]
fn help_keeps_quit_visible_and_filters_on_query() {
    let state = State::default();
    let plain = help_lines(&state, "");
    assert_eq!(
        plain.len(),
        DEFAULT_HELP_COUNT + 1,
        "core list plus one footer line"
    );
    assert!(
        plain[..DEFAULT_HELP_COUNT]
            .iter()
            .all(|line| line.starts_with('/'))
    );
    assert!(plain[DEFAULT_HELP_COUNT - 1].contains("/quit  退出 Lyon"));
    assert!(
        plain[DEFAULT_HELP_COUNT].starts_with("另有")
            && plain[DEFAULT_HELP_COUNT].contains("/help /")
    );
    assert_eq!(
        help_lines(&state, "   "),
        plain,
        "blank query is the core list"
    );
    assert_eq!(
        help_lines(&state, "/").len(),
        COMMANDS.len(),
        "slash query lists everything"
    );
    assert_eq!(
        help_lines(&state, "主题"),
        [
            format!("/themes  {}", description("/themes")),
            format!("/theme  {}", description("/theme"))
        ]
    );
    let connect = help_lines(&state, "CONNECT");
    assert_eq!(
        connect.len(),
        2,
        "name and description both match: {connect:?}"
    );
    assert!(connect[0].starts_with("/connect  ") && connect[1].starts_with("/models  "));
    assert_eq!(help_lines(&state, "zzz"), ["没有匹配“zzz”的命令。"]);
    let snapshot = State {
        snapshot: true,
        ..State::default()
    };
    let lines = help_lines(&snapshot, "");
    assert_eq!(lines.len(), 5);
    assert!(!lines.iter().any(|line| line.contains("另有")));
}

fn description(name: &str) -> &'static str {
    COMMANDS
        .iter()
        .find(|(_, candidate, _)| *candidate == name)
        .map(|(_, _, description)| *description)
        .unwrap()
}

#[test]
fn session_picker_filters_confirms_and_cancels() {
    let sessions = vec![
        ("a1".to_owned(), "修复登录问题".to_owned()),
        ("b2".to_owned(), "写文档".to_owned()),
        ("c3".to_owned(), "修复崩溃\x1b[2J\n第二行".to_owned()),
    ];
    let mut s = State {
        live: true,
        picker: Some(Picker::sessions(sessions, Some("b2"), &Default::default())),
        ..State::default()
    };
    let entries = s.entries();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[1].0, "写文档 · 当前");
    assert_eq!(entries[0].1, "a1");
    assert_eq!(
        entries[2].0, "修复崩溃[2J 第二行",
        "control codes are stripped"
    );
    assert!(s.candidates().is_empty(), "picker replaces the slash menu");
    s.insert("修复");
    assert_eq!(s.entries().len(), 2);
    let entries = s.entries();
    assert!(
        s.picker
            .as_ref()
            .unwrap()
            .hint(&entries, 1, 2, 2, 0)
            .contains("恢复会话 [修复] [1-2/2]")
    );
    key(&mut s, KeyCode::Down);
    assert_eq!(s.entries()[s.selected].1, "c3");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/resume c3"));
    assert!(s.picker.is_none() && s.draft.is_empty() && s.selected == 0);
    assert_eq!(
        s.history,
        ["/resume c3"],
        "confirmed commands are remembered"
    );

    s.picker = Some(Picker::sessions(
        vec![("a1".to_owned(), "one".to_owned())],
        None,
        &Default::default(),
    ));
    s.insert("zzz");
    assert!(s.entries().is_empty());
    let hint = s.picker.as_ref().unwrap().hint(&[], 1, 0, 0, 0);
    assert!(
        hint.contains("无匹配") && hint.contains("Esc 清搜索"),
        "{hint}"
    );
    assert!(
        matches!(key(&mut s, KeyCode::Enter), Action::None),
        "nothing to confirm"
    );
    key(&mut s, KeyCode::Backspace);
    key(&mut s, KeyCode::Backspace);
    assert!(s.entries().is_empty(), "zz still matches nothing");
    key(&mut s, KeyCode::Backspace);
    assert_eq!(s.entries().len(), 1, "empty query lists everything again");
    s.insert("title:a1");
    assert!(s.entries().is_empty(), "title search does not match IDs");
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.entries().len(), 1, "first Esc clears the search");
    s.insert("title:ONE");
    assert_eq!(s.entries().len(), 1, "title search ignores case");
    key(&mut s, KeyCode::Esc);
    key(&mut s, KeyCode::Esc);
    assert!(s.picker.is_none());

    s.picker = Some(Picker::sessions(
        vec![("a1".to_owned(), "one".to_owned())],
        None,
        &Default::default(),
    ));
    s.insert("one");
    assert!(matches!(
        s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Action::None
    ));
    assert!(
        s.picker.is_none(),
        "Ctrl+C closes the picker instead of exiting"
    );

    s.picker = Some(Picker::sessions(
        vec![("a1".to_owned(), "one".to_owned())],
        None,
        &Default::default(),
    ));
    s.insert("o");
    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(s.picker.as_ref().unwrap().query, "");
    assert_eq!(s.entries().len(), 1);
}

#[test]
fn model_picker_marks_manual_id_and_prefers_exact_case() {
    let mut picker = profile_picker(vec![crate::profiles::ModelChoice {
        key: "local".into(), profile: "local".into(), model: "base".into(), ..Default::default()
    }], Some("local"), Some("custom ID"));
    assert!(!picker.items[0].note.contains("[当前]"));
    assert!(picker.items[1].note.contains("[当前]"));
    assert_eq!(picker.command(&picker.items[1].key), "/models @local/custom ID");
    picker = Picker::models(&["Model".into(), "model".into()]);
    picker.insert("model");
    assert_eq!(picker.chosen(0).unwrap().key, "model");
}

#[test]
fn codex_profile_picker_keeps_hidden_host_searchable_and_renders_aligned_rows() {
    let picker = profile_picker(
        vec![
            crate::profiles::ModelChoice {
                key: "business-gpt-6-astra".into(),
                profile: "business-gpt-6-astra".into(),
                model: "business-gpt-6-astra".into(),
                display: "business-gpt-6-astra".into(),
                detail: String::new(),
                host: "tsen.ai-union.club".into(),
                ready: true,
                ..Default::default()
            },
            crate::profiles::ModelChoice {
                key: "custom".into(),
                profile: "custom".into(),
                model: "staff-gpt-6.3-astra".into(),
                display: "custom".into(),
                detail: "→ staff-gpt-6.3-astra".into(),
                host: "tsen.ai-union.club".into(),
                ready: true,
                ..Default::default()
            },
            crate::profiles::ModelChoice {
                key: "legacy".into(),
                profile: "legacy".into(),
                model: "legacy".into(),
                display: "legacy".into(),
                detail: "✗ 不可用".into(),
                host: "tsen.ai-union.club".into(),
                ready: false,
                ..Default::default()
            },
        ],
        Some("business-gpt-6-astra"),
        Some("business-gpt-6-astra"),
    );
    // Single-host subtitle appears in the header hint, not repeated per row.
    let entries = picker.entries();
    assert_eq!(entries[0], ("business-gpt-6-astra".into(), "[当前]".into()));
    assert_eq!(entries[1], ("custom".into(), "→ staff-gpt-6.3-astra".into()));
    assert_eq!(entries[2], ("legacy".into(), "✗ 不可用".into()));
    assert!(
        picker
            .hint(&entries, 1, 3, 3, 0)
            .contains("选择模型 · tsen.ai-union.club"),
        "{}",
        picker.hint(&entries, 1, 3, 3, 0)
    );
    // Hidden host and model remain searchable.
    let mut s = State {
        picker: Some(picker),
        ..State::default()
    };
    s.insert("tsen.ai-union.club");
    assert_eq!(s.entries().len(), 3);
    s.picker.as_mut().unwrap().query.clear();
    s.insert("staff-gpt-6.3");
    assert_eq!(s.entries().len(), 1);
    assert_eq!(s.entries()[0].0, "custom");

    // Codex-style fixed `› ` cursor, aligned columns, dim/red styling, no `[name]` wrapper.
    let col = profile_label_col(s.picker.as_ref().unwrap(), 80);
    let (row_sel, _) = format_profile_row(
        "business-gpt-6-astra",
        "[当前]",
        true,
        col,
        true,
        Theme::Default,
        80,
    );
    let (row_err, _) = format_profile_row(
        "legacy",
        "✗ 不可用",
        false,
        col,
        true,
        Theme::Default,
        80,
    );
    assert!(row_sel.contains("› business-gpt-6-astra"), "{row_sel:?}");
    assert!(!row_sel.contains("[business-gpt-6-astra]"), "{row_sel:?}");
    assert!(row_sel.contains("\x1b[2m[当前]\x1b[0m"), "{row_sel:?}");
    assert!(row_err.contains("  legacy"), "{row_err:?}");
    assert!(row_err.contains("\x1b[31m✗ 不可用\x1b[0m"), "{row_err:?}");
    // Plain-text column alignment check: note starts at the exact same display column.
    let (plain_a, _) = format_profile_row("business-gpt-6-astra", "[当前]", true, col, false, Theme::Default, 80);
    let (plain_b, _) = format_profile_row("custom", "→ staff-gpt-6.3-astra", false, col, false, Theme::Default, 80);
    let col_a = plain_a[..plain_a.find("[当前]").unwrap()].width();
    let col_b = plain_b[..plain_b.find("→").unwrap()].width();
    assert_eq!(
        col_a, col_b,
        "columns must align:\n{plain_a}\n{plain_b}"
    );
}

#[test]
fn tool_headers_and_user_lines_emit_full_reflowable_lines_without_width_clipping() {
    let mut out = Screen::new(Vec::<u8>::new(), false);
    out.width = 48;
    out.expanded = true;
    let mut reply = Reply::default();
    let mut status = String::new();
    let long_cmd = format!("Shell set -eo pipefail; {}", "echo arg_segment; ".repeat(20));
    reply.update(
        &mut out,
        Update::Thinking("**Planning Go MCP**".into()),
        &mut status,
    ).unwrap();
    reply.update(
        &mut out,
        Update::Thinking("**Designing client**".into()),
        &mut status,
    ).unwrap();
    reply.update(
        &mut out,
        Update::Thought(std::time::Duration::from_secs(1).into()),
        &mut status,
    ).unwrap();
    reply.update(
        &mut out,
        Update::ToolStart {
            call_id: Some("c1".into()),
            name: "shell".into(),
            title: long_cmd.clone(),
        },
        &mut status,
    ).unwrap();
    reply.update(
        &mut out,
        Update::ToolEnd {
            call_id: Some("c1".into()),
            name: "shell".into(),
            summary: "exit 1 · very long summary detail that must stay complete across resizes".into(),
            status: crate::progress::ToolStatus::Failed,
            ok: false,
            elapsed: std::time::Duration::from_millis(25),
            preview: vec!["error preview line exceeding narrow 48-column terminal width completely".into()],
        },
        &mut status,
    ).unwrap();
    user_line(&mut out, "这是一条很长的用户输入消息，用来验证不会被旧终端宽度硬拆行导致缩放错乱。").unwrap();
    let rendered = String::from_utf8(out.writer).unwrap();
    // AGY style clips the ● Shell header cleanly to a single row while keeping
    // summary, error preview, thinking headings and user input complete & reflowable.
    assert!(rendered.contains("● Shell set -eo pipefail;"), "tool header missing:\n{rendered}");
    assert!(rendered.contains("must stay complete across resizes"), "summary was clipped:\n{rendered}");
    assert!(rendered.contains("exceeding narrow 48-column terminal width completely"), "preview was clipped:\n{rendered}");
    assert!(rendered.contains("Planning Go MCP\r\nDesigning client") || rendered.contains("Planning Go MCP\nDesigning client"), "headings not cleanly separated:\n{rendered}");
    assert!(!rendered.contains("**Planning Go MCP**"), "raw ** markers leaked in thinking:\n{rendered}");
    assert!(rendered.contains("这是一条很长的用户输入消息，用来验证不会被旧终端宽度硬拆行导致缩放错乱。"), "user_line was hard-split:\n{rendered}");
}

#[test]
fn profile_picker_previews_availability_and_confirms_connect() {
    let picker = Picker::profiles(
        vec![
            ("local".into(), "m1 · 127.0.0.1:11434 · ✓ 可连接".into()),
            (
                "remote".into(),
                "z-model · api.example.org · [默认] · ✓ 可连接".into(),
            ),
            ("broken".into(), "m3 · down.example.org · ✗ 不可用".into()),
        ],
        Some("broken"),
    );
    assert_eq!(picker.kind, Pick::Profile);
    let entries: Vec<(String, String)> = picker
        .matches()
        .into_iter()
        .map(|index| {
            let choice = &picker.items[index];
            (choice.label.clone(), choice.note.clone())
        })
        .collect();
    assert_eq!(entries[0].1, "m1 · 127.0.0.1:11434 · ✓ 可连接");
    assert_eq!(entries[2].1, "[当前] m3 · down.example.org · ✗ 不可用");
    assert!(
        entries[1].1.contains("[默认]"),
        "the default marker comes from profiles::choices"
    );
    assert!(
        picker
            .hint(&entries, 1, 3, 3, 0)
            .contains("选择模型 [1-3/3] ↑↓ 选择 · Enter 切换 · Esc 取消")
    );
    let mut s = State {
        picker: Some(picker),
        ..State::default()
    };
    s.insert("REM");
    assert_eq!(s.entries().len(), 1);
    s.insert("zz");
    assert!(s.entries().is_empty());
    for query in ["Z-MODEL", "api.example", "[默认]"] {
        s.picker.as_mut().unwrap().query.clear();
        s.insert(query);
        assert_eq!(
            s.entries().len(),
            1,
            "{query} matches by model or host: {:?}",
            s.entries()
        );
        assert_eq!(s.entries()[0].0, "remote");
    }
    s.picker.as_mut().unwrap().query.clear();
    s.insert("remote");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/models remote"));
    assert!(s.picker.is_none());
}

#[test]
fn skill_picker_ranks_the_exact_name_before_longer_prefixes() {
    let skills = ["aaa-plugin", "aaa"]
        .into_iter()
        .map(|name| crate::context::Skill {
            name: name.to_owned(),
            description: String::new(),
            location: format!("{name}/SKILL.md"),
            global: false,
            dir: name.to_owned(),
        })
        .collect();
    let mut s = State {
        picker: Some(Picker::skills(skills, String::new())),
        ..State::default()
    };
    s.insert("AAA");
    assert_eq!(s.entries()[s.selected].0, "aaa");
    key(&mut s, KeyCode::Enter);
    assert_eq!(s.draft, "/aaa ");
}

fn mcp_row(
    name: &str,
    status: &str,
    tools: &[&str],
    enabled: Option<bool>,
) -> crate::mcp::McpRow {
    crate::mcp::McpRow {
        name: name.to_owned(),
        status: status.to_owned(),
        tools: tools.iter().map(|tool| tool.to_string()).collect(),
        enabled,
    }
}

/// A runtime that keeps running spawned listings in the background.
fn mcp_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// A panel whose listing already arrived.
fn mcp_panel(
    runtime: &tokio::runtime::Runtime,
    path: std::path::PathBuf,
    rows: Vec<crate::mcp::McpRow>,
    plan: bool,
) -> State {
    State {
        mcp: Some(McpPanel {
            runtime: runtime.handle().clone(),
            path,
            plan,
            rows,
            task: None,
            started: std::time::Instant::now(),
            view: McpView::List,
            query: String::new(),
            focus: None,
            notice: None,
        }),
        ..State::default()
    }
}

#[test]
fn mcp_alias_sits_beside_mcps_without_moving_other_commands() {
    let names: Vec<&str> = COMMANDS.iter().map(|(_, name, _)| *name).collect();
    let at = names.iter().position(|name| *name == "/mcps").unwrap();
    assert_eq!(names[at + 1], "/mcp");
    assert_eq!(names[COMMANDS.len() - 1], "/q", "the /q alias stays last");
    assert_eq!(parse("/mcp", COMMANDS), Some((Command::Local("/mcp"), "")));
    assert_eq!(
        parse("/mcp add docs /bin/true", COMMANDS),
        Some((Command::Local("/mcp"), "add docs /bin/true")),
        "add/remove arguments pass through the alias"
    );
    let mut s = State::default();
    s.insert("/mcp");
    assert_eq!(
        s.entries()[s.selected].0,
        "/mcp",
        "the exact name ranks first"
    );
    s.insert("s");
    assert_eq!(s.draft, "/mcps");
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Run(Command::Local("/mcps"))
    ));
}

#[test]
fn mcp_panel_lists_short_status_and_shows_tools_in_actions() {
    let runtime = mcp_runtime();
    let mut s = mcp_panel(
        &runtime,
        std::path::PathBuf::new(),
        vec![
            mcp_row(
                "docs",
                "stdio · 2 工具：search, read",
                &["search", "read"],
                Some(true),
            ),
            mcp_row("remote", "HTTP · 仅展示", &[], None),
            mcp_row("off", "stdio · 已禁用", &[], Some(false)),
        ],
        false,
    );
    assert!(
        s.candidates().is_empty() && s.menu().is_none(),
        "the panel replaces the slash menu"
    );
    let entries = s.entries();
    assert_eq!(
        entries,
        [
            ("docs".to_owned(), "2 工具".to_owned()),
            ("remote".to_owned(), "HTTP · 仅展示".to_owned()),
            ("off".to_owned(), "stdio · 已禁用".to_owned()),
        ],
        "tool names stay in the actions view; rows without tools keep their status"
    );
    let panel = s.mcp.as_ref().unwrap();
    let hint = panel.hint(&entries, 1, 3, 3, 0);
    assert_eq!(
        hint,
        "MCP Servers [1-3/3] · ↑/↓ Navigate  enter Actions  esc Exit"
    );
    assert_eq!(s.prompt().0, "", "the prompt row shows the filter query");

    key(&mut s, KeyCode::Down);
    assert_eq!(s.entries()[s.selected].0, "remote");
    s.insert("READ");
    assert_eq!(
        s.entries().len(),
        1,
        "the filter matches server and tool names"
    );
    assert_eq!(s.entries()[0].0, "docs");
    assert_eq!(s.prompt().0, "READ");
    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(s.prompt().0, "");
    s.insert("zzz");
    assert!(s.entries().is_empty());
    let entries = s.entries();
    assert_eq!(
        s.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 0),
        "MCP Servers [zzz] · 无匹配 · esc Exit"
    );
    assert!(
        matches!(key(&mut s, KeyCode::Enter), Action::None),
        "nothing to open"
    );
    key(&mut s, KeyCode::Backspace);
    key(&mut s, KeyCode::Backspace);
    key(&mut s, KeyCode::Backspace);
    assert_eq!(s.entries().len(), 3);

    key(&mut s, KeyCode::Enter);
    assert_eq!(s.selected, 0);
    let entries = s.entries();
    assert_eq!(
        entries,
        [
            ("search".to_owned(), String::new()),
            ("read".to_owned(), String::new()),
            ("禁用服务".to_owned(), "后续轮次生效".to_owned()),
            ("返回".to_owned(), "返回列表".to_owned()),
        ]
    );
    let hint = s.mcp.as_ref().unwrap().hint(&entries, 1, 4, 4, 0);
    assert_eq!(
        hint,
        "docs · 2 工具  ↑/↓ Navigate  enter Select  esc Go Back"
    );
    assert_eq!(
        s.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 2),
        "[禁用服务] · esc Go Back"
    );
    assert!(
        s.prompt().0.is_empty(),
        "typing in the actions view does not filter"
    );
    s.insert("x");
    assert_eq!(s.entries().len(), 4);
    key(&mut s, KeyCode::Esc);
    assert_eq!(
        s.entries()[s.selected].0,
        "docs",
        "Esc returns to the list on the same server"
    );

    key(&mut s, KeyCode::Enter);
    for _ in 0..3 {
        key(&mut s, KeyCode::Down);
    }
    assert_eq!(s.entries()[s.selected].0, "返回");
    key(&mut s, KeyCode::Enter);
    assert_eq!(s.mcp.as_ref().unwrap().view, McpView::List);

    key(&mut s, KeyCode::Esc);
    assert!(
        s.mcp.is_none() && s.selected == 0 && s.draft.is_empty(),
        "Esc exits the panel without touching the draft"
    );
}

#[test]
fn mcp_panel_switches_servers_and_plan_mode_only_lists() {
    let root = std::env::temp_dir().join(format!("lyon-terminal-mcp-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("mcp.json");
    std::fs::write(
        &path,
        br#"{"mcpServers":{"docs":{"command":"/bin/false"}}}"#,
    )
    .unwrap();

    let runtime = mcp_runtime();
    let mut s = mcp_panel(
        &runtime,
        path.clone(),
        vec![mcp_row("docs", "stdio · 启动失败：exited", &[], Some(true))],
        false,
    );
    key(&mut s, KeyCode::Enter);
    assert_eq!(s.entries()[0].0, "禁用服务");
    key(&mut s, KeyCode::Enter);
    let panel = s.mcp.as_ref().unwrap();
    assert_eq!(panel.view, McpView::Loading, "a switch reloads the rows");
    assert!(panel.loading());
    assert!(s.entries().is_empty());
    let entries = Vec::new();
    let hint = s.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 0);
    assert!(
        hint.starts_with("已禁用 docs · MCP Servers · 正在发现 MCP 工具"),
        "{hint}"
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"enabled\": false"), "{text}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !s
        .mcp
        .as_ref()
        .unwrap()
        .task
        .as_ref()
        .is_some_and(|task| task.is_finished())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "discovery did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(harvest_mcp(&mut s));
    let panel = s.mcp.as_ref().unwrap();
    assert_eq!(panel.view, McpView::List);
    assert_eq!(panel.rows[0].name, "docs");
    assert_eq!(
        panel.rows[0].enabled,
        Some(false),
        "the reloaded row reflects the write"
    );
    assert_eq!(s.selected, 0, "the switched server stays under the cursor");
    assert_eq!(s.entries()[0].0, "docs");
    assert!(
        s.entries()[0].1.contains("禁用"),
        "status text comes from the listing: {}",
        s.entries()[0].1
    );
    key(&mut s, KeyCode::Enter);
    assert_eq!(
        s.entries()[0].0,
        "启用服务",
        "the action flips with the state"
    );
    key(&mut s, KeyCode::Esc);
    assert!(
        matches!(
            s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::None
        ) && s.mcp.is_none(),
        "Ctrl+C closes the panel instead of exiting"
    );

    let mut plan = mcp_panel(
        &runtime,
        path.clone(),
        vec![mcp_row("docs", "stdio · 已禁用", &[], Some(false))],
        true,
    );
    key(&mut plan, KeyCode::Enter);
    assert_eq!(
        plan.entries(),
        [("返回".to_owned(), "返回列表".to_owned())],
        "plan mode lists tools and the way back but offers no switch"
    );
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(matches!(key(&mut plan, KeyCode::Enter), Action::None));
    assert_eq!(plan.mcp.as_ref().unwrap().view, McpView::List);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "plan mode writes nothing"
    );
    key(&mut plan, KeyCode::Esc);
    assert!(plan.mcp.is_none());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn mcp_panel_reports_empty_loading_and_failed_states_in_place() {
    let runtime = mcp_runtime();
    let mut empty = mcp_panel(&runtime, std::path::PathBuf::new(), Vec::new(), false);
    assert_eq!(empty.entries(), [(MCP_EMPTY.to_owned(), String::new())]);
    let entries = empty.entries();
    assert_eq!(
        empty.mcp.as_ref().unwrap().hint(&entries, 1, 1, 1, 0),
        "MCP Servers · ↑/↓ Navigate  enter Actions  esc Exit"
    );
    assert_eq!(
        empty.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 0),
        "No MCP servers configured. · esc Exit"
    );
    assert!(
        matches!(key(&mut empty, KeyCode::Enter), Action::None),
        "nothing to act on"
    );
    assert!(empty.mcp.is_some());

    let mut loading = State {
        mcp: Some(McpPanel::open(
            runtime.handle().clone(),
            std::path::PathBuf::new(),
            true,
        )),
        ..State::default()
    };
    assert!(loading.mcp.as_ref().unwrap().loading());
    assert!(
        loading.entries().is_empty(),
        "the loading view draws no rows"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !loading
        .mcp
        .as_ref()
        .unwrap()
        .task
        .as_ref()
        .is_some_and(|task| task.is_finished())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "listing did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(harvest_mcp(&mut loading));
    let view = loading.mcp.as_ref().unwrap().view.clone();
    assert!(matches!(view, McpView::Failed(_)), "empty path: {view:?}");
    assert!(!loading.mcp.as_ref().unwrap().loading());
    drop(loading);

    let mut failed = mcp_panel(&runtime, std::path::PathBuf::new(), Vec::new(), false);
    failed.mcp.as_mut().unwrap().view = McpView::Failed("MCP 配置格式错误".to_owned());
    assert!(
        failed.entries().is_empty(),
        "a broken file is not an empty list"
    );
    let entries = failed.entries();
    assert_eq!(
        failed.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 0),
        "MCP Servers · 读取 MCP 配置失败：MCP 配置格式错误 · esc Exit"
    );
    for code in [KeyCode::Enter, KeyCode::Up, KeyCode::Backspace] {
        assert!(matches!(key(&mut failed, code), Action::None) && failed.mcp.is_some());
    }
    assert_eq!(
        failed.mcp.as_ref().unwrap().view,
        McpView::Failed("MCP 配置格式错误".to_owned())
    );
    key(&mut failed, KeyCode::Esc);
    assert!(failed.mcp.is_none());
}

#[test]
fn mcp_panel_rows_use_the_shared_menu_renderer() {
    let runtime = mcp_runtime();
    let mut s = mcp_panel(
        &runtime,
        std::path::PathBuf::new(),
        vec![mcp_row("docs", "stdio · 1 工具", &["search"], Some(true))],
        false,
    );
    let entries = s.entries();
    let mut output = Vec::new();
    draw_rows(&mut output, &entries, 20, 0, true, Theme::Default, 64).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(
        text.contains("[docs]") && text.contains("1 工具") && !text.contains("search"),
        "{text:?}"
    );
}

/// A scratch workspace below the temp dir, resolved: the configuration reader
/// refuses a path that passes through a link.
pub(crate) fn permissions_root(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "lyon-terminal-permissions-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn permissions_state(
    root: &Path,
    cli: crate::permissions::Change,
    values: crate::permissions::Permissions,
) -> State {
    State {
        permissions: Some(PermissionPanel {
            book: None,
            global_auto: false,
            choosing_auto: false,
            workspace: root.to_path_buf(),
            cli,
            opened: values,
            values,
            global_edits: [false; 7],
            edit: None,
            notice: None,
            saved: None,
        }),
        ..State::default()
    }
}

#[test]
fn permissions_panel_lists_scopes_then_edits_the_seven_fields() -> Result<()> {
    use crate::permissions::{Level, Mode, Permissions};
    let root = permissions_root("scopes");
    let (_rt, mut chat) =
        crate::commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
    chat.settings.permissions = Permissions {
        mode: Mode::Plan,
        shell: Level::Deny,
        ..Permissions::default()
    };
    let mut s = State {
        permissions: Some(PermissionPanel::open(&chat)),
        ..State::default()
    };
    assert!(
        s.candidates().is_empty() && s.menu().is_none(),
        "the panel replaces the slash menu"
    );
    let project = crate::permissions::rules::path(Some(&root))?;
    let entries = s.entries();
    assert_eq!(entries[0].0, "Project");
    assert_eq!(
        entries[0].1,
        format!(
            "项目规则 · {} · 未创建",
            crate::platform::display_path(&project)
        )
    );
    assert_eq!(entries[1].0, "Global");
    assert!(
        entries[1].1.ends_with("已存在")
            || entries[1].1.ends_with("未创建")
            || entries[1].1 == "配置目录不可用",
        "{}",
        entries[1].1
    );
    assert_eq!(
        (entries[2].0.as_str(), entries[2].1.as_str()),
        ("Session", "/permissions mode [plan|read-only|auto|autosafe|full-access|reset] · 仅本次会话，不写入文件")
    );
    let panel = s.permissions.as_ref().unwrap();
    assert_eq!(
        panel.hint(&entries, 3, 0, 80),
        "Permission Config Editor · 选择配置作用域 · ↑/↓ 选择 · Enter 编辑 · Esc 关闭"
    );
    assert_eq!(
        panel.hint(&entries, 3, 2, 64),
        "Permission Config Editor · ↑/↓ 选择 · Enter 编辑 · Esc 关闭"
    );
    assert_eq!(panel.hint(&entries, 0, 2, 64), "[Session] · Esc 关闭");
    s.insert("/permissions");
    assert_eq!(s.entries(), entries, "typing does not reach the draft");

    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(s.entries()[1].0.contains("allowlist"));
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Enter);
    s.permissions.as_mut().unwrap().notice = None;
    let entries = s.entries();
    assert_eq!(
        entries[1..],
        [
            ("mode".to_owned(), "[plan]".to_owned()),
            ("read".to_owned(), "[allow]".to_owned()),
            ("write".to_owned(), "[ask]".to_owned()),
            ("shell".to_owned(), "[deny]".to_owned()),
            ("web".to_owned(), "[ask]".to_owned()),
            ("mcp".to_owned(), "[ask]".to_owned()),
            ("sandbox".to_owned(), "[workspace-write]".to_owned()),
        ],
        "the rows start from what is in force"
    );
    let panel = s.permissions.as_ref().unwrap();
    assert_eq!(panel.edit, Some(Scope::Project));
    assert_eq!(
        panel.hint(&entries, 6, 1, 100),
        "Permission Config Editor · Project · ↑/↓ 选择 · Space/←/→ 切换 · Enter 保存并应用 · Esc 返回"
    );
    assert_eq!(
        panel.hint(&entries, 6, 1, 64),
        "Project · ↑/↓ 选择 · Space/←/→ 切换 · Enter 保存 · Esc 返回"
    );
    assert_eq!(panel.hint(&entries, 0, 4, 64), "[shell] · Esc 返回");
    assert!(!project.exists(), "nothing is written before Enter");

    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Char(' '));
    assert_eq!(s.entries()[2].1, "[ask]", "Space cycles forward");
    key(&mut s, KeyCode::Right);
    assert_eq!(s.entries()[2].1, "[deny]", "→ cycles forward");
    key(&mut s, KeyCode::Left);
    assert_eq!(s.entries()[2].1, "[ask]", "← cycles backward");
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Left);
    assert_eq!(s.entries()[1].1, "[auto]", "the mode toggles either way");
    key(&mut s, KeyCode::Right);
    assert_eq!(s.entries()[1].1, "[plan]");
    for _ in 0..5 {
        key(&mut s, KeyCode::Down);
    }
    assert_eq!(s.selected, 6);
    key(&mut s, KeyCode::Right);
    assert_eq!(s.entries()[6].1, "[deny]");
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Right);
    assert_eq!(s.entries()[7].1, "[read-only]");
    key(&mut s, KeyCode::Char(' '));
    assert_eq!(s.entries()[7].1, "[off]");
    key(&mut s, KeyCode::Left);
    assert_eq!(s.entries()[7].1, "[read-only]");

    key(&mut s, KeyCode::Esc);
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.entries().len(), 4, "Esc goes back to the scopes and global switch");
    assert_eq!(
        s.selected, 0,
        "the scope that was open stays under the cursor"
    );
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Enter);
    assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Global));
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.selected, 1, "the step-1 selection is kept");
    assert_eq!(s.entries()[1].0, "Global");
    key(&mut s, KeyCode::Enter);
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Enter);
    assert_eq!(
        s.entries()[2].1,
        "[ask]",
        "the working values survive the round trip"
    );

    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.permissions.as_ref().unwrap().edit, None);
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert!(s.permissions.is_none());
    assert_eq!(s.selected, 0);

    let mut s = State {
        permissions: Some(PermissionPanel::open(&chat)),
        ..State::default()
    };
    key(&mut s, KeyCode::Enter);
    assert!(
        matches!(
            s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::None
        ) && s.permissions.is_none(),
        "Ctrl+C closes the panel instead of exiting"
    );
    drop(chat);
    drop(_rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

// FS207: drive the real permissions panel through its keys in a fresh temporary
// configuration root. Each test runs in its own child process so XDG_CONFIG_HOME
// cannot affect any other test, and all navigation uses the same key path a user does.
fn fs207_child(test_name: &str, marker: &str) -> Result<Option<std::path::PathBuf>> {
    if let Some(root) = std::env::var_os(marker) {
        return Ok(Some(std::path::PathBuf::from(root)));
    }
    let root = std::env::temp_dir().join(format!("lyon-{test_name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("config"))?;
    std::fs::create_dir_all(root.join("workspace"))?;
    let root = root.canonicalize()?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .arg(test_name)
        .env(marker, &root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("APPDATA", root.join("config"))
        .status()?;
    let _ = std::fs::remove_dir_all(&root);
    assert!(status.success(), "{test_name} child exited with {status}");
    Ok(None)
}

fn fs207_prepare(root: &Path) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    use crate::permissions::{self, Change, Level};
    let config = root.join("config");
    let workspace = root.join("workspace");
    let global = config.join("lyon-rust").join(permissions::FILE);
    let project = permissions::project_path(&workspace);
    assert_eq!(permissions::global_path()?, global);
    std::fs::create_dir_all(global.parent().unwrap())?;
    std::fs::create_dir_all(project.parent().unwrap())?;
    std::fs::write(&global, b"{\"shell\":\"deny\"}\n")?;
    std::fs::write(&project, b"{\"shell\":\"allow\"}\n")?;
    permissions::set_trust(&workspace, true, &Change::default())?;
    assert!(permissions::trusted(&workspace)?);
    assert_eq!(permissions::load(&workspace, &Change::default())?.shell, Level::Deny);
    Ok((global, project))
}

fn fs207_open(root: &Path) -> Result<(tokio::runtime::Runtime, crate::Chat, State)> {
    use crate::permissions::{self, Change, Level};
    let workspace = root.join("workspace");
    let cli = Change::default();
    let loaded = permissions::load(&workspace, &cli)?;
    assert_eq!(loaded.shell, Level::Deny);
    let (rt, mut chat) = crate::commands::fixture_chat(
        &workspace,
        &workspace.join("sessions.db"),
        "http://127.0.0.1:1",
    )?;
    chat.settings.permissions = loaded;
    chat.settings.permission_cli = cli;
    let state = State {
        permissions: Some(PermissionPanel::open(&chat)),
        ..State::default()
    };
    assert_eq!(state.permissions.as_ref().unwrap().opened.shell, Level::Deny);
    Ok((rt, chat, state))
}

fn fs207_to_shell(state: &mut State) {
    for _ in 0..3 {
        assert!(matches!(key(state, KeyCode::Down), Action::None));
    }
    assert_eq!(state.selected, 4);
    assert_eq!(state.entries()[4].0, "shell");
}

#[test]
fn fs207_project_draft_does_not_lift_global_deny_on_global_save() -> Result<()> {
    use crate::permissions::{self, Level, Permissions};
    let Some(root) = fs207_child(
        "fs207_project_draft_does_not_lift_global_deny_on_global_save",
        "LYON_TEST_FS207_PROJECT",
    )? else {
        return Ok(());
    };
    let (global, project) = fs207_prepare(&root)?;
    let (_rt, _chat, mut s) = fs207_open(&root)?;

    // Project Advanced: shell deny -> allow, then back without saving.
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Project));
    assert_eq!(s.selected, 1);
    fs207_to_shell(&mut s);
    assert_eq!(s.entries()[4].1, "[deny]");
    assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
    assert_eq!(s.entries()[4].1, "[allow]", "Project shell cycles deny -> allow");
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert!(s.permissions.as_ref().unwrap().edit.is_none());
    assert!(s.permissions.as_ref().unwrap().book.is_none());
    assert_eq!(s.selected, 0, "back at the scopes with Project selected");
    assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow), "Project was left unsaved");
    assert_eq!(permissions::read(&global)?.shell, Some(Level::Deny));

    // Switch to Global Advanced and save while its editor shows the Project draft.
    assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
    assert_eq!(s.selected, 1);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Global));
    assert_eq!(s.selected, 1);
    fs207_to_shell(&mut s);
    assert_eq!(s.entries()[4].1, "[allow]", "Global shows the Project draft");
    let Action::Permissions(permissions, _notice, session) = key(&mut s, KeyCode::Enter) else {
        panic!("Global save through the panel must return Action::Permissions");
    };
    assert!(!session);
    assert_eq!(permissions.shell, Level::Deny, "Global save must not lift the global deny");
    let expected = Permissions {
        shell: Level::Deny,
        ..Permissions::default()
    };
    assert_eq!(
        Permissions::default().apply(&permissions::read(&global)?),
        expected,
        "the global file must keep its own shell deny"
    );
    assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow), "Global save must not rewrite Project");
    Ok(())
}

#[test]
fn fs207_deliberate_global_change_control_saves_global_file() -> Result<()> {
    use crate::permissions::{self, Level, Permissions};
    let Some(root) = fs207_child(
        "fs207_deliberate_global_change_control_saves_global_file",
        "LYON_TEST_FS207_GLOBAL_CONTROL",
    )? else {
        return Ok(());
    };
    let (global, project) = fs207_prepare(&root)?;
    let (_rt, _chat, mut s) = fs207_open(&root)?;

    assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
    assert_eq!(s.selected, 1);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Global));
    assert_eq!(s.selected, 1);
    fs207_to_shell(&mut s);
    assert_eq!(s.entries()[4].1, "[deny]");
    assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
    assert_eq!(s.entries()[4].1, "[allow]", "deliberate Global edit deny -> allow");
    let Action::Permissions(permissions, _notice, session) = key(&mut s, KeyCode::Enter) else {
        panic!("Global save through the panel must return Action::Permissions");
    };
    assert!(!session);
    assert_eq!(permissions.shell, Level::Allow, "a deliberate Global edit applies");
    let expected = Permissions {
        shell: Level::Allow,
        ..Permissions::default()
    };
    assert_eq!(
        Permissions::default().apply(&permissions::read(&global)?),
        expected,
        "a deliberate Global edit is written to the global file"
    );
    assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow));
    Ok(())
}

#[test]
fn fs207_session_draft_does_not_leak_into_global_save() -> Result<()> {
    use crate::permissions::{self, Level, Permissions};
    let Some(root) = fs207_child(
        "fs207_session_draft_does_not_leak_into_global_save",
        "LYON_TEST_FS207_SESSION_DRAFT",
    )? else {
        return Ok(());
    };
    let (global, project) = fs207_prepare(&root)?;
    let (_rt, _chat, mut s) = fs207_open(&root)?;

    assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Session));
    assert!(s.permissions.as_ref().unwrap().book.is_none());
    assert_eq!(s.selected, 1);
    fs207_to_shell(&mut s);
    assert_eq!(s.entries()[4].1, "[deny]");
    assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
    assert_eq!(s.entries()[4].1, "[allow]", "Session draft shell deny -> allow");
    assert_eq!(s.permissions.as_ref().unwrap().values.shell, Level::Allow);
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert!(s.permissions.as_ref().unwrap().edit.is_none());
    assert!(s.permissions.as_ref().unwrap().book.is_none());
    assert_eq!(s.selected, 2, "back at the scopes with Session selected");
    assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow));
    assert_eq!(permissions::read(&global)?.shell, Some(Level::Deny));

    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert_eq!(s.selected, 1);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Global));
    assert_eq!(s.selected, 1);
    fs207_to_shell(&mut s);
    assert_eq!(s.entries()[4].1, "[allow]", "Global shows the Session draft");
    let Action::Permissions(permissions, _notice, session) = key(&mut s, KeyCode::Enter) else {
        panic!("Global save through the panel must return Action::Permissions");
    };
    assert!(!session);
    assert_eq!(permissions.shell, Level::Deny, "Session draft must not lift the global deny");
    let expected = Permissions {
        shell: Level::Deny,
        ..Permissions::default()
    };
    assert_eq!(
        Permissions::default().apply(&permissions::read(&global)?),
        expected,
        "the global file must keep its own shell deny after a Session draft"
    );
    assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow));
    Ok(())
}

#[test]
fn fs207_session_save_writes_no_files_and_respects_global_deny() -> Result<()> {
    use crate::permissions::{Level, Permissions};
    let Some(root) = fs207_child(
        "fs207_session_save_writes_no_files_and_respects_global_deny",
        "LYON_TEST_FS207_SESSION_SAVE",
    )? else {
        return Ok(());
    };
    let (global, project) = fs207_prepare(&root)?;
    let global_before = std::fs::read(&global)?;
    let project_before = std::fs::read(&project)?;
    let (_rt, _chat, mut s) = fs207_open(&root)?;

    assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Session));
    fs207_to_shell(&mut s);
    assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
    assert_eq!(s.entries()[4].1, "[allow]");
    let Action::Permissions(applied, _notice, session) = key(&mut s, KeyCode::Enter) else {
        panic!("Session save through the panel must return Action::Permissions");
    };
    assert!(session, "Session save is session-only");
    let expected = Permissions {
        shell: Level::Deny,
        ..Permissions::default()
    };
    assert_eq!(applied, expected, "global deny still floors the in-memory Session edit");
    assert_eq!(std::fs::read(&global)?, global_before, "Session save must not touch the global file");
    assert_eq!(std::fs::read(&project)?, project_before, "Session save must not touch the project file");
    Ok(())
}

#[test]
fn permissions_rules_offer_global_choice_without_saving_rules() {
    for scope in 0..SCOPES.len() {
        let mut state =
            permissions_state(Path::new("."), Default::default(), Default::default());
        state.selected = scope;
        key(&mut state, KeyCode::Enter);
        assert!(state.entries()[0].1.contains("ON/OFF"));
        key(&mut state, KeyCode::Up);
        key(&mut state, KeyCode::Enter);
        let enabled = state.permissions.as_ref().unwrap().global_auto;
        assert_eq!(state.selected, usize::from(enabled));
        assert_eq!(
            state.entries()[state.selected].0,
            if enabled { "ON" } else { "OFF" }
        );
        key(&mut state, KeyCode::Down);
        assert!(matches!(key(&mut state, KeyCode::Esc), Action::None));
        assert_eq!(state.selected, 0);
        key(&mut state, KeyCode::Enter);
        key(&mut state, KeyCode::Down);
        let next = if enabled { "off" } else { "on" };
        assert!(
            matches!(key(&mut state, KeyCode::Enter), Action::Preview(command)
            if command == format!("/permissions global {next}"))
        );
    }
}

#[test]
fn permissions_global_toggle_uses_explicit_state() {
    for (enabled, next) in [(false, "on"), (true, "off")] {
        let mut state = permissions_state(Path::new("."), Default::default(), Default::default());
        state.permissions.as_mut().unwrap().global_auto = enabled;
        key(&mut state, KeyCode::Up);
        assert_eq!(state.selected, SCOPES.len());
        assert!(matches!(key(&mut state, KeyCode::Enter), Action::Preview(command)
            if command == format!("/permissions global {next}")));
    }
}

#[test]
fn permissions_panel_respects_global_deny_in_project_and_session() -> Result<()> {
    use crate::permissions::{Change, Level, Permissions};
    // Give just this test a private configuration root, not the other test threads.
    if std::env::var_os("LYON_TEST_PANEL_DENY").is_none() {
        let root = permissions_root("deny");
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("permissions_panel_respects_global_deny_in_project_and_session")
            .env("LYON_TEST_PANEL_DENY", &root)
            .env("XDG_CONFIG_HOME", &root)
            .env("APPDATA", &root)
            .status()?;
        std::fs::remove_dir_all(root)?;
        assert!(status.success());
        return Ok(());
    }
    let config = std::path::PathBuf::from(std::env::var_os("LYON_TEST_PANEL_DENY").unwrap());
    let global = config.join("lyon-rust/permissions.json");
    assert_eq!(crate::permissions::global_path()?, global);
    std::fs::create_dir(config.join("lyon-rust"))?;
    let root = permissions_root("deny-project");
    let values = Permissions {
        sandbox: crate::sandbox::SandboxPolicy::Off,
        shell: Level::Allow,
        ..Permissions::default()
    };
    crate::permissions::write(
        &global,
        &Permissions {
            sandbox: crate::sandbox::SandboxPolicy::ReadOnly,
            shell: Level::Deny,
            ..values
        },
    )?;
    for scope in [Scope::Session, Scope::Project] {
        let mut state = permissions_state(&root, Change::default(), values);
        let panel = state.permissions.as_mut().unwrap();
        panel.save(scope);
        let saved = panel.saved.take().unwrap().0;
        assert_eq!(saved.shell, Level::Deny);
        assert_eq!(saved.sandbox, crate::sandbox::SandboxPolicy::ReadOnly);
        panel.cli.shell = Some(Level::Allow);
        panel.save(scope);
        assert_eq!(panel.saved.take().unwrap().0.shell, Level::Allow);
    }
    assert_eq!(
        crate::permissions::read(&crate::permissions::project_path(&root))?.shell,
        Some(Level::Deny)
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn permissions_panel_applies_the_session_and_writes_the_project_file() -> Result<()> {
    use crate::permissions::{Change, Level, Mode, Permissions};
    if std::env::var_os("LYON_TEST_PANEL_APPLY").is_none() {
        let config = permissions_root("apply-config");
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("permissions_panel_applies_the_session_and_writes_the_project_file")
            .env("LYON_TEST_PANEL_APPLY", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .status()?;
        std::fs::remove_dir_all(config)?;
        assert!(status.success());
        return Ok(());
    }
    let root = permissions_root("apply");
    let cli = Change {
        shell: Some(Level::Deny),
        ..Change::default()
    };
    let values = Permissions {
        mode: Mode::Plan,
        write: Level::Allow,
        shell: Level::Allow,
        ..Permissions::default()
    };
    let project = crate::permissions::project_path(&root);

    let mut s = permissions_state(&root, Change::default(), values);
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Enter);
    assert_eq!(s.selected, 1);
    key(&mut s, KeyCode::Char(' '));
    let Action::Permissions(applied, notice, true) = key(&mut s, KeyCode::Enter) else {
        panic!("Session applies the edited values")
    };
    assert_eq!(
        applied,
        Permissions {
            mode: Mode::Auto,
            ..values
        }
    );
    assert_eq!(notice, "已应用会话权限（不写入文件）");
    assert!(
        s.permissions.is_none() && !project.exists(),
        "Session writes nothing"
    );

    let mut s = permissions_state(&root, cli, values);
    key(&mut s, KeyCode::Enter);
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Enter);
    let Action::Permissions(loaded, notice, false) = key(&mut s, KeyCode::Enter) else {
        panic!("Project saves")
    };
    assert!(crate::permissions::trusted(&root)?);
    assert_eq!(loaded.write, Level::Allow);
    assert_eq!(
        notice,
        "已保存权限配置（Project）并应用 · read=allow write=deny shell=deny web=deny mcp=deny sandbox=read-only；命令行 --allow-* 参数优先于文件"
    );
    assert_eq!(
        Permissions::default().apply(&crate::permissions::read(&project)?),
        values,
        "all permission fields are written"
    );
    assert_eq!(
        loaded,
        crate::permissions::load(&root, &cli)?,
        "the files and the command line are folded again"
    );
    assert_eq!(
        loaded.shell,
        Level::Deny,
        "the command line wins over the file"
    );

    // The Global scope stores the same way wherever its file lives; the real
    // configuration directory is not touched here. These values are the user's
    // choices, made from the defaults this workspace opened on, so every field
    // moved from them is stored.
    let panel = PermissionPanel {
        book: None,
        global_auto: false,
        choosing_auto: false,
        workspace: root.clone(),
        cli,
        opened: crate::permissions::Permissions::default(),
        values,
        // mode, write and shell moved from the defaults: the Global scope's moves.
        global_edits: [true, false, true, true, false, false, false],
        edit: Some(Scope::Global),
        notice: None,
        saved: None,
    };
    let aside = root.join("aside").join(crate::permissions::FILE);
    let (loaded, notice) = panel.store(Scope::Global, &aside)?;
    assert_eq!(
        notice,
        "已保存权限配置（Global）并应用 · read=allow write=deny shell=deny web=deny mcp=deny sandbox=read-only；命令行 --allow-* 参数优先于文件"
    );
    assert_eq!(
        Permissions::default().apply(&crate::permissions::read(&aside)?),
        values
    );
    assert_eq!(loaded, crate::permissions::load(&root, &cli)?);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn permissions_panel_applies_session_sandbox_off_on_enter() -> Result<()> {
    use crate::permissions::{Change, Permissions};
    use crate::sandbox::SandboxPolicy;
    if std::env::var_os("LYON_TEST_PANEL_SANDBOX_OFF").is_none() {
        let config = permissions_root("sandbox-off-config");
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("permissions_panel_applies_session_sandbox_off_on_enter")
            .env("LYON_TEST_PANEL_SANDBOX_OFF", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .status()?;
        std::fs::remove_dir_all(config)?;
        assert!(status.success());
        return Ok(());
    }
    let root = permissions_root("sandbox-off");
    let mut s = permissions_state(&root, Change::default(), Permissions::default());
    assert_eq!(
        s.permissions.as_ref().unwrap().values.sandbox,
        SandboxPolicy::WorkspaceWrite
    );
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Enter);
    assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Session));
    assert_eq!(s.selected, 1, "the mode field is highlighted first");
    let fields = s.permissions.as_ref().unwrap().fields();
    assert_eq!(fields.len(), 8, "{fields:?}");
    assert_eq!(fields[7].0, "sandbox");
    for _ in 0..6 {
        key(&mut s, KeyCode::Down);
    }
    assert_eq!(s.selected, 7, "the sandbox field");
    key(&mut s, KeyCode::Char(' '));
    assert_eq!(
        s.permissions.as_ref().unwrap().values.sandbox,
        SandboxPolicy::ReadOnly
    );
    key(&mut s, KeyCode::Char(' '));
    assert_eq!(
        s.permissions.as_ref().unwrap().values.sandbox,
        SandboxPolicy::Off
    );
    let Action::Permissions(applied, notice, true) = key(&mut s, KeyCode::Enter) else {
        panic!("Enter applies the session scope: {:?}", s.permissions.as_ref().unwrap().notice);
    };
    assert_eq!(applied.sandbox, SandboxPolicy::Off, "{applied:?}");
    assert_eq!(
        applied,
        Permissions {
            sandbox: SandboxPolicy::Off,
            ..Permissions::default()
        }
    );
    assert_eq!(notice, "已应用会话权限（不写入文件）");
    assert!(s.permissions.is_none() && s.selected == 0);
    assert!(
        !crate::permissions::project_path(&root).exists(),
        "Session writes nothing"
    );
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn permissions_panel_keeps_the_fields_open_when_the_file_cannot_be_written() -> Result<()> {
    use crate::permissions::{Change, Permissions};
    let root = permissions_root("refused");
    std::fs::write(root.join(".lyon"), "")?;
    let mut s = permissions_state(&root, Change::default(), Permissions::default());
    key(&mut s, KeyCode::Enter);
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Up);
    key(&mut s, KeyCode::Enter);
    assert!(
        matches!(key(&mut s, KeyCode::Enter), Action::None),
        "a failed save keeps the panel"
    );
    let entries = s.entries();
    let panel = s.permissions.as_ref().unwrap();
    assert_eq!(panel.edit, Some(Scope::Project));
    let notice = panel.notice.as_deref().unwrap();
    assert!(notice.starts_with("保存失败："), "{notice}");
    let hint = panel.hint(&entries, 6, 0, 200);
    assert!(
        hint.starts_with(notice) && hint.ends_with("Esc 返回"),
        "{hint}"
    );
    assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
    assert!(
        s.permissions.as_ref().unwrap().notice.is_none(),
        "the next key clears the notice"
    );
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.permissions.as_ref().unwrap().edit, None);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn update_sits_after_permissions_and_takes_check_as_its_only_argument() {
    let names: Vec<&str> = COMMANDS.iter().map(|(_, name, _)| *name).collect();
    let at = names
        .iter()
        .position(|name| *name == "/permissions")
        .unwrap();
    assert_eq!(names[at + 1], "/update");
    assert_eq!(COMMANDS[at + 1].2, "检查并更新 Lyon；/update check 只检查");
    assert_eq!(
        parse("/update", COMMANDS),
        Some((Command::Local("/update"), ""))
    );
    assert_eq!(
        parse("/update check", COMMANDS),
        Some((Command::Local("/update"), "check"))
    );
    let mut s = State::default();
    s.insert("/update");
    assert_eq!(
        s.entries()[s.selected].0,
        "/update",
        "the exact name ranks first"
    );
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Run(Command::Local("/update"))
    ));
}

#[test]
fn profile_argument_rejects_incomplete_forms_before_touching_config() {
    let mut out = Screen::new(Vec::new(), false);
    let mut error = |argument: &str| {
        profile_argument(&mut out, argument, None)
            .err()
            .unwrap()
            .to_string()
    };
    let usage = "用法：/connect NAME | /connect default NAME | /connect remove NAME";
    assert_eq!(error(""), usage);
    assert_eq!(error("default two names"), "用法：/connect default NAME");
    assert_eq!(error("remove a b"), "用法：/connect remove NAME");
    assert!(
        String::from_utf8(out.writer.clone()).unwrap().is_empty(),
        "usage errors print nothing"
    );
}

#[test]
fn themes_change_prompt_and_highlight_colors() {
    assert_eq!(Theme::parse(" Ocean "), Some(Theme::Ocean));
    assert_eq!(Theme::parse("MONO"), Some(Theme::Mono));
    assert_eq!(Theme::parse("default"), Some(Theme::Default));
    assert_eq!(Theme::parse("solarized"), None);
    assert_eq!(Theme::default(), Theme::Default);
    assert_eq!(Theme::Default.prompt(true), Some("\x1b[94m"));
    assert_eq!(Theme::Default.highlight(true), Some("\x1b[1;36m"));
    assert!(
        Theme::Ocean
            .prompt(true)
            .is_some_and(|code| code != "\x1b[94m")
    );
    assert!(Theme::Ocean.highlight(true).is_some());
    assert_eq!(Theme::Mono.prompt(true), None);
    assert_eq!(Theme::Mono.highlight(true), None);
    for theme in [Theme::Default, Theme::Ocean, Theme::Mono] {
        assert_eq!(theme.prompt(false), None);
        assert_eq!(theme.highlight(false), None);
    }
    let mut s = State::default();
    let mut output = Screen::new(Vec::new(), false);
    theme_command(&mut output, &mut s, "").unwrap();
    assert!(
        String::from_utf8(output.writer.clone())
            .unwrap()
            .contains("当前主题 default")
    );
    theme_command(&mut output, &mut s, "ocean").unwrap();
    assert_eq!(s.theme, Theme::Ocean);
    assert!(
        String::from_utf8(output.writer.clone())
            .unwrap()
            .contains("已切换主题 ocean")
    );
    assert_eq!(
        theme_command(&mut output, &mut s, "nope")
            .unwrap_err()
            .to_string(),
        "未知主题 nope；可选 edge · sigil · default · ocean · mono"
    );
    theme_command(&mut output, &mut s, "mono").unwrap();
    assert_eq!(s.theme, Theme::Mono);
    assert_eq!(s.theme.name(), "mono");
}

#[test]
fn theme_picker_previews_candidate_and_only_enter_commits() {
    let mut out = Screen::new(Vec::new(), true);
    let mut s = State::default();
    // Bare `/theme` in a colorful session opens the picker at the committed theme.
    theme_command(&mut out, &mut s, "").unwrap();
    assert!(matches!(
        s.picker.as_ref().unwrap().kind,
        Pick::Setting("/themes", _)
    ));
    assert_eq!(s.selected, 0, "opens on the current theme");
    assert_eq!(s.display_theme(), Theme::Default);

    // Moving the cursor previews the candidate in both paint sites while the
    // committed theme, and the `当前` mark, stay where they were.
    key(&mut s, KeyCode::Down);
    assert_eq!(s.display_theme(), Theme::Ocean);
    assert_eq!(s.display_theme().prompt(true), Some("\x1b[38;5;39m"));
    let entries = s.entries();
    let mut rows = Vec::new();
    draw_rows(
        &mut rows,
        &entries,
        20,
        s.selected,
        true,
        s.display_theme(),
        64,
    )
    .unwrap();
    let text = String::from_utf8(rows).unwrap();
    assert!(text.contains("\x1b[1;38;5;51m[ocean]"), "{text:?}");
    assert!(text.contains(" default      当前"), "{text:?}");
    assert!(
        !text.contains("\x1b[1;36m"),
        "default's highlight is gone: {text:?}"
    );
    assert_eq!(s.theme, Theme::Default, "previewing never commits");

    // Esc closes and rolls the preview back to the committed theme.
    key(&mut s, KeyCode::Esc);
    assert!(s.picker.is_none());
    assert_eq!(s.theme, Theme::Default);
    assert_eq!(s.display_theme(), Theme::Default);
    assert_eq!(s.display_theme().prompt(true), Some("\x1b[94m"));

    // Ctrl+C leaves the committed theme alone too.
    theme_command(&mut out, &mut s, "").unwrap();
    key(&mut s, KeyCode::Down);
    assert_eq!(s.display_theme(), Theme::Ocean);
    s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(s.picker.is_none() && s.theme == Theme::Default);

    // Enter runs the existing command, which is the only thing that commits.
    theme_command(&mut out, &mut s, "").unwrap();
    key(&mut s, KeyCode::Down);
    assert_eq!(s.theme, Theme::Default, "still only a preview");
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Preview(text) if text == "/themes ocean"
    ));
    assert_eq!(
        s.display_theme(),
        Theme::Default,
        "closed picker paints the commit"
    );
    theme_command(&mut out, &mut s, "ocean").unwrap();
    assert_eq!(s.theme, Theme::Ocean);
    assert_eq!(s.display_theme(), Theme::Ocean);

    // Reopening lands on the committed theme; mono previews without color.
    theme_command(&mut out, &mut s, "").unwrap();
    assert_eq!(s.selected, 1, "opens on ocean");
    key(&mut s, KeyCode::Down);
    assert_eq!(s.display_theme(), Theme::Mono);
    assert_eq!(s.display_theme().prompt(true), None);
    assert_eq!(s.theme, Theme::Ocean);
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.theme, Theme::Ocean);

    // A filter with no match previews nothing and falls back to the commit.
    theme_command(&mut out, &mut s, "").unwrap();
    s.insert("zzz");
    assert!(s.entries().is_empty());
    assert_eq!(s.display_theme(), Theme::Ocean);
    for theme in [Theme::Default, Theme::Ocean, Theme::Mono] {
        assert_eq!(theme.prompt(false), None, "NO_COLOR never previews");
    }
}

#[test]
fn help_panel_remembers_tab_and_row_and_takes_no_typing() {
    let general = vec![
        format!(
            "Lyon {} · 在终端读写代码、运行命令的编码助手",
            env!("CARGO_PKG_VERSION")
        ),
        "模型 slash-test · 推理 none · 思考 off".to_owned(),
        "工作目录 /tmp/lyon-help".to_owned(),
    ];
    let picker = Picker::help(
        HelpTab::General,
        general.clone(),
        help_lines(&State::default(), "/"),
        cheat_sheet(),
    );
    assert!(matches!(
        picker.kind,
        Pick::Help {
            tab: HelpTab::General,
            ..
        }
    ));
    let Pick::Help { tabs, .. } = &picker.kind else {
        panic!("help picker");
    };
    assert_eq!(tabs[0], general);
    assert_eq!(
        tabs[1].len(),
        COMMANDS.len(),
        "commands tab lists everything"
    );
    assert_eq!(tabs[2], cheat_sheet(), "shortcuts tab is the cheat sheet");
    let mut s = State {
        picker: Some(picker),
        ..State::default()
    };
    let tab = |s: &State| match &s.picker.as_ref().unwrap().kind {
        Pick::Help { tab, .. } => *tab,
        _ => panic!("help picker"),
    };
    // Logical rows: `entries()` wraps them by the terminal running the test.
    let row = |s: &State, at: usize| s.picker.as_ref().unwrap().items[at].label.clone();
    assert_eq!(tab(&s), HelpTab::General);
    assert_eq!(row(&s, 0), general[0]);
    assert!(
        s.candidates().is_empty(),
        "the panel replaces the slash menu"
    );

    // Left/Right/Tab switch tabs from the first row; Shift+Tab does not.
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Down);
    assert_eq!(s.selected, 2);
    assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
    assert_eq!(tab(&s), HelpTab::Commands);
    assert_eq!(s.selected, 0, "a switch starts the tab from its first row");
    assert_eq!(row(&s, 0), "/help  本地命令帮助；/help 关键词 筛选");
    key(&mut s, KeyCode::Tab);
    assert_eq!(tab(&s), HelpTab::Shortcuts);
    assert_eq!(row(&s, 0), "快捷键");
    key(&mut s, KeyCode::Tab);
    assert_eq!(tab(&s), HelpTab::General, "Tab wraps back to general");
    key(&mut s, KeyCode::Left);
    assert_eq!(tab(&s), HelpTab::Shortcuts, "Left wraps to shortcuts");
    key(&mut s, KeyCode::Right);
    assert_eq!(tab(&s), HelpTab::General);
    s.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(tab(&s), HelpTab::General, "Shift+Tab is not a tab switch");

    // Typing is ignored as in agy: no filter, no draft, and characters,
    // Backspace and Ctrl+U all leave the highlighted row alone.
    key(&mut s, KeyCode::Down);
    s.insert("zzz");
    key(&mut s, KeyCode::Char('z'));
    key(&mut s, KeyCode::Backspace);
    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(s.selected, 1);
    assert_eq!(s.picker.as_ref().unwrap().items.len(), general.len());
    assert!(s.picker.as_ref().unwrap().query.is_empty() && s.draft.is_empty());
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(
        s.picker.is_some(),
        "Enter neither runs nor closes the panel"
    );

    // Esc closes quietly and leaves the tab and row for the next `/help`.
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert!(s.picker.is_none() && s.draft.is_empty() && s.history.is_empty());
    assert_eq!((s.help_tab, s.help_row), (HelpTab::General, 1));
    open_help(&mut s, None);
    assert_eq!(tab(&s), HelpTab::General);
    assert_eq!(s.selected, 1, "reopens on the remembered row");
    assert_eq!(
        row(&s, 0),
        general[0],
        "general is still the open tab's text"
    );
    // A remembered row past what the width wraps is clamped to the last row.
    s.help_row = usize::MAX;
    open_help(&mut s, None);
    let count = s.entries().len();
    assert!(matches!(key(&mut s, KeyCode::Char('z')), Action::None));
    assert_eq!(s.selected, count - 1);
    // Ctrl+C remembers too, and switching away and back starts from row zero.
    key(&mut s, KeyCode::Tab);
    key(&mut s, KeyCode::Down);
    s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(s.picker.is_none());
    assert_eq!((s.help_tab, s.help_row), (HelpTab::Commands, 1));
    open_help(&mut s, None);
    assert_eq!(tab(&s), HelpTab::Commands);
    assert_eq!(s.selected, 1);
    key(&mut s, KeyCode::Right);
    key(&mut s, KeyCode::Left);
    assert_eq!((tab(&s), s.selected), (HelpTab::Commands, 0));
    assert_eq!(row(&s, 1), "/exit  退出");

    // The footer names the open tab at every width and with no room for rows.
    assert_eq!(
        help_hint(HelpTab::Commands, None, 61),
        "命令帮助 general [commands] shortcuts ←/→/Tab 切换 · Esc 返回"
    );
    assert_eq!(
        help_hint(HelpTab::Shortcuts, None, 23),
        "[shortcuts] ←/→/Tab 切换 · Esc 返回"
    );
    assert_eq!(
        help_hint(HelpTab::Commands, None, 60),
        "[commands] ←/→/Tab 切换 · Esc 返回"
    );
    let exit = [("/exit  退出".to_owned(), String::new())];
    assert_eq!(
        s.picker.as_ref().unwrap().hint(&exit, 0, 0, 0, 0),
        "[commands] · /exit  退出 · Esc 返回"
    );
    let entries = s.entries();
    assert!(
        s.picker
            .as_ref()
            .unwrap()
            .hint(&entries, 1, 6, 6, 0)
            .contains("[commands]")
    );

    let preview = help_general(None);
    assert_eq!(
        preview[0],
        format!(
            "Lyon {} · 在终端读写代码、运行命令的编码助手",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert!(preview.iter().any(|line| line.contains("未连接")));
    assert!(preview.iter().any(|line| line.contains("预览模式")));
    assert!(
        !preview.iter().any(|line| line.contains("快捷键")),
        "? is live only"
    );
    assert_eq!(HelpTab::General.step(false), HelpTab::Shortcuts);
    assert_eq!(HelpTab::Shortcuts.step(true), HelpTab::General);
    assert_eq!(HelpTab::Commands.strip(), "general [commands] shortcuts");
}

#[test]
fn thinking_notices_become_transcript_lines() {
    let mut out = Screen::new(Vec::new(), false);
    let mut status = String::new();
    let mut reply = Reply::default();
    for event in [
        Update::Thinking("让我".into()),
        Update::Thinking("看看\n第二行".into()),
        Update::Thought(std::time::Duration::from_millis(320).into()),
    ] {
        reply.update(&mut out, event, &mut status).unwrap();
    }
    let rendered = String::from_utf8(out.writer).unwrap();
    assert!(
        rendered.starts_with("▾ 思考 · 0.3s · ")
            && rendered.ends_with("tokens\r\n  让我看看\r\n  第二行\r\n"),
        "unexpected thought output: {rendered:?}"
    );
    assert_eq!(classify("◐ 写代码"), Notice::Line("◐ 写代码".into()));
    assert_eq!(classify("Working · 3s elapsed"), Notice::Ignore);
    assert_eq!(classify("Finished after 9s"), Notice::Finished);
    assert_eq!(
        classify("Tool write_file completed"),
        Notice::Status("Tool write_file completed".into())
    );
    assert_eq!(
        classify("Compacting conversation"),
        Notice::Status("Compacting conversation".into())
    );
}

/// The running loop's gate integration: the status label is polled on every
/// pass, the engine's completion notice is a forced release, and the timer
/// never needs a notice to let a pending fact out. This is the exact
/// classification and gate sequence the loop performs.
#[test]
fn w4_msg06_running_loop_releases_pending_facts_through_the_timer() {
    use crate::progress::{StatusGate, fact_of};
    use std::time::{Duration, Instant};
    let t0 = Instant::now();
    let mut gate = StatusGate::new(Duration::from_secs(60));
    let at = |secs: u64| t0 + Duration::from_secs(secs);
    let mut transcript: Vec<String> = Vec::new();
    let label = |elapsed: u64, status: &str, queued: usize| {
        format!("⠋ {elapsed}s · {status} · 排队 {queued} · Ctrl+C 取消")
    };
    // One loop pass: exactly the classification and gate call the main loop makes.
    let mut pass = |now: Instant, status: &str, queued: usize, notice: Option<&str>| -> Vec<String> {
        let mut notes = Vec::new();
        if let Some(notice) = notice {
            match classify(notice) {
                Notice::Finished => {
                    if let Some(fact) = gate.poll(now, notice, true) {
                        notes.push(fact);
                    }
                }
                Notice::Ignore => (),
                _ => unreachable!("not part of this scenario"),
            }
        } else {
            let label = label(now.duration_since(t0).as_secs(), status, queued);
            if let Some(fact) = gate.poll(now, &label, false) {
                notes.push(fact);
            }
        }
        notes
    };
    transcript.extend(pass(at(0), "调用工具: read a.rs", 0, None));
    assert_eq!(transcript, vec![fact_of(&label(0, "调用工具: read a.rs", 0))]);
    // Passes with only the clock moving: silent, but the queue count is a fact
    // that waits for the interval and is released by the tick, not by a notice.
    transcript.extend(pass(at(30), "调用工具: read b.rs", 0, None));
    transcript.extend(pass(at(45), "调用工具: read b.rs", 1, None));
    assert_eq!(transcript.len(), 1, "inside the quiet window nothing is announced");
    transcript.extend(pass(at(59), "调用工具: read b.rs", 1, Some("Working · 59s elapsed")));
    assert_eq!(transcript.len(), 1, "Working is not a fact");
    transcript.extend(pass(at(60), "调用工具: read b.rs", 1, None));
    assert_eq!(
        transcript.last().map(String::as_str),
        Some(fact_of(&label(60, "调用工具: read b.rs", 1)).as_str()),
        "the tick releases the newest pending fact at the interval"
    );
    // A completion inside the quiet window is forced and replaces what was pending.
    transcript.extend(pass(at(70), "调用工具: shell", 0, None));
    transcript.extend(pass(at(71), "调用工具: shell", 0, Some("Finished after 71s")));
    assert_eq!(transcript.last().map(String::as_str), Some("Finished after"));
    // The label's fact (changed at 70s while the completion was pending) waits
    // for the interval after the completion and is released by the timer alone.
    transcript.extend(pass(at(72), "调用工具: shell", 0, None));
    assert_eq!(transcript.len(), 3, "{transcript:?}");
    transcript.extend(pass(at(130), "调用工具: shell", 0, None));
    assert_eq!(transcript.len(), 3, "not yet eligible");
    transcript.extend(pass(at(131), "调用工具: shell", 0, None));
    assert_eq!(transcript.len(), 4, "{transcript:?}");
    assert_eq!(transcript.last().map(String::as_str), Some(fact_of(&label(131, "调用工具: shell", 0)).as_str()));
}

#[test]
fn shift_tab_cycles_and_question_opens_the_cheat_sheet_only_live() {
    use crate::Execution;
    let back_tab = |s: &mut State| s.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    let question = |s: &mut State| s.key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
    assert!(next_mode(Execution::Auto) == Execution::AcceptEdits);
    assert!(next_mode(Execution::AcceptEdits) == Execution::Plan);
    assert!(next_mode(Execution::Plan) == Execution::Auto);
    assert_eq!(crate::label(Execution::AcceptEdits), "accept-edits");

    let mut preview = State::default();
    assert!(matches!(back_tab(&mut preview), Action::None));
    assert!(matches!(question(&mut preview), Action::None));
    assert_eq!(preview.draft, "?", "preview types the key");
    assert!(matches!(back_tab(&mut preview), Action::None));

    let mut s = State {
        live: true,
        ..State::default()
    };
    for _ in 0..3 {
        assert!(matches!(back_tab(&mut s), Action::CycleMode));
    }
    assert!(
        matches!(question(&mut s), Action::CheatSheet),
        "an empty draft opens the cheat sheet"
    );
    assert!(
        s.draft.is_empty() && s.cursor == 0,
        "the key is never typed"
    );
    assert!(
        matches!(
            s.key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::ALT)),
            Action::None
        ),
        "Alt+? is not the shortcut"
    );
    assert!(s.draft.is_empty(), "nor is it text");
    assert!(matches!(
        s.key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::CONTROL)),
        Action::None
    ));
    s.insert("ab");
    assert!(matches!(question(&mut s), Action::None));
    assert_eq!(s.draft, "ab?", "a non-empty draft takes `?` as text");
    assert!(
        matches!(back_tab(&mut s), Action::CycleMode),
        "no menu is open, so the mode still cycles"
    );
    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    s.insert("/he");
    assert_eq!(s.menu(), Some(Menu::Slash));
    assert!(matches!(back_tab(&mut s), Action::None), "the menu wins");
    assert!(matches!(question(&mut s), Action::None));
    assert_eq!(s.draft, "/he?");
    // A mention menu with no match is still a menu: Shift+Tab waits for it.
    let root = std::env::temp_dir().join(format!("lyon-backtab-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let mut mentioning = State {
        live: true,
        tools: Some(crate::tools::Tools::new(&root, false, false).unwrap()),
        ..State::default()
    };
    mentioning.insert("@nothing");
    let menu = mentioning.menu();
    assert!(matches!(menu, Some(Menu::Mention { .. })), "{menu:?}");
    assert_eq!(mentioning.count(&menu), 0);
    assert!(matches!(back_tab(&mut mentioning), Action::None));
    assert_eq!(mentioning.draft, "@nothing", "the draft is kept");
    drop(mentioning);
    std::fs::remove_dir_all(&root).unwrap();
    let (mut approving, _) = approval();
    assert!(matches!(back_tab(&mut approving), Action::None));
}

#[test]
fn cheat_sheet_is_printed_as_dim_transcript_lines() {
    let rows = cheat_sheet();
    assert_eq!(rows[0], "快捷键");
    assert_eq!(
        rows[1],
        "Shift+Tab  切换执行模式 auto → accept-edits → plan"
    );
    assert_eq!(rows.len(), CHEAT_SHEET.len() + 1);
    for (keys, text) in CHEAT_SHEET {
        assert!(rows.contains(&format!("{keys}  {text}")), "{keys}");
    }
    for keys in ["Ctrl+R", "F6", "Tab", "PgUp/PgDn", "Ctrl+C", "@", "/"] {
        assert!(
            rows.iter().any(|row| row.starts_with(&format!("{keys}  "))),
            "{keys}"
        );
    }
    let mut out = Screen::new(Vec::new(), true);
    for text in cheat_sheet() {
        line(&mut out, &text).unwrap();
    }
    let text = String::from_utf8(out.writer).unwrap();
    assert!(text.starts_with("\x1b[2m· 快捷键\x1b[0m\r\n\x1b7\x1b[2m· Shift+Tab  切换"));
    assert!(text.contains("\x1b[2m· Ctrl+C  取消当前任务；空闲时退出\x1b[0m\r\n\x1b7"));
    assert_eq!(out.lines.len(), rows.len());
    assert!(out.lines.iter().all(|row| row.ends_with('\n')));
}

#[test]
fn thinking_soft_wraps_without_copying_rails() {
    for width in [1usize, 6, 7, 10, 20, 40] {
        let mut out = Screen::new(Vec::new(), false);
        out.width = width;
        out.expanded = true;
        let mut reply = Reply::default();
        let mut status = String::new();
        let mut expected = String::new();
        for chunk in ["0123456789ABCDEFGHIJ", "KLMN", "\nz", "中中中中中中中中中中", "文",
                      "short", "ab\n", &"a".repeat(width*2+1), "x\n\ny", &"中".repeat(width),
                      &"🙂汉字 mixed".repeat(4), "end\n"] {
            reply.update(&mut out, Update::Thinking(chunk.into()), &mut status).unwrap();
            assert_eq!(status, "思考中");
            expected.push_str(chunk);
        }
        reply.finish(&mut out).unwrap();
        let body = String::from_utf8(out.writer).unwrap().replace("\r\n", "\n");
        let unindented: String = body
            .lines()
            .skip(1)
            .map(|l| l.strip_prefix("  ").unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        assert_eq!(unindented, expected, "{width}: {body:?}");
        assert!(!body.contains('│'));
        for line in expected.lines() {
            let (count, starts) = line_rows(line, width);
            assert_eq!(count.max(1), starts.len());
            for (i, &start) in starts.iter().enumerate() {
                let segment = &line[start..starts.get(i+1).copied().unwrap_or(line.len())];
                assert!(segment.width() <= width || segment.graphemes(true).count() == 1);
            }
        }
    }
}

#[test]
fn copy_modes_targets_and_transports() {
    use serde_json::json;
    let mut out = Screen::new(Vec::new(), true);
    for cmd in ["off", "", "classic", "clean", "on", "status"] {
        assert_eq!(copy_mode(cmd), "完整复制排版：开");
        out.forget();
    }
    assert!(copy_mode("on status").contains("用法"));
    let raw = "intro\r\n```sh\r\n\tcmd  \r\n```\r\n";
    let msgs = [json!({"role":"assistant","content":raw,"lyon_thinking":"old"}),
        json!({"role":"user","content":"prompt"}),
        json!({"role":"assistant","lyon_thinking":"plan","tool_calls":[{}]}),
        json!({"role":"tool","content":"private"}),
        json!({"role":"assistant","lyon_thinking":"check  ","content":raw}),
        json!({"role":"assistant","content":"stopped","lyon_interruption":true})];
    for (arg, expected) in [("last",raw), ("",raw), ("code","\tcmd  "), ("thinking","check  "), ("all",&*format!("plan\n\ncheck  \n\n{raw}"))] {
        assert_eq!(copy_payload(&msgs, arg, true).unwrap(), expected);
    }
    assert_eq!(copy_payload(&msgs, "all", false).unwrap(),raw);
    for arg in ["thinking", "last code", "0", "+1"] { assert!(copy_payload(&msgs,arg,false).is_err()); }
    for bad in ["\x1b", "\x00", "\r", "\u{9b}"] {
        assert!(copy_payload(&[json!({"role":"assistant","content":format!("text{bad}")})],"last",true).is_err());
    }
    let mut sink = Vec::new();
    assert!(copy_to(&mut sink,raw,"off",true,true, |_| panic!()).is_err());
    copy_to(&mut sink,raw,"auto",true,true, |s| s == raw).unwrap();
    assert!(sink.is_empty());
    copy_to(&mut sink,"abc","auto",false,true, |_| panic!()).unwrap();
    assert!(sink.starts_with(b"\x1b]52;c;YWJj"));
    sink.clear();
    assert!(copy_to(&mut sink,&"a".repeat(74001),"auto",true,true, |_| false).is_err());
    assert!(sink.is_empty());
    copy_to(&mut sink,&"a".repeat(74000),"auto",true,true, |_| false).unwrap();
}

#[test]
fn clean_partial_stream_does_not_save_on_pending_wrap() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 20;
    let mut reply = Reply::default();
    let chunk = "a".repeat(18);
    reply.write(&mut out, &chunk).unwrap();
    assert_eq!(out.column, 19);
    reply.write(&mut out, "b  ").unwrap();
    reply.write(&mut out, "c\n").unwrap();
    reply.finish(&mut out).unwrap();
    assert!(out.lines[1].ends_with('\n'));
    assert_eq!(strip_ansi_line(&out.lines[1]), format!("  {chunk}b  c"));
    assert!(String::from_utf8(out.writer).unwrap().contains("ab"));
}

#[test]
fn clean_thought_header_before_unbroken_body() {
    let body = "Thinking about ".to_owned() + &"x".repeat(125);
    let mut out = Screen::new(Vec::new(), true);
    out.expanded = true;
    out.width = 20;
    let mut reply = Reply::default();
    let mut status = String::new();
    for c in body.chars() { reply.update(&mut out,Update::Thinking(c.to_string()),&mut status).unwrap(); }
    reply.update(&mut out, Update::Thought(std::time::Duration::from_millis(3200).into()), &mut status).unwrap();
    reply.finish(&mut out).unwrap();
    let ansi = regex::Regex::new("\x1b\\[[0-9;]*m").unwrap();
    let joined = out.lines.iter().cloned().collect::<String>();
    let plain = ansi.replace_all(&joined, "");
    assert!(
        plain.starts_with("▾ 思考 · 3.2s · ") && plain.ends_with(&format!("tokens\n  {body}\n")),
        "unexpected thought block: {plain:?}"
    );
}

#[test]
fn copy_selects_the_nth_reply_and_rejects_bad_counts() {
    use serde_json::json;
    let usage = "用法：/copy [last|code|thinking|all|N|file [N]]";
    assert_eq!(copy_index("").unwrap(), 1);
    assert_eq!(copy_index(" 3 ").unwrap(), 3);
    for bad in ["0", "x", "-1", "1.5", "99999999999999999999999"] {
        assert_eq!(copy_index(bad).unwrap_err().to_string(), usage, "{bad}");
    }
    let messages = [
        json!({"role": "user", "content": "q1"}),
        json!({"role": "assistant", "content": "first"}),
        json!({"role": "user", "content": "q2"}),
        json!({"role": "assistant", "content": ""}),
        json!({"role": "assistant", "content": "middle"}),
        json!({"role": "assistant"}),
        json!({"role": "tool", "content": "not a reply"}),
        json!({"role": "assistant", "content": "last"}),
        json!({"role":"assistant","content":"正在检查…","tool_calls":[{"id":"step"}]}),
        json!({"role":"assistant","content":"工具执行后回合中止。","lyon_interruption":"cancelled"}),
        json!({"role":"assistant","content":"  \n"}),
    ];
    assert_eq!(nth_reply(&messages, 1), Some("last"));
    assert_eq!(nth_reply(&messages, 2), Some("middle"));
    assert_eq!(nth_reply(&messages, 3), Some("first"));
    assert_eq!(nth_reply(&messages, 4), None);
    assert_eq!(nth_reply(&[], 1), None);
    let raw = "\x1b[1m中文🙂\x1b[0m\r\n\r\n```py\n\tif x:\n    print('a  b')\n```\n| a | b |\n";
    assert_eq!(sanitize_paste(raw,true), "中文🙂\n\n```py\n\tif x:\n    print('a  b')\n```\n| a | b |\n");
}

/// The programs are `#!/bin/sh` scripts with an execute bit, run and killed as a
/// Unix process: a Windows clipboard has none of these to try.
#[cfg(unix)]
#[test]
fn local_copy_tries_each_program_in_order_and_gives_up_on_silent_ones() {
    use std::os::unix::fs::PermissionsExt as _;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "lyon-clip-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let script = |name: &str, body: String| {
        let path = root.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let text = "第一行\nsecond line ✓";
    let stored = root.join("stored");
    let store = script("store.sh", format!("cat > '{}'", stored.display()));
    let fail = script("fail.sh", "cat > /dev/null\nexit 3".to_owned());
    let pid_file = root.join("pid");
    let stuck = script(
        "stuck.sh",
        format!("echo $$ > '{}'\nexec sleep 5", pid_file.display()),
    );
    let serving = script("serving.sh", "cat > /dev/null\nexec sleep 5".to_owned());
    fn word(path: &Path) -> &str {
        path.to_str().unwrap()
    }
    let store = [word(&store)];
    let fail = [word(&fail)];
    let stuck = [word(&stuck)];
    let serving = [word(&serving)];
    let missing = ["/nonexistent/lyon-clip-nope"];

    assert_eq!(copy_with(&missing, text), Clip::Missing);
    assert_eq!(copy_with(&fail, text), Clip::Exited(false));
    assert_eq!(copy_with(&store, text), Clip::Exited(true));
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), text);
    assert!(local_copy(text, &[&store]));
    assert!(!local_copy(text, &[&missing, &fail]), "nothing accepted it");
    std::fs::remove_file(&stored).unwrap();
    assert!(
        local_copy(text, &[&missing, &fail, &store]),
        "the next candidate is used after a failure"
    );
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), text);

    let big = "x".repeat(70 * 1024);
    let started = std::time::Instant::now();
    assert_eq!(
        copy_with(&stuck, &big),
        Clip::Stuck,
        "a program that never reads its stdin is given up on"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    let pid = rustix::process::Pid::from_raw(
        std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while rustix::process::test_kill_process(pid).is_ok()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        rustix::process::test_kill_process(pid).is_err(),
        "the program that never read its stdin was killed"
    );

    // A program that takes the text and keeps running serves the clipboard.
    assert_eq!(copy_with(&serving, text), Clip::Serving);
    assert!(local_copy(text, &[&serving]));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn terminal_title_follows_the_status_bar_only_once_enabled() {
    let mut out = Vec::new();
    let mut state = State {
        status: "思考中".into(),
        idle: "idle label".into(),
        ..State::default()
    };
    draw_title(&mut out, &mut state).unwrap();
    assert!(out.is_empty(), "off by default: nothing is written");
    state.title = true;
    draw_title(&mut out, &mut state).unwrap();
    assert_eq!(out, "\x1b]0;Lyon · 思考中\x07".as_bytes().to_vec());
    let first = out.len();
    draw_title(&mut out, &mut state).unwrap();
    assert_eq!(out.len(), first, "an unchanged status does not repeat");
    state.status.clear();
    draw_title(&mut out, &mut state).unwrap();
    assert!(out.ends_with("\x1b]0;Lyon · idle label\x07".as_bytes()));
    state.status = "⠋ 3s · 调用工具\x07];rm -rf /\x1b[2J\n\tline".into();
    draw_title(&mut out, &mut state).unwrap();
    let text = String::from_utf8(out.clone()).unwrap();
    assert_eq!(
        text.rsplit("\x1b]0;").next(),
        Some("Lyon · ⠋ 3s · 调用工具];rm -rf /[2J  line\x07"),
        "control codes cannot terminate or forge the sequence"
    );
    assert_eq!(text.matches('\x07').count(), 3, "one terminator per title");
    assert_eq!(text.matches("\x1b]0;").count(), 3);
    state.title = false;
    state.status = "changed again".into();
    draw_title(&mut out, &mut state).unwrap();
    assert_eq!(out.len(), text.len(), "nothing once off");
    assert_eq!(
        title_text(&"x".repeat(500)),
        format!("Lyon · {}", "x".repeat(500))
    );
    assert_eq!(
        clip(&title_text(&"中".repeat(500)), 200).width(),
        199,
        "seven prefix cells plus 96 double-width characters; one more overflows"
    );

    let mut screen = Screen::new(Vec::new(), true);
    let mut state = State::default();
    let usage = title_command(&mut screen, &mut state, "x", true)
        .unwrap_err()
        .to_string();
    assert_eq!(usage, "用法：/title on|off");
    title_command(&mut screen, &mut state, "", true).unwrap();
    assert!(!state.title);
    title_command(&mut screen, &mut state, "on", true).unwrap();
    assert!(state.title);
    state.status = "back".into();
    let (lines, column, written) = (screen.lines.len(), screen.column, screen.writer.len());
    draw_title(&mut screen, &mut state).unwrap();
    assert_eq!(
        (screen.lines.len(), screen.column),
        (lines, column),
        "titles bypass the screen: no row, no cursor move"
    );
    assert_eq!(
        &screen.writer[written..],
        "\x1b]0;Lyon · back\x07".as_bytes(),
        "the sequence goes straight to the terminal"
    );
    title_command(&mut screen, &mut state, "off", true).unwrap();
    assert!(!state.title && state.title_text.is_empty());
    // `line()` ends with a save-cursor; read the screen without it.
    let shown = |screen: &Screen<Vec<u8>>| {
        String::from_utf8(screen.writer.clone())
            .unwrap()
            .replace("\x1b7", "")
    };
    assert!(
        screen.writer[written + "\x1b]0;Lyon · back\x07".len()..].starts_with(b"\x1b]0;\x07"),
        "off clears the title the terminal is showing"
    );
    assert!(shown(&screen).ends_with("· 已关闭终端标题。\x1b[0m\r\n"));
    assert_eq!(shown(&screen).matches("\x1b]0;\x07").count(), 1);
    title_command(&mut screen, &mut state, "off", true).unwrap();
    assert_eq!(
        shown(&screen).matches("\x1b]0;\x07").count(),
        1,
        "nothing had been emitted since, so the title is not cleared again"
    );
    title_command(&mut screen, &mut state, "", true).unwrap();
    assert!(
        shown(&screen).ends_with("终端标题：off。用法：/title on|off\x1b[0m\r\n"),
        "the bare command reports the state"
    );
    title_command(&mut screen, &mut state, "on", true).unwrap();
    draw_title(&mut screen, &mut state).unwrap();
    assert!(
        screen.writer.ends_with("\x1b]0;Lyon · back\x07".as_bytes()),
        "on again re-emits after the clear"
    );

    let mut plain = Screen::new(Vec::new(), false);
    let mut state = State::default();
    assert_eq!(
        title_command(&mut plain, &mut state, "on", false)
            .unwrap_err()
            .to_string(),
        "纯文本模式不支持终端标题。"
    );
    assert!(!state.title && plain.writer.is_empty());
    draw_title(&mut plain, &mut state).unwrap();
    assert!(plain.writer.is_empty(), "plain mode never writes a title");
}

#[test]
fn job_headlines_goal_prompt_and_titles() {
    assert_eq!(headline("第一行\t有制表符\r\n第二行"), "第一行 有制表符");
    assert_eq!(headline(&"长".repeat(70)), format!("{}…", "长".repeat(60)));
    assert_eq!(headline("  \n"), "");
    assert_eq!(session_title(" \n"), "新会话");
    assert_eq!(session_title("修复登录"), "修复登录");
    assert_eq!(
        Job::SideQuestion {
            prompt: "为什么不？\n后续".to_owned()
        }
        .headline(),
        "旁问：为什么不？"
    );
    assert_eq!(
        Job::Plan {
            id: "x".to_owned(),
            prompt: "设计缓存".to_owned(),
        }
        .headline(),
        "规划：设计缓存"
    );
    let review = Job::Review {
        id: String::new(),
        root: ".".into(),
    };
    assert_eq!(review.headline(), "审查当前改动");
    assert_eq!(review.label(), "审查中");
    let boost = Job::Boost {
        id: "x".to_owned(),
        prompt: crate::commands::boost_prompt("整理测试"),
        effort: None,
    };
    assert_eq!(
        boost.headline(),
        "推进：整理测试",
        "the task alone is the headline"
    );
    assert_eq!(boost.label(), "推进中");
    assert_eq!(Job::Compact { id: "x".to_owned() }.headline(), "压缩会话");
    let goal = goal_prompt("发布 1.0");
    assert!(goal.starts_with("【目标】发布 1.0\n"));
    assert_eq!(headline(&goal), "【目标】发布 1.0");
    assert_eq!(
        Job::Plan {
            id: String::new(),
            prompt: String::new(),
        }
        .label(),
        "规划中"
    );
    assert_eq!(
        Job::SideQuestion {
            prompt: String::new()
        }
        .label(),
        "旁问中"
    );
    assert_eq!(
        Job::Turn {
            id: String::new(),
            prompt: String::new()
        }
        .label(),
        "思考中"
    );
}

/// A loopback model that notes every request body and answers each with one plain
/// assistant message, so a test can read what an engine sent.
struct Recorder {
    url: String,
    bodies: std::sync::mpsc::Receiver<serde_json::Value>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Recorder {
    fn new() -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (send, bodies) = std::sync::mpsc::channel();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((socket, _)) => {
                        let send = send.clone();
                        std::thread::spawn(move || record(socket, send));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { url, bodies, stop }
    }

    /// The next request body, within a generous deadline.
    fn body(&self) -> serde_json::Value {
        self.bodies
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap()
    }

    /// The user message of the last turn in `body`.
    fn last_user(body: &serde_json::Value) -> &str {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_str())
            .unwrap()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Reads one request off `socket`, hands its JSON body to `send`, and answers it.
fn record(mut socket: std::net::TcpStream, send: std::sync::mpsc::Sender<serde_json::Value>) {
    use std::io::{Read, Write};
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut buf = [0; 2048];
        let Ok(n) = socket.read(&mut buf) else {
            return;
        };
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let header = String::from_utf8_lossy(&bytes[..header_end]);
    let length: usize = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap();
    while bytes.len() < header_end + length {
        let mut buf = [0; 2048];
        let Ok(n) = socket.read(&mut buf) else {
            return;
        };
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let Ok(body) = serde_json::from_slice(&bytes[header_end..header_end + length]) else {
        return;
    };
    if send.send(body).is_err() {
        return;
    }
    let reply = serde_json::json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "好的"}, "finish_reason": "stop"}]
    })
    .to_string();
    let _ = write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
}

/// A directory below the temp dir for this test, named after what it holds.
fn scratch(what: &str) -> std::path::PathBuf {
    let path =
        std::env::temp_dir().join(format!("lyon-terminal-{what}-{}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn swarm_queues_one_localized_turn_and_rejects_empty_or_full() -> Result<()> {
    assert_eq!(
        parse("/swarm task", COMMANDS),
        Some((Command::Swarm, "task"))
    );
    let root = scratch("swarm");
    let (rt, mut chat) =
        crate::commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
    let mut queue = std::collections::VecDeque::new();
    let mut out = Screen::new(Vec::new(), false);
    chat.settings.files.push("notes.txt".into());
    assert_eq!(
        swarm(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "  ")
            .unwrap_err()
            .to_string(),
        "用法：/swarm 任务"
    );
    for _ in 0..8 {
        queue.push_back(Job::Compact { id: "x".into() });
    }
    assert_eq!(
        swarm(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "task")
            .unwrap_err()
            .to_string(),
        "队列已满（8）"
    );
    assert!(chat.id.is_none() && !chat.settings.files.is_empty() && out.writer.is_empty());
    queue.clear();
    swarm(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, " 整理测试 ")?;
    assert_eq!(std::str::from_utf8(&out.writer)?, "\r\n▎ 你    协作：整理测试\r\n");
    assert!(chat.settings.files.is_empty());
    assert_eq!(queue.len(), 1);
    let job = queue.pop_front().unwrap();
    assert_eq!(job.headline(), "整理测试");
    assert!(
        matches!(job, Job::Swarm { id, prompt } if Some(&id) == chat.id.as_ref()
            && prompt == crate::commands::swarm_prompt("整理测试"))
    );
    // Once a session is active, bare `/swarm` queues swarm mode for the current session.
    swarm(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "   ")?;
    assert_eq!(queue.len(), 1);
    let bare = queue.pop_front().unwrap();
    assert!(matches!(bare, Job::Swarm { id, prompt } if Some(&id) == chat.id.as_ref()
        && prompt.contains("delegate")));
    for language in crate::i18n::ALL {
        let _lang = crate::i18n::scoped(language);
        let prompt = crate::commands::swarm_prompt("task");
        assert!(
            prompt.starts_with("task\n")
                && prompt.contains("delegate")
                && prompt.contains("writable: true")
        );
    }
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn round40_boost_preserves_explicit_level() -> Result<()> {
    use crate::Effort::*;
    for (arg, level) in [("--effort xhigh task", XHigh), ("--effort=minimal task", Minimal),
                         ("--effort MAX task", Max), ("--effort off task", None)] {
        assert_eq!(parse_boost_args(arg)?, (Some(level), "task"));
    }
    assert!(parse_boost_args("--effort invalid task").is_err());
    assert_eq!(parse_boost_args("--effortless")?, (Option::None, "--effortless"));
    Ok(())
}

#[test]
fn boost_without_a_task_shows_the_usage_and_with_one_queues_a_high_effort_turn() -> Result<()> {
    let root = scratch("boost");
    let (rt, mut chat) =
        crate::commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
    let mut queue = std::collections::VecDeque::new();
    let mut out = Screen::new(Vec::new(), false);
    for argument in ["", "   "] {
        boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, argument)?;
    }
    assert!(
        queue.is_empty() && chat.id.is_none(),
        "the usage line queues nothing and opens no session"
    );
    assert_eq!(
        String::from_utf8(out.writer.clone())?,
        "· 用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>\r\n· 用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>\r\n"
    );

    boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, " 整理测试 ")?;
    let rendered = String::from_utf8(out.writer.clone())?;
    assert!(
        rendered.contains("▎ 你    推进：整理测试\r\n")
            && rendered.contains("Prompt Cache"),
        "the task is shown and Prompt Cache preservation is noted: {rendered:?}"
    );
    let job = queue.pop_front().unwrap();
    assert!(
        matches!(&job, Job::Boost { id, prompt, effort: None } if *id == chat.id.as_deref().unwrap()
            && *prompt == crate::commands::boost_prompt("整理测试")),
        "{job:?}"
    );
    assert_eq!(
        chat.settings.effort,
        crate::Effort::None,
        "the session keeps its effort"
    );

    // A full queue refuses without touching the draft, like the other queued commands.
    let mut state = State::default();
    state.insert("草稿");
    for _ in 0..8 {
        queue.push_back(Job::Compact { id: "x".to_owned() });
    }
    let error = boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "再来").unwrap_err();
    assert_eq!(error.to_string(), "队列已满（8）");
    assert_eq!(state.draft, "草稿");
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn boost_turn_asks_for_high_effort_and_the_session_engine_keeps_its_own() -> Result<()> {
    let root = scratch("boost-effort");
    let recorder = Recorder::new();
    let (rt, mut chat) =
        crate::commands::fixture_chat(&root, &root.join("sessions.db"), &recorder.url)?;
    let mut queue = std::collections::VecDeque::new();
    let mut out = Screen::new(Vec::new(), false);
    boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "--effort high 整理测试")?;
    let warning = String::from_utf8(out.writer.clone())?;
    assert!(
        warning.contains("Prompt Cache") && warning.contains("--effort high"),
        "explicit --effort on Chat warns about cache invalidation: {warning:?}"
    );
    let job = queue.pop_front().unwrap();
    let id = chat.id.clone().unwrap();
    let mut active = start_job(&chat, job);
    rt.block_on(async {
        loop {
            tokio::select! {
                result = &mut active.task => break result,
                _ = active.events.recv() => (),
                _ = active.notices.recv() => (),
            }
        }
    })??;

    let body = recorder.body();
    assert_eq!(body["reasoning_effort"], "high", "{body}");
    let sent = Recorder::last_user(&body);
    assert!(
        sent.starts_with("整理测试\n") && sent.contains("严格验证"),
        "{sent}"
    );
    assert_eq!(chat.settings.effort, crate::Effort::None);

    // The session's own engine was not touched: a plain turn carries no effort.
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let engine = chat.engine.clone();
    let plain = id.clone();
    rt.block_on(async {
        let turn = engine.turn(&plain, "普通消息", tx);
        tokio::pin!(turn);
        loop {
            tokio::select! {
                result = &mut turn => break result,
                _ = rx.recv() => (),
            }
        }
    })?;
    let body = recorder.body();
    assert_eq!(
        body.get("reasoning_effort"),
        None,
        "Effort::None sends no effort: {body}"
    );
    assert_eq!(Recorder::last_user(&body), "普通消息");
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn boost_after_model_switch_keeps_boosted_effort() -> Result<()> {
    let root = scratch("boost-after-switch");
    let recorder = Recorder::new();
    let (rt, mut chat) =
        crate::commands::fixture_chat(&root, &root.join("sessions.db"), &recorder.url)?;
    let mut model = crate::model::Model::new(&recorder.url, None, "fixture")?;
    model.effort = crate::Effort::Low;
    crate::connect(&mut chat, model)?;
    assert_eq!(chat.settings.effort, crate::Effort::Low);

    let mut queue = std::collections::VecDeque::new();
    let mut out = Screen::new(Vec::new(), false);
    boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "--effort high 切换后推进")?;
    let mut active = start_job(&chat, queue.pop_front().unwrap());
    rt.block_on(async {
        loop {
            tokio::select! {
                result = &mut active.task => break result,
                _ = active.events.recv() => (),
                _ = active.notices.recv() => (),
            }
        }
    })??;

    let body = recorder.body();
    assert_eq!(body["reasoning_effort"], "high", "{body}");
    assert_eq!(chat.settings.effort, crate::Effort::Low);
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

/// `/boost` under an agent that fixes its own effort: the turn runs at that effort,
/// as every turn of the agent does, and the line after the queued one says so, while
/// the session's own effort is not touched. Without such an agent nothing is added.
#[test]
fn boost_under_an_agent_with_its_own_effort_says_where_the_turn_runs() -> Result<()> {
    let root = scratch("boost-agent");
    let recorder = Recorder::new();
    let (rt, mut chat) =
        crate::commands::fixture_chat(&root, &root.join("sessions.db"), &recorder.url)?;
    let mut queue = std::collections::VecDeque::new();
    let agent = |effort: Option<crate::Effort>| crate::agents::Agent {
        name: "careful".into(),
        description: String::new(),
        model: None,
        effort,
        permissions: None,
        max_tool_calls: None,
        timeout_secs: None,
        prompt: "Careful.".into(),
        origin: crate::agents::Origin::Project,
    };

    // Without an agent, and under one that inherits the effort: the usual line only.
    for active in [None, Some(agent(None))] {
        chat.settings.agent = active.clone();
        chat.engine = chat.engine.clone().with_agent(active);
        let mut out = Screen::new(Vec::new(), false);
        boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "整理测试")?;
        assert!(
            matches!(queue.pop_front(), Some(Job::Boost { effort: None, .. })),
            "queued as a cache-safe boost"
        );
        let s = String::from_utf8(out.writer)?;
        assert!(s.contains("▎ 你    推进：整理测试\r\n") && s.contains("Prompt Cache"), "{s:?}");
    }

    // An agent with `effort: low`: still a boost, with the line after naming the
    // effort the turn runs at; the session's own effort stays.
    chat.settings.effort = crate::Effort::Medium;
    let fixed = agent(Some(crate::Effort::Low));
    chat.settings.agent = Some(fixed.clone());
    chat.engine = chat.engine.clone().with_agent(Some(fixed));
    let mut out = Screen::new(Vec::new(), false);
    boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "整理测试")?;
    assert_eq!(
        String::from_utf8(out.writer)?,
        "\r\n▎ 你    推进：整理测试\r\n· 当前 Agent 固定 effort low，本次推进按 low 运行。\r\n"
    );
    let job = queue.pop_front();
    let id = chat.id.clone().unwrap();
    assert!(
        matches!(&job, Some(Job::Boost { id: job_id, prompt, effort: None }) if *job_id == id
            && *prompt == crate::commands::boost_prompt("整理测试")),
        "{job:?}"
    );
    assert_eq!(chat.settings.effort, crate::Effort::Medium);

    // The line tells the truth: the model is asked for the agent's effort, not high.
    let mut active = start_job(&chat, job.unwrap());
    rt.block_on(async {
        loop {
            tokio::select! {
                result = &mut active.task => break result,
                _ = active.events.recv() => (),
                _ = active.notices.recv() => (),
            }
        }
    })??;
    assert_eq!(recorder.body()["reasoning_effort"], "low");
    assert_eq!(chat.settings.effort, crate::Effort::Medium);
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn menu_rows_pad_short_labels_and_separate_long_ones() {
    assert_eq!(
        row_text(" /list", "列出"),
        format!(" /list{}列出", " ".repeat(8))
    );
    assert_eq!(row_text("[/permissions]", "权限"), "[/permissions] 权限");
    assert_eq!(row_text("修复登录问题", "a1"), "修复登录问题  a1");
    assert_eq!(row_text("", "x"), format!("{}x", " ".repeat(14)));
}

#[test]
fn picker_rows_are_drawn_in_the_menu_area() {
    let mut s = State {
        picker: Some(Picker::profiles(
            vec![
                ("local".into(), "✓ 可连接".into()),
                ("remote".into(), "✓ 可连接".into()),
            ],
            None,
        )),
        ..State::default()
    };
    let entries = s.entries();
    assert_eq!(
        entries.len(),
        2,
        "a picker without a query lists every profile"
    );
    let mut output = Vec::new();
    draw_rows(&mut output, &entries, 20, 0, true, Theme::Default, 64).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(
        text.contains("[local]") && text.contains("✓ 可连接"),
        "{text:?}"
    );
    assert!(
        text.contains(" remote") && !text.contains("[remote]"),
        "{text:?}"
    );
    assert!(text.contains("\x1b[1;36m") && text.contains("\x1b[0m"));
    assert!(
        text.starts_with("\x1b[21;1H") && text.contains("\x1b[22;1H"),
        "rows start at `top`"
    );

    let mut mono = Vec::new();
    draw_rows(&mut mono, &entries, 20, 1, true, Theme::Mono, 64).unwrap();
    let text = String::from_utf8(mono).unwrap();
    assert!(text.contains("[remote]") && !text.contains("\x1b[1;36m"));

    let mut narrow = Vec::new();
    draw_rows(&mut narrow, &entries[..1], 20, 0, false, Theme::Default, 10).unwrap();
    let text = String::from_utf8(narrow).unwrap();
    assert!(
        text.ends_with("\x1b[21;1H\r\x1b[?7l[local]   \x1b[?7h\x1b[K") && !text.contains('✓'),
        "clipped to ten columns: {text:?}"
    );
}

fn approval() -> (
    State,
    tokio::sync::oneshot::Receiver<(crate::engine::Decision, &'static str)>,
) {
    let (reply, decision) = tokio::sync::oneshot::channel();
    let state = State {
        approval: Some(crate::engine::Approval {
            rule: None,
            once_only: false, sandbox_choice: SandboxChoice::None,
            name: "write_file".into(),
            summary: "Write src/sample.rs".into(),
            reply: crate::engine::ApprovalReply::new(reply),
        }),
        ..State::default()
    };
    (state, decision)
}

fn pending(sandbox_choice: SandboxChoice) -> crate::engine::Approval {
    let (reply, _decision) = tokio::sync::oneshot::channel();
    crate::engine::Approval {
        rule: None,
        once_only: false,
        sandbox_choice,
        name: "shell".into(),
        summary: "git push".into(),
        reply: crate::engine::ApprovalReply::new(reply),
    }
}

fn sandboxed(sandbox_choice: SandboxChoice) -> State {
    let mut state = State::default();
    state.open_approval(pending(sandbox_choice));
    state
}

fn required_footer(allow_session: bool) -> &'static str {
    if allow_session {
        rule_book::local(
            "↑↓ 选择 · Enter 确认 · 5 仅本次 · 6 本会话无沙箱 · Esc 拒绝",
            "↑↓ select · Enter confirm · 5 once · 6 session · Esc deny",
        )
    } else {
        rule_book::local(
            "↑↓ 选择 · Enter 确认 · 5 仅本次 · Esc 拒绝",
            "↑↓ select · Enter confirm · 5 once · Esc deny",
        )
    }
}

#[test]
fn unsandboxed_requires_a_distinct_explicit_choice() {
    use crate::engine::Decision;
    let (mut s, _rx) = approval();
    let mut request = s.clear_approval().unwrap();
    request.once_only = true;
    request.sandbox_choice = SandboxChoice::Required { allow_session: false };
    s.open_approval(request);
    let hint = approval_view(&mut s, 80).unwrap().hint;
    let footer = approval_cells(&hint, 80, 2).concat().replace(' ', "");
    assert_eq!(
        footer.contains("全局自动批准保留可用沙箱"),
        crate::permissions::global_auto(),
        "{footer}"
    );
    assert_eq!(s.approval_selected, 1, "opens on 3. 拒绝");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
    assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
    s.approval_opened_at = None;
    for c in "1246ya".chars() {
        assert!(matches!(key(&mut s, KeyCode::Char(c)), Action::None), "{c}");
    }
    key(&mut s, KeyCode::Up);
    assert_eq!(s.approval_selected, 0, "↑ wraps from Deny to 5. 无沙箱运行一次");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
    assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::Approve(Decision::UnsandboxedOnce)));
}

#[test]
fn required_hint_appends_the_global_auto_note_exactly_while_that_switch_is_on() {
    let note = rule_book::local(
        "（全局自动批准保留可用沙箱，仍遵守 deny、ask、计划和网络限制）",
        " (Global auto keeps available sandboxes. Deny, ask, plan and network rules still apply.)",
    );
    assert_eq!(note, global_auto_sandbox_note());
    let on = crate::permissions::global_auto();
    for (rule, once_only) in [(None, false), (Some("rule"), false), (None, true), (Some("rule"), true)] {
        for allow_session in [false, true] {
            let sandbox_choice = SandboxChoice::Required { allow_session };
            let hint = approval_hint(rule, once_only, sandbox_choice);
            assert_eq!(hint, format!("{}{}", required_footer(allow_session), if on { note } else { "" }));
            let rows = approval_plain("shell", "x", 80, rule, once_only, sandbox_choice);
            assert_eq!(rows.join(" ").ends_with(note), on, "{rows:?}");
        }
        assert_eq!(approval_hint(rule, once_only, SandboxChoice::Optional), required_footer(false), "the optional card has no 6");
        for other in [SandboxChoice::None, SandboxChoice::Optional] {
            assert!(!approval_hint(rule, once_only, other).contains(note), "{other:?}");
        }
    }
}

#[test]
fn required_global_auto_note_stays_visible_at_eighty_columns() {
    let squashed = |text: &str| text.replace(' ', "");
    for lang in [crate::i18n::Lang::ZhCn, crate::i18n::Lang::ZhTw, crate::i18n::Lang::En] {
        let _guard = crate::i18n::scoped(lang);
        for allow_session in [false, true] {
            let hint = format!("{}{}", required_footer(allow_session), global_auto_sandbox_note());
            assert!(hint.width() <= 2 * 80, "{lang:?} session={allow_session}: {} cells", hint.width());
            for width in [80, 100, 120, 200] {
                let rows = approval_cells(&hint, width, 2);
                assert!(rows.len() <= 2 && rows.iter().all(|row| row.width() <= width), "width {width}: {rows:?}");
                assert_eq!(squashed(&rows.concat()), squashed(&hint), "width {width}: {rows:?}");
            }
            let rows = approval_cells(&hint, 40, 2);
            let shown = rows.concat();
            assert!(shown.starts_with("↑↓") && shown.contains("Enter") && shown.contains("5 ") && shown.contains("Esc"), "{rows:?}");
            assert!(shown.width() <= 80 && rows.len() == 2, "{rows:?}");
        }
    }
}

#[test]
fn shell_once_never_aliases_a_missing_persistent_choice() {
    use crate::engine::Decision;
    let (mut s, _rx) = approval();
    let request = s.approval.as_mut().unwrap();
    request.name = "shell".into();
    request.sandbox_choice = SandboxChoice::Optional;
    assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Once)));
    key(&mut s, KeyCode::Up);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
    s.draft = "typing".into();
    assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::Approve(Decision::UnsandboxedOnce)), "after the grace a draft withholds nothing");
    let mut request = s.clear_approval().unwrap();
    request.once_only = true;
    s.open_approval(request);
    assert_eq!(s.approval_selected, 1, "the draft makes the card open on Deny");
    key(&mut s, KeyCode::Down);
    assert!(s.approval_in_grace());
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
    s.approval_opened_at = None;
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
}

#[test]
fn required_card_opens_on_deny_and_wraps_over_its_rows() {
    use crate::engine::Decision;
    for (allow_session, rows) in [(false, 2), (true, 3)] {
        let sandbox_choice = SandboxChoice::Required { allow_session };
        let mut s = sandboxed(sandbox_choice);
        let deny = rows - 1;
        assert_eq!(s.approval_selected, deny, "opens on its own Deny row");
        assert!(s.approval_in_grace());
        let choices = approval_choices(false, None, false, sandbox_choice);
        assert_eq!(choices.len(), rows, "{choices:?}");
        assert_eq!(choices[0].0, rule_book::local("5. 无沙箱运行一次", "5. Run once unsandboxed"));
        assert_eq!(choices[deny].0, crate::t!("3. 拒绝"));
        if allow_session {
            assert_eq!(choices[1].0, rule_book::local("6. 本会话无沙箱自动允许", "6. Allow unsandboxed this session"));
        }

        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
        for code in [KeyCode::Char('3'), KeyCode::Char('n'), KeyCode::Char('N'), KeyCode::Esc] {
            assert!(matches!(key(&mut s, code), Action::Approve(Decision::Deny)), "{code:?}");
        }
        for code in [KeyCode::Char('5'), KeyCode::Char('6')] {
            assert!(matches!(key(&mut s, code), Action::None), "{code:?} waits for the grace");
        }

        key(&mut s, KeyCode::Down);
        assert_eq!(s.approval_selected, 0, "↓ wraps from Deny to the first row");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None), "Enter on a positive row waits for the grace");
        s.approval_selected = deny;
        let mut expected = deny;
        for _ in 0..rows {
            key(&mut s, KeyCode::Down);
            expected = (expected + 1) % rows;
            assert_eq!(s.approval_selected, expected, "↓");
        }
        assert_eq!(expected, deny, "a full turn ↓ returns to Deny");
        for _ in 0..rows {
            key(&mut s, KeyCode::Up);
            expected = (expected + rows - 1) % rows;
            assert_eq!(s.approval_selected, expected, "↑");
        }
        assert_eq!(expected, deny, "a full turn ↑ returns to Deny");
        assert!(s.approval_in_grace(), "↑/↓ never end the grace of a sandbox card");

        s.approval_opened_at = None;
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::Approve(Decision::UnsandboxedOnce)));
        if allow_session {
            assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::Approve(Decision::UnsandboxedSession)));
        } else {
            assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::None), "6 is not offered");
        }
        s.approval_selected = 0;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
        if allow_session {
            s.approval_selected = 1;
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedSession)));
        }
        s.approval_selected = deny;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
        for c in "124ya".chars() {
            assert!(matches!(key(&mut s, KeyCode::Char(c)), Action::None), "{c} is not a key of this card");
        }
        assert_eq!(s.approval_selected, deny, "no other key moves the highlight");
    }
}

#[test]
fn required_card_with_a_draft_withholds_only_during_the_grace() {
    use crate::engine::Decision;
    for allow_session in [false, true] {
        let mut s = State::default();
        s.insert("git push");
        s.open_approval(pending(SandboxChoice::Required { allow_session }));
        let deny = 1 + usize::from(allow_session);
        assert_eq!(s.approval_selected, deny);
        assert!(s.approval_in_grace());
        key(&mut s, KeyCode::Up);
        assert_eq!(s.approval_selected, deny - 1, "↑ moves onto the last positive row");
        assert!(s.approval_in_grace());
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Char('n')), Action::Approve(Decision::Deny)));
        s.approval_opened_at = None;
        assert_eq!(s.draft, "git push", "the draft is kept");
        let expected = if allow_session { Decision::UnsandboxedSession } else { Decision::UnsandboxedOnce };
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(d) if d == expected));
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::Approve(Decision::UnsandboxedOnce)));
        if allow_session {
            assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::Approve(Decision::UnsandboxedSession)));
        } else {
            assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::None));
        }
        key(&mut s, KeyCode::Down);
        assert_eq!(s.approval_selected, deny);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
    }
}

#[test]
fn optional_card_keeps_its_grace_until_it_expires() {
    use crate::engine::Decision;
    let mut s = State::default();
    s.insert("typing");
    s.open_approval(pending(SandboxChoice::Optional));
    assert_eq!(s.approval_selected, 2, "opens on 3. 拒绝");
    key(&mut s, KeyCode::Down);
    assert_eq!(s.approval_selected, 3, "↓ moves from 3. 拒绝 to 5. 无沙箱运行一次");
    assert!(s.approval_in_grace(), "moving the highlight keeps the grace");
    for code in [KeyCode::Enter, KeyCode::Char('5'), KeyCode::Char('1'), KeyCode::Char('y')] {
        assert!(matches!(key(&mut s, code), Action::None), "{code:?} waits for the grace");
    }
    assert!(matches!(key(&mut s, KeyCode::Char('n')), Action::Approve(Decision::Deny)));
    s.approval_opened_at = None;
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
    for (code, expected) in [
        (KeyCode::Char('5'), Decision::UnsandboxedOnce),
        (KeyCode::Char('1'), Decision::Once),
        (KeyCode::Char('2'), Decision::Session),
        (KeyCode::Char('y'), Decision::Once),
    ] {
        assert!(matches!(key(&mut s, code), Action::Approve(d) if d == expected), "{code:?}");
    }
    s.approval_selected = 0;
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Once)));
}

#[test]
fn moving_the_highlight_ends_the_grace_of_an_ordinary_card_only() {
    for (sandbox_choice, kept) in [
        (SandboxChoice::None, false),
        (SandboxChoice::Optional, true),
        (SandboxChoice::Required { allow_session: false }, true),
        (SandboxChoice::Required { allow_session: true }, true),
    ] {
        let mut s = State::default();
        s.insert("typing");
        s.open_approval(pending(sandbox_choice));
        assert!(s.approval_in_grace());
        key(&mut s, KeyCode::Down);
        assert_eq!(s.approval_in_grace(), kept, "{sandbox_choice:?}");
    }
}

#[test]
fn a_panel_under_the_card_withholds_the_escalating_keys_only() {
    use crate::engine::Decision;
    for allow_session in [false, true] {
        let mut s = State { picker: Some(Picker::languages(crate::i18n::Lang::ZhCn)), ..Default::default() };
        s.open_approval(pending(SandboxChoice::Required { allow_session }));
        s.approval_opened_at = None;
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::None));
        s.approval_selected = 0;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Char('3')), Action::Approve(Decision::Deny)));
        s.approval_selected = usize::from(allow_session) + 1;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
    }
    let mut s = State { picker: Some(Picker::languages(crate::i18n::Lang::ZhCn)), ..Default::default() };
    s.open_approval(crate::engine::Approval {
        rule: Some("shell(git push)".into()),
        ..pending(SandboxChoice::Optional)
    });
    s.approval_opened_at = None;
    assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Char('1')), Action::Approve(Decision::Once)));
    assert!(matches!(key(&mut s, KeyCode::Char('2')), Action::Approve(Decision::Session)));
    s.approval_selected = 4;
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None), "Enter on 5 waits for the panel");
    s.approval_selected = 0;
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Once)));
}

#[test]
fn rows_and_decisions_line_up_for_every_card() {
    use crate::engine::Decision;
    let digit = |decision: &Decision| {
        match decision {
            Decision::Once => "1.",
            Decision::Session => "2.",
            Decision::Deny => "3.",
            Decision::Always => "4.",
            Decision::UnsandboxedOnce => "5.",
            Decision::UnsandboxedSession => "6.",
        }
    };
    for sandbox_choice in [
        SandboxChoice::None,
        SandboxChoice::Optional,
        SandboxChoice::Required { allow_session: false },
        SandboxChoice::Required { allow_session: true },
    ] {
        for mcp in [false, true] {
            for rule in [None, Some("shell(git push)")] {
                for once_only in [false, true] {
                    let choices = approval_choices(mcp, rule, once_only, sandbox_choice);
                    let decisions = approval_decisions(once_only, rule, sandbox_choice);
                    assert_eq!(choices.len(), decisions.len(), "{sandbox_choice:?} mcp={mcp} rule={rule:?} once={once_only}");
                    for ((label, _), decision) in choices.iter().zip(&decisions) {
                        assert!(label.starts_with(digit(decision)), "{label:?} is not the row of {decision:?}");
                    }
                    let mut s = State::default();
                    s.insert("x");
                    s.open_approval(crate::engine::Approval {
                        rule: rule.map(str::to_owned),
                        once_only,
                        ..pending(sandbox_choice)
                    });
                    let row = s.approval_selected;
                    assert_eq!(decisions[row], Decision::Deny, "{sandbox_choice:?} rule={rule:?} once={once_only}: a guarded card opens on its Deny row");
                    assert!(choices[row].0.starts_with("3."));
                    s.approval_opened_at = None;
                    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
                }
            }
        }
    }
}

#[test]
fn required_card_is_bilingual() {
    use crate::engine::Decision;
    for lang in [crate::i18n::Lang::ZhCn, crate::i18n::Lang::En] {
        let _guard = crate::i18n::scoped(lang);
        let mut s = sandboxed(SandboxChoice::Required { allow_session: true });
        let view = approval_view(&mut s, 80).unwrap();
        assert_eq!(view.actions.len(), 3);
        assert_eq!(view.actions[0].1, rule_book::local("可访问工作区外文件", "Can access files outside workspace"));
        assert_eq!(view.actions[1].0, rule_book::local("6. 本会话无沙箱自动允许", "6. Allow unsandboxed this session"));
        assert_eq!(view.actions[1].1, rule_book::local("本会话后续命令免逐条确认 · 仍遵守 deny/ask/plan", "Skip later prompts · deny/ask/plan still apply"));
        assert_eq!(view.actions[2].0, crate::t!("3. 拒绝"));
        let note = crate::permissions::global_auto().then(global_auto_sandbox_note).unwrap_or_default();
        assert_eq!(view.hint, format!("{}{note}", required_footer(true)));
        assert_eq!(approval_hint(None, false, SandboxChoice::Required { allow_session: false }), format!("{}{note}", required_footer(false)));
        assert_eq!(decision_note("shell", &Decision::UnsandboxedOnce), rule_book::local("已允许单次无沙箱运行", "Allowed once without sandbox"));
        assert_eq!(decision_note("shell", &Decision::UnsandboxedSession), rule_book::local("已允许本会话无沙箱运行", "Allowed unsandboxed for this session"));
        let plain = approval_plain("shell", "git push", 200, None, false, SandboxChoice::Required { allow_session: true });
        assert_eq!(plain.len(), 5, "{plain:?}");
        assert!(plain[1].starts_with(rule_book::local("5. 无沙箱运行一次", "5. Run once unsandboxed")));
        assert!(plain[2].starts_with(rule_book::local("6. 本会话无沙箱自动允许", "6. Allow unsandboxed this session")));
        assert!(plain[3].starts_with(crate::t!("3. 拒绝")));
        let plain = approval_plain("shell", "git push", 200, None, false, SandboxChoice::Required { allow_session: false });
        assert_eq!(plain.len(), 4, "{plain:?}");
        assert!(plain[2].starts_with(crate::t!("3. 拒绝")));
        assert!(plain.iter().all(|row| !row.contains('6')), "{plain:?}");
    }
}

#[test]
fn approval_choices_match_the_available_grants() {
    use crate::engine::Decision;
    let (mut s, _rx) = approval();
    assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::None));
    s.approval.as_mut().unwrap().rule = Some("write_file(src/sample.rs)".into());
    s.draft = "pending input".into();
    assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::Approve(Decision::Always)), "after the grace a draft withholds no shortcut");
    s.draft.clear();
    key(&mut s, KeyCode::Up);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Always)));
    let (mut s, _rx) = approval();
    s.approval.as_mut().unwrap().once_only = true;
    for shortcut in ['2', '4', 'a'] {
        assert!(matches!(key(&mut s, KeyCode::Char(shortcut)), Action::None));
    }
    key(&mut s, KeyCode::Down);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
}

#[test]
fn approval_question_takes_arrows_enter_and_every_shortcut_on_any_page() {
    use crate::engine::Decision;
    let same =
        |a: &Decision, b: &Decision| std::mem::discriminant(a) == std::mem::discriminant(b);
    let (mut s, mut decision) = approval();
    s.draft = "kept".into();
    for code in [
        KeyCode::Tab,
        KeyCode::Backspace,
        KeyCode::Char(' '),
        KeyCode::Char('x'),
        KeyCode::Delete,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::F(6),
    ] {
        assert!(matches!(key(&mut s, code), Action::None), "{code:?}");
    }
    assert!(
        matches!(
            s.key(KeyEvent::new_with_kind(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
                KeyEventKind::Repeat
            )),
            Action::None
        ),
        "a held key must not approve"
    );
    assert!(
        matches!(
            s.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            Action::None
        ),
        "Ctrl+y is not an answer"
    );
    assert!(
        matches!(
            s.key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT)),
            Action::None
        ),
        "Alt+↓ is not a move"
    );
    assert!(
        matches!(
            s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            Action::None
        ),
        "Ctrl+Enter is not an answer"
    );
    s.insert("typed meanwhile");
    s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(
        s.draft, "kept",
        "nothing typed or deleted reaches the draft"
    );
    assert!(s.approval.is_some() && s.approval_selected == 0);
    assert!(matches!(
        decision.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    // ↑/↓ cycle the highlight over the three rows and wrap at both ends; a
    // move answers nothing.
    for expected in [1, 2, 0] {
        assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
        assert_eq!(s.approval_selected, expected);
    }
    key(&mut s, KeyCode::Up);
    assert_eq!(s.approval_selected, 2, "↑ wraps before the first row");
    assert!(s.approval.is_some() && s.draft == "kept");

    // Enter sends the highlighted row: the first one by default, the second
    // and third after ↓, the first again once ↓ wraps round.
    let answers = |s: &mut State, code: KeyCode, expected: &Decision| matches!(key(s, code), Action::Approve(d) if same(&d, expected));
    for (moves, expected) in [
        (0, Decision::Once),
        (1, Decision::Session),
        (2, Decision::Deny),
        (3, Decision::Once),
    ] {
        s.approval_selected = 0;
        for _ in 0..moves {
            key(&mut s, KeyCode::Down);
        }
        assert!(
            answers(&mut s, KeyCode::Enter, &expected),
            "{moves} ↓ then Enter"
        );
    }
    s.approval_selected = 0;
    key(&mut s, KeyCode::Up);
    assert!(
        answers(&mut s, KeyCode::Enter, &Decision::Deny),
        "↑ from the first row wraps to the last"
    );

    s.approval_selected = 0;
    s.approval_opened_at = Some(std::time::Instant::now());
    assert_eq!(s.draft, "kept");
    for code in [
        KeyCode::Char('y'),
        KeyCode::Char('Y'),
        KeyCode::Char('a'),
        KeyCode::Char('A'),
        KeyCode::Char('1'),
        KeyCode::Enter,
    ] {
        assert!(
            matches!(key(&mut s, code), Action::None),
            "{code:?} is withheld during the grace period"
        );
    }
    assert_eq!(s.approval_selected, 0, "'a' moves nothing during the grace period");
    for code in [
        KeyCode::Char('n'),
        KeyCode::Char('N'),
        KeyCode::Char('3'),
        KeyCode::Esc,
    ] {
        assert!(
            answers(&mut s, code, &Decision::Deny),
            "{code:?} denies during the grace period"
        );
    }
    assert!(s.approval_in_grace());
    assert!(matches!(key(&mut s, KeyCode::Char('2')), Action::None));
    assert_eq!(
        s.approval_selected, 1,
        "digit 2 highlights session-allow instead of authorizing during the grace period"
    );
    assert!(!s.approval_in_grace(), "the move shows the card was read");

    assert_eq!(s.draft, "kept", "a non-empty draft withholds nothing after the grace");
    for (code, expected) in [
        (KeyCode::Char('1'), Decision::Once),
        (KeyCode::Char('2'), Decision::Session),
        (KeyCode::Char('3'), Decision::Deny),
        (KeyCode::Char('y'), Decision::Once),
        (KeyCode::Char('Y'), Decision::Once),
        (KeyCode::Char('n'), Decision::Deny),
        (KeyCode::Char('N'), Decision::Deny),
        (KeyCode::Esc, Decision::Deny),
    ] {
        assert!(answers(&mut s, code, &expected), "{code:?}");
    }
    s.approval_selected = 0;
    assert!(matches!(key(&mut s, KeyCode::Char('a')), Action::None));
    assert_eq!(s.approval_selected, 1);
    assert!(answers(&mut s, KeyCode::Enter, &Decision::Session));

    // A long summary pages the header, never the answer: on page 0 every key
    // answers at once, and so it does on any later page.
    let (reply, mut long) = tokio::sync::oneshot::channel();
    s.approval = Some(crate::engine::Approval {
        rule: None,
        once_only: false, sandbox_choice: SandboxChoice::None,
        name: "shell".into(),
        summary: "x".repeat(5000),
        reply: crate::engine::ApprovalReply::new(reply),
    });
    s.approval_page = 0;
    s.approval_selected = 2;
    assert!(answers(&mut s, KeyCode::Char('y'), &Decision::Once));
    assert!(answers(&mut s, KeyCode::Enter, &Decision::Deny));
    assert!(answers(&mut s, KeyCode::Char('2'), &Decision::Session));
    assert_eq!(s.approval_page, 0, "nothing was paged to answer");
    for page in 1..=40 {
        assert!(matches!(key(&mut s, KeyCode::PageDown), Action::None));
        assert_eq!(s.approval_page, page);
    }
    assert!(s.approval.is_some() && s.approval_selected == 2);
    assert!(
        answers(&mut s, KeyCode::Enter, &Decision::Deny),
        "Enter still answers on the last page"
    );
    assert!(matches!(key(&mut s, KeyCode::PageUp), Action::None));
    assert_eq!(s.approval_page, 39);
    assert!(answers(&mut s, KeyCode::Char('n'), &Decision::Deny));
    assert!(matches!(key(&mut s, KeyCode::PageUp), Action::None));
    assert_eq!(s.approval_page, 38, "PgUp only moves the page");

    let sent = s.approval.take().unwrap().reply;
    assert!(sent.send(Decision::Once).is_ok());
    assert!(matches!(long.try_recv(), Ok((Decision::Once, "host_terminal"))));
    let (orphan, _) = approval();
    assert!(orphan.approval.unwrap().reply.send(Decision::Once).is_err());

    let mut s = State::default();
    key(&mut s, KeyCode::Char('y'));
    assert_eq!(s.draft, "y");
}

fn inline_list_text(bytes: &[u8]) -> String {
    let frame = std::str::from_utf8(bytes).unwrap().strip_suffix("\x1b[K").unwrap();
    frame.split("\r\n").map(|row| {
        row.strip_prefix("\r\x1b[?7l").unwrap().strip_suffix("\x1b[?7h").unwrap()
    }).collect::<Vec<_>>().join("\r\n")
}

#[test]
fn approval_prompt_is_exact_and_wraps_when_plain_and_narrow() {
    assert_eq!(wrap("中文", 1), ["?", "?"]);
    let head = approval_head("write_file", "Write src/sample.rs");
    assert_eq!(head, "需要授权：write_file (Write src/sample.rs)");
    assert_eq!(
        approval_head("shell\nrm -rf /\t", "x\x1b[2J\ny"),
        "需要授权：shell rm -rf / (x[2J y)",
        "control codes and line breaks cannot forge a second line"
    );
    let wide = approval_plain("write_file", "Write src/sample.rs", 200, None, false, SandboxChoice::None);
    assert_eq!(
        wide,
        [
            "需要授权：write_file (Write src/sample.rs)",
            "1. 允许一次  本次放行该工具调用",
            "2. 本会话允许同类  本会话内自动放行同类工具",
            "3. 拒绝  拒绝本次调用",
            APPROVAL_HINT,
        ]
    );
    let squashed = |text: &str| text.replace(' ', "");
    let whole = format!(
        "{head} 1. 允许一次 本次放行该工具调用 2. 本会话允许同类 本会话内自动放行同类工具 3. 拒绝 拒绝本次调用 {APPROVAL_HINT}"
    );
    for width in [12, 24, 40, 47] {
        let rows = approval_plain("write_file", "Write src/sample.rs", width, None, false, SandboxChoice::None);
        assert_eq!(
            squashed(&rows.concat()),
            squashed(&whole),
            "width {width}: {rows:?}"
        );
        assert!(
            rows.iter()
                .all(|row| row.width() <= width && !row.is_empty()),
            "width {width}: {rows:?}"
        );
    }
    let x = "x".repeat(50);
    let long = [
        "需要授权：",
        "shell",
        &format!("({}", "x".repeat(9)),
        &"x".repeat(10),
        &"x".repeat(10),
        &"x".repeat(10),
        &"x".repeat(10),
        "x)",
        "1.",
        "允许一次",
        "本次放行该",
        "工具调用",
        "2.",
        "本会话允许",
        "同类",
        "本会话内自",
        "动放行同类",
        "工具",
        "3. 拒绝",
        "拒绝本次调",
        "用",
        "↑↓ 选择 ·",
        "Enter 确认",
        "· 1/2/3 或",
        "y/a/n 快捷",
        "· Esc 拒绝",
    ]
    .join("\n");
    assert_eq!(
        approval_plain("shell", &x, 10, None, false, SandboxChoice::None).join("\n"),
        long,
        "a summary without spaces is split by cells, every row within the width"
    );
    for width in [30, 40, 47, 48, 80] {
        let rows = approval_cells(APPROVAL_HINT, width, 2);
        assert!(rows.len() <= 2, "width {width}: {rows:?}");
        assert!(
            rows.iter().all(|row| row.width() <= width),
            "width {width}: {rows:?}"
        );
        assert_eq!(
            squashed(&rows.concat()),
            squashed(APPROVAL_HINT),
            "width {width}: {rows:?}"
        );
    }
    for width in [24, 25] {
        let rows = approval_cells(APPROVAL_HINT, width, 2);
        assert_eq!(rows.len(), 2, "width {width}: {rows:?}");
        assert!(
            rows.iter().all(|row| row.width() <= width),
            "width {width}: {rows:?}"
        );
        assert!(
            squashed(APPROVAL_HINT).starts_with(&squashed(&rows.concat())),
            "only the end of the hint is clipped: {rows:?}"
        );
        assert!(
            rows.concat().contains("Enter")
                && rows.concat().contains("y/a/n")
                && rows.concat().contains("Esc"),
            "every key stays visible: {rows:?}"
        );
    }
    let tiny = approval_cells(APPROVAL_HINT, 10, 2);
    assert_eq!(
        tiny,
        ["↑↓ 选择 · ", "Enter 确认"],
        "clipped rows stay in bounds"
    );
    assert_eq!(
        approval_cells(APPROVAL_HINT, 80, 2),
        [APPROVAL_HINT],
        "a wide footer keeps the hint on one row"
    );
    assert_eq!(
        approval_cells(APPROVAL_HINT, 40, 2),
        ["↑↓ 选择 · Enter 确认 · 1/2/3 或 y/a/n", "快捷 · Esc 拒绝"],
        "whole words while they fit"
    );
    assert_eq!(
        approval_cells(APPROVAL_HINT, 24, 2),
        ["↑↓ 选择 · Enter 确认 · 1", "/2/3 或 y/a/n 快捷 · Esc"],
        "a narrow footer still shows every key"
    );
    assert_eq!(
        approval_cells(&format!("{APPROVAL_HINT}{APPROVAL_PAGES}"), 80, 2),
        [format!("{APPROVAL_HINT}{APPROVAL_PAGES}")],
        "the paging suffix fits a wide footer on the same row"
    );
    assert_eq!(
        approval_cells(&format!("{APPROVAL_HINT}{APPROVAL_PAGES}"), 40, 2),
        [
            "↑↓ 选择 · Enter 确认 · 1/2/3 或 y/a/n",
            "快捷 · Esc 拒绝 · PgUp/PgDn 查看完整",
        ]
    );
    assert_eq!(cells("中a", 2), ["中", "a"]);
    assert!(
        cells("中a", 0).is_empty(),
        "a wide character cannot fit one column"
    );
    assert_eq!(wrap("a  b", 3), ["a", "b"]);
    assert_eq!(
        decision_note("write_file", &crate::engine::Decision::Once),
        "已允许一次：write_file"
    );
    assert_eq!(
        decision_note("shell", &crate::engine::Decision::Session),
        "本会话允许同类：shell"
    );
    assert_eq!(
        decision_note("shell\x1b[2J", &crate::engine::Decision::Deny),
        "已拒绝：shell[2J"
    );

    // The view: one header page on screen, the running status below the hint,
    // and no paging suffix until the header has more than one page.
    let mut state = State::default();
    assert!(approval_view(&mut state, 80).is_none());
    let pending = |summary: &str| {
        let (reply, _) = tokio::sync::oneshot::channel();
        crate::engine::Approval {
            rule: None,
            once_only: false, sandbox_choice: SandboxChoice::None,
            name: "shell".into(),
            summary: summary.into(),
            reply: crate::engine::ApprovalReply::new(reply),
        }
    };
    state.status = "⠋ 3s · 调用工具".into();
    state.approval = Some(pending("echo ok"));
    let view = approval_view(&mut state, 100).unwrap();
    assert_eq!(view.page, "需要授权：shell (echo ok)");
    assert_eq!(view.hint, APPROVAL_HINT);
    assert_eq!(view.status, "⠋ 3s · 调用工具");
    assert_eq!(state.approval_page, 0);

    // Alternate mode: the header page and the three choices in the menu area,
    // the footer below it, the first row highlighted.
    let mut out = Screen::new(Vec::new(), true);
    approval_rows(&mut out, &view, true, Theme::Default, 24, 100).unwrap();
    let text = String::from_utf8(out.writer).unwrap();
    assert!(
        text.starts_with("\x1b[18;1H\r\x1b[?7l\x1b[1;33m需要授权：shell (echo ok)\x1b[0m\x1b[?7h\x1b[K"),
        "{text:?}"
    );
    assert!(
        text.contains("\x1b[19;1H\r\x1b[?7l\x1b[1;36m[1. 允许一次] 本次放行该工具调用\x1b[0m\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l 2. 本会话允许同类 本会话内自动放行同类工具\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l 3. 拒绝      拒绝本次调用\x1b[?7h\x1b[K"),
        "the first row highlighted, the other two plain: {text:?}"
    );
    assert!(
        text.ends_with(&format!(
            "\x1b[22;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[23;1H\r\x1b[?7l\x1b[1m{APPROVAL_HINT}\x1b[0m\x1b[?7h\x1b[K\x1b[24;1H\r\x1b[?7l\x1b[2m⠋ 3s · 调用工具\x1b[0m\x1b[?7h\x1b[K\x1b[?25l",
            "─".repeat(100)
        )),
        "separator, hint on the input row, the running status on the status row, cursor hidden: {text:?}"
    );
    assert_eq!(text.matches("\x1b[1;36m").count(), 1, "{text:?}");
    assert!(
        !text.contains('›'),
        "no prompt or cursor while the question waits: {text:?}"
    );
    state.approval_selected = 1;
    let view = approval_view(&mut state, 100).unwrap();
    assert_eq!(view.selected, 1, "the view carries the highlighted row");
    let mut moved = Screen::new(Vec::new(), true);
    approval_rows(&mut moved, &view, true, Theme::Default, 24, 100).unwrap();
    let text = String::from_utf8(moved.writer).unwrap();
    assert!(
        text.contains("\x1b[19;1H\r\x1b[?7l 1. 允许一次  本次放行该工具调用\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l\x1b[1;36m[2. 本会话允许同类] 本会话内自动放行同类工具\x1b[0m\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l 3. 拒绝      拒绝本次调用\x1b[?7h\x1b[K"),
        "the highlight follows the selected row: {text:?}"
    );
    assert_eq!(text.matches("\x1b[1;36m").count(), 1, "{text:?}");
    state.approval_selected = 0;

    // Narrow: every row clips to the width and the hint takes both footer rows.
    let view = approval_view(&mut state, 30).unwrap();
    let keys = approval_cells(APPROVAL_HINT, 30, 2);
    assert_eq!(keys.len(), 2, "{keys:?}");
    let mut narrow = Screen::new(Vec::new(), true);
    approval_rows(&mut narrow, &view, true, Theme::Default, 24, 30).unwrap();
    let text = String::from_utf8(narrow.writer).unwrap();
    assert!(
        text.contains("\x1b[18;1H\r\x1b[?7l\x1b[1;33m需要授权：shell (echo ok)\x1b[0m\x1b[?7h\x1b[K\x1b[19;1H\r\x1b[?7l\x1b[1;36m[1. 允许一次] 本次放行该工具调\x1b[0m\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l 2. 本会话允许同类 本会话内自\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l 3. 拒绝      拒绝本次调用\x1b[?7h\x1b[K"),
        "rows clip to the width: {text:?}"
    );
    assert!(
        text.ends_with(&format!(
            "\x1b[22;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[23;1H\r\x1b[?7l\x1b[1m{}\x1b[0m\x1b[?7h\x1b[K\x1b[24;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[?25l",
            "─".repeat(30),
            keys[0],
            keys[1]
        )) && !text.contains("调用工具"),
        "the hint takes both footer rows when narrow: {text:?}"
    );

    // A terminal too small for the list draws the footer alone.
    let keys = approval_cells(APPROVAL_HINT, 10, 2);
    let mut small = Screen::new(Vec::new(), true);
    approval_rows(&mut small, &view, true, Theme::Default, 2, 10).unwrap();
    let text = String::from_utf8(small.writer).unwrap();
    assert_eq!(
        text,
        format!(
            "\x1b[1;1H\r\x1b[?7l\x1b[1m{}\x1b[0m\x1b[?7h\x1b[K\x1b[2;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[?25l",
            keys[0], keys[1]
        ),
        "no list and no separator on a two-row terminal"
    );

    // A terminal with room for the header and one row shows the header and the
    // highlighted row; the keys still answer for every row.
    state.approval = Some(pending("echo ok"));
    state.approval_selected = 1;
    let view = approval_view(&mut state, 100).unwrap();
    let mut short = Screen::new(Vec::new(), true);
    approval_rows(&mut short, &view, true, Theme::Default, 7, 100).unwrap();
    let text = String::from_utf8(short.writer).unwrap();
    assert!(
        text.contains("\x1b[3;1H\r\x1b[?7l\x1b[1;33m需要授权：shell (echo ok)\x1b[0m\x1b[?7h\x1b[K\x1b[4;1H\r\x1b[?7l\x1b[1;36m[2. 本会话允许同类] 本会话内自动放行同类工具\x1b[0m\x1b[?7h\x1b[K\x1b[5;1H\r\x1b[?7l\x1b[2m")
            && !text.contains("允许一次"),
        "the header and the highlighted row above the footer: {text:?}"
    );

    // A long header pages: the suffix joins the hint and the status counts pages;
    // the page is clamped to the last one when the terminal narrows.
    let pages = cells(&approval_head("shell", &"x".repeat(5000)), 80);
    assert!(pages.len() > 40);
    state.approval = Some(pending(&"x".repeat(5000)));
    state.approval_page = 5;
    let view = approval_view(&mut state, 80).unwrap();
    assert_eq!(view.page, pages[5]);
    assert_eq!(view.hint, format!("{APPROVAL_HINT}{APPROVAL_PAGES}"));
    assert_eq!(view.status, format!("PgUp/PgDn 6/{}", pages.len()));
    state.approval_page = pages.len() + 3;
    let view = approval_view(&mut state, 80).unwrap();
    assert_eq!(state.approval_page, pages.len() - 1);
    assert_eq!(view.page, pages[pages.len() - 1]);
    assert_eq!(
        view.status,
        format!("PgUp/PgDn {}/{}", pages.len(), pages.len())
    );

    // NO_COLOR keeps the rows and the positioning, without any style.
    state.approval = Some(pending("echo ok"));
    state.approval_page = 0;
    state.approval_selected = 0;
    let view = approval_view(&mut state, 30).unwrap();
    let mut plain = Screen::new(Vec::new(), false);
    approval_rows(&mut plain, &view, false, Theme::Default, 24, 30).unwrap();
    let text = String::from_utf8(plain.writer).unwrap();
    assert!(
        text.contains(
            "\x1b[19;1H\r\x1b[?7l[1. 允许一次] 本次放行该工具调\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l 2. 本会话允许同类 本会话内自\x1b[?7h\x1b[K"
        ),
        "NO_COLOR keeps the row text: {text:?}"
    );
    assert!(
        !text.contains("\x1b[1;36m")
            && !text.contains("\x1b[1;33m")
            && !text.contains("\x1b[0m")
            && !text.contains("\x1b[1m")
            && !text.contains("\x1b[2m"),
        "NO_COLOR drops the styles and keeps only positioning: {text:?}"
    );

    // Inline mode: the same rows, one after another, ended by the status row;
    // the next redraw erases all of them and nothing but SGR codes are emitted.
    state.status.clear();
    state.approval = Some(pending("echo ok"));
    state.approval_selected = 2;
    let view = approval_view(&mut state, 100).unwrap();
    let mut inline = Screen::new(Vec::new(), true);
    inline.inline = true;
    approval_inline(&mut inline, &view, true, Theme::Default, 24, 100).unwrap();
    assert_eq!(
        view.status, "",
        "no running status leaves the status row empty"
    );
    let text = inline_list_text(&inline.writer);
    assert_eq!(
        text,
        format!(
            "\x1b[1;33m需要授权：shell (echo ok)\x1b[0m\r\n 1. 允许一次  本次放行该工具调用\r\n 2. 本会话允许同类 本会话内自动放行同类工具\r\n\x1b[1;36m[3. 拒绝]     拒绝本次调用\x1b[0m\r\n\x1b[2m{}\x1b[0m\r\n\x1b[1m{APPROVAL_HINT}\x1b[0m\r\n",
            "─".repeat(20)
        ),
        "the highlighted row follows `selected` and the status row is last: {text:?}"
    );
    assert!(inline.inline_drawn && inline.inline_up == 6);
    assert_eq!(
        inline.inline_row_widths,
        [25, 32, 43, 26, 20, APPROVAL_HINT.width(), 0],
        "every row is booked for a narrowing redraw, the empty status included"
    );
    for at in text.match_indices("\x1b[").map(|(at, _)| at) {
        let tail = &text[at + 2..];
        let end = tail
            .find(|c: char| !c.is_ascii_digit() && c != ';')
            .unwrap();
        assert_eq!(tail.as_bytes()[end], b'm', "only SGR codes: {text:?}");
    }
    inline.restore_at(inline.width, 24).unwrap();
    let erased = String::from_utf8(inline.writer).unwrap();
    assert!(
        erased.ends_with("\x1b[?25l\x1b[6A\x1b[1G\x1b[J"),
        "the next redraw erases exactly the six rows above the status: {erased:?}"
    );
    assert!(!inline.inline_drawn && inline.inline_up == 0);

    // A running status closes the prompt and is booked like the rows above it,
    // so a narrower terminal counts its wraps before erasing.
    state.status = "⠋ 2s · 调用工具: Write · 排队 0 · Ctrl+C 取消".into();
    let view = approval_view(&mut state, 100).unwrap();
    let mut running = Screen::new(Vec::new(), true);
    running.inline = true;
    approval_inline(&mut running, &view, true, Theme::Default, 24, 100).unwrap();
    let text = inline_list_text(&running.writer);
    assert!(
        text.ends_with(&format!(
            "\x1b[1m{APPROVAL_HINT}\x1b[0m\r\n\x1b[2m{}\x1b[0m",
            state.status
        )),
        "the status row is last: {text:?}"
    );
    assert_eq!(
        running.inline_row_widths,
        [25, 32, 43, 26, 20, APPROVAL_HINT.width(), state.status.width()],
        "the status row is booked after the hint: {:?}",
        running.inline_row_widths
    );
    assert!(
        running.inline_up == 6,
        "the status row still ends the prompt"
    );
}

const OPTIONS: [&str; 3] = ["方案 A：轻量", "方案 B：完整", "方案 C：延后"];
const SINGLE_HINT: &str = "↑↓ 选择 · Enter 确认 · 1-3 快捷 · Esc 取消";

fn question(
    multi: bool,
    options: &[&str],
) -> (State, tokio::sync::oneshot::Receiver<Option<String>>) {
    let (reply, answer) = tokio::sync::oneshot::channel();
    let state = State {
        question: Some(crate::engine::Question {
            question: "用哪个方案？".into(),
            options: options.iter().map(|option| (*option).to_owned()).collect(),
            multi,
            reply,
        }),
        question_checked: vec![false; options.len()],
        ..State::default()
    };
    (state, answer)
}

#[test]
fn grapheme_backspace_in_question_search_picker_and_mcp_filter() {
    let (mut q, _reply) = question(false, &[]);
    key(&mut q, KeyCode::Enter);
    let mut search = State { search: Some(Search::default()), ..State::default() };
    let mut picker = State {
        picker: Some(Picker::sessions(vec![], None, &Default::default())),
        ..State::default()
    };
    let runtime = mcp_runtime();
    let mut mcp = mcp_panel(&runtime, Default::default(), vec![], true);
    for state in [&mut q, &mut search, &mut picker, &mut mcp] {
        state.insert("a👩‍⚕️");
        key(state, KeyCode::Backspace);
    }
    assert_eq!(q.question_input.as_deref(), Some("a"));
    assert_eq!(search.search.unwrap().query, "a");
    assert_eq!(picker.picker.unwrap().query, "a");
    assert_eq!(mcp.prompt().0, "a");
}

/// FS-P2-G1-C01: every sub-input edits ZWJ/VS16 emoji as one unit. The
/// cursor-bearing connect field moves and deletes by grapheme on Backspace,
/// Delete, Left and Right; the append-only question, search, picker and MCP
/// filter inputs never leave half a cluster behind.
#[test]
fn fs_p2_g1_c01_sub_input_grapheme_edits() {
    use unicode_segmentation::UnicodeSegmentation;
    const ZWJ: &str = "👩‍⚕️";
    const VS16: &str = "❤️";
    let boundaries = |text: &str| text.grapheme_indices(true).map(|(i, _)| i).collect::<Vec<_>>();
    let check = |text: &str, cursor: usize| {
        let ends = cursor == text.len();
        assert!(ends || boundaries(text).contains(&cursor), "cursor {cursor} is mid-grapheme in {text:?} ({:x?})", text.as_bytes());
    };
    let ctrl = |state: &mut State, code: KeyCode| state.key(KeyEvent::new(code, KeyModifiers::CONTROL));
    // Connect field: both emoji families, all four keys, from every grapheme boundary.
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let mut state = State { connect: Some(Connect::start(runtime.handle().clone())), ..State::default() };
    // Region inserts the text as typed (Base would strip the ZWJ as a URL).
    state.connect.as_mut().unwrap().step = connect::Step::Region;
    let mut selected = 0;
    let text = format!("a{ZWJ}{VS16}z");
    state.connect.as_mut().unwrap().insert(&text, &mut selected);
    let field = state.connect.as_ref().unwrap();
    assert_eq!((&*field.field.text, field.field.cursor), (&text[..], text.len()));
    for _ in 0..4 {
        key(&mut state, KeyCode::Left);
        let field = state.connect.as_ref().unwrap();
        check(&field.field.text, field.field.cursor);
    }
    assert_eq!(state.connect.as_ref().unwrap().field.cursor, 0);
    for _ in 0..4 {
        key(&mut state, KeyCode::Right);
        let field = state.connect.as_ref().unwrap();
        check(&field.field.text, field.field.cursor);
    }
    key(&mut state, KeyCode::Home);
    key(&mut state, KeyCode::Delete);
    key(&mut state, KeyCode::Right);
    key(&mut state, KeyCode::Right);
    key(&mut state, KeyCode::Delete);
    assert_eq!(&*state.connect.as_ref().unwrap().field.text, &format!("{ZWJ}{VS16}"));
    key(&mut state, KeyCode::End);
    for expected in [ZWJ.to_string(), String::new()] {
        key(&mut state, KeyCode::Backspace);
        assert_eq!(state.connect.as_ref().unwrap().field.text, expected);
    }
    state.connect = None;
    // Append-only inputs: the question's custom row, search, picker and MCP filter.
    let (mut q, _reply) = question(false, &[]);
    key(&mut q, KeyCode::Enter);
    let runtime = mcp_runtime();
    let query = |state: &State| -> String {
        if let Some(input) = &state.question_input { return input.clone(); }
        if let Some(s) = &state.search { return s.query.clone(); }
        if let Some(p) = &state.picker { return p.query.clone(); }
        state.mcp.as_ref().map(|panel| panel.query.clone()).unwrap_or_default()
    };
    // Each input starts empty: the question's custom row is reopened with
    // Enter after Esc, the panels are rebuilt.
    for round in 0..3 {
        let text = [format!("a{ZWJ}"), format!("b{VS16}"), format!("{ZWJ}{VS16}")][round].clone();
        if q.question_input.is_none() {
            key(&mut q, KeyCode::Enter);
        }
        let mut search = State { search: Some(Search::default()), ..State::default() };
        let mut picker = State { picker: Some(Picker::sessions(vec![], None, &Default::default())), ..State::default() };
        let mut mcp = mcp_panel(&runtime, Default::default(), vec![], true);
        for state in [&mut q, &mut search, &mut picker, &mut mcp] {
            assert_eq!(query(state), "", "the input starts empty");
            state.insert(&text);
            assert_eq!(query(state), text);
            key(state, KeyCode::Backspace);
            let expected = text.strip_suffix(if text.ends_with(ZWJ) { ZWJ } else { VS16 }).unwrap();
            assert_eq!(query(state), expected, "Backspace must remove one grapheme from {text:?}");
            // The question row has no Ctrl+U: Esc closes it and Enter opens a
            // fresh one; the panels clear in place.
            if state.question_input.is_some() {
                key(state, KeyCode::Esc);
                key(state, KeyCode::Enter);
            } else {
                ctrl(state, KeyCode::Char('u'));
            }
            assert_eq!(query(state), "", "{text:?} cleared");
            // Left/Right/Delete leave these inputs and their cursor alone.
            state.insert(ZWJ);
            key(state, KeyCode::Left);
            key(state, KeyCode::Right);
            key(state, KeyCode::Delete);
            assert_eq!(query(state), ZWJ);
        }
        // Leave the question's custom row closed for the next round.
        if q.question_input.is_some() {
            key(&mut q, KeyCode::Esc);
            if q.question.is_none() {
                let (fresh, _) = question(false, &[]);
                q = fresh;
            }
        }
    }
}

#[test]
fn question_popup_single_takes_arrows_numbers_custom_and_esc() {
    use tokio::sync::oneshot::error::TryRecvError::Empty;
    let (mut s, mut answer) = question(false, &OPTIONS);
    s.draft = "kept".into();
    let typed = |s: &mut State, text: &str| {
        for c in text.chars() {
            key(s, KeyCode::Char(c));
        }
    };
    let answered = |s: &mut State, code: KeyCode, expected: Option<&str>| matches!(key(s, code), Action::Answer(a) if a.as_deref() == expected);

    // Keys that are no answer leave the question, the highlight and the draft
    // alone; a held or modified key is no answer either.
    for code in [
        KeyCode::Tab,
        KeyCode::Backspace,
        KeyCode::Delete,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::Char(' '),
        KeyCode::Char('x'),
        KeyCode::Char('4'),
        KeyCode::Char('9'),
        KeyCode::F(6),
    ] {
        assert!(matches!(key(&mut s, code), Action::None), "{code:?}");
    }
    for event in [
        KeyEvent::new_with_kind(KeyCode::Char('1'), KeyModifiers::NONE, KeyEventKind::Repeat),
        KeyEvent::new(KeyCode::Char('2'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        assert!(
            matches!(s.key(event), Action::None),
            "a held or modified key must not answer: {event:?}"
        );
    }
    assert!(s.question.is_some() && s.question_selected == 0 && s.draft == "kept");
    assert!(matches!(answer.try_recv(), Err(Empty)));
    s.insert("typed meanwhile");
    assert_eq!(s.draft, "kept", "nothing typed reaches the draft");

    // ↑/↓ cycle the highlight over the options and the custom row, wrapping at
    // both ends; a move answers nothing.
    for expected in [1, 2, 3, 0] {
        assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
        assert_eq!(s.question_selected, expected);
    }
    key(&mut s, KeyCode::Up);
    assert_eq!(s.question_selected, 3, "↑ wraps before the first row");
    assert_eq!(
        s.question_rows()[3].0,
        format!("4. {QUESTION_CUSTOM}"),
        "the custom row is last"
    );

    // Enter sends the highlighted option.
    for (moves, expected) in [(0, OPTIONS[0]), (1, OPTIONS[1]), (2, OPTIONS[2])] {
        s.question_selected = 0;
        for _ in 0..moves {
            key(&mut s, KeyCode::Down);
        }
        assert!(
            answered(&mut s, KeyCode::Enter, Some(expected)),
            "{moves} ↓ then Enter"
        );
    }

    // The number of an option answers at once; the custom row has no shortcut.
    for (digit, expected) in [('1', OPTIONS[0]), ('2', OPTIONS[1]), ('3', OPTIONS[2])] {
        assert!(
            answered(&mut s, KeyCode::Char(digit), Some(expected)),
            "{digit}"
        );
    }
    assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::None));
    assert!(s.question_input.is_none());

    // PgUp/PgDn only move the page of a long header, never the answer.
    key(&mut s, KeyCode::PageDown);
    key(&mut s, KeyCode::PageDown);
    key(&mut s, KeyCode::PageUp);
    assert_eq!(s.question_page, 1);
    assert!(s.question.is_some() && s.question_selected == 2);
    assert!(
        answered(&mut s, KeyCode::Enter, Some(OPTIONS[2])),
        "the page does not change what Enter sends"
    );

    // The custom row opens the input; list keys do nothing there, characters
    // build the answer, a paste lands in it and the draft is never touched.
    s.question_selected = 3;
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.question_input.as_deref(), Some(""));
    assert!(matches!(answer.try_recv(), Err(Empty)));
    for code in [
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::PageDown,
        KeyCode::Tab,
        KeyCode::Home,
    ] {
        assert!(matches!(key(&mut s, code), Action::None), "{code:?}");
    }
    assert_eq!(s.question_input.as_deref(), Some(""), "still empty");
    assert_eq!((s.question_selected, s.question_page), (3, 1));
    typed(&mut s, "都不要");
    s.insert(" pasted");
    assert_eq!(s.question_input.as_deref(), Some("都不要 pasted"));
    key(&mut s, KeyCode::Backspace);
    assert_eq!(s.question_input.as_deref(), Some("都不要 paste"));
    assert_eq!(s.draft, "kept", "Backspace edits the answer, not the draft");
    s.question_input = Some("  ".into());
    assert!(
        matches!(key(&mut s, KeyCode::Enter), Action::None),
        "whitespace alone submits nothing"
    );
    assert_eq!(s.question_input.as_deref(), Some("  "));

    // Esc leaves the input for the list without answering; the answer is sent
    // trimmed once Enter follows text.
    s.question_input = Some("draft answer".into());
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert_eq!(s.question_input, None);
    assert!(s.question.is_some() && s.question_selected == 3);
    assert!(matches!(answer.try_recv(), Err(Empty)));
    key(&mut s, KeyCode::Enter);
    typed(&mut s, "  都不要  ");
    assert!(answered(&mut s, KeyCode::Enter, Some("都不要")));
    assert_eq!(s.question_input, None);

    // Esc in the list cancels; the display sends whichever it got.
    assert!(answered(&mut s, KeyCode::Esc, None));
    assert!(
        matches!(answer.try_recv(), Err(Empty)),
        "the key only decides"
    );
    let sent = s.question.take().unwrap().reply;
    assert!(sent.send(Some("方案 A".into())).is_ok());
    assert_eq!(answer.try_recv(), Ok(Some("方案 A".into())));
    let (orphan, _) = question(false, &OPTIONS);
    assert!(orphan.question.unwrap().reply.send(None).is_err());

    // Without a question the keys go to the draft.
    let mut s = State::default();
    key(&mut s, KeyCode::Char('y'));
    assert_eq!(s.draft, "y");
}

#[test]
fn question_popup_multi_toggles_with_space_and_submits_checked() {
    use tokio::sync::oneshot::error::TryRecvError::Empty;
    let (mut s, mut answer) = question(true, &OPTIONS);
    s.draft = "kept".into();
    let checked = |s: &State, expected: &[bool]| s.question_checked == expected;
    let rows = |s: &State| {
        s.question_rows()
            .into_iter()
            .map(|(label, _)| label)
            .collect::<Vec<_>>()
    };
    let typed = |s: &mut State, text: &str| {
        for c in text.chars() {
            key(s, KeyCode::Char(c));
        }
    };
    assert_eq!(
        rows(&s),
        [
            "[ ] 1. 方案 A：轻量",
            "[ ] 2. 方案 B：完整",
            "[ ] 3. 方案 C：延后",
            "4. 自定义输入…"
        ]
    );
    assert_eq!(s.question_rows()[3].1, QUESTION_CUSTOM_NOTE);
    assert!(
        s.question_rows()[..3]
            .iter()
            .all(|(_, note)| note.is_empty())
    );

    // Enter with nothing checked submits nothing; the question stays.
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(s.question.is_some());

    // Space toggles the highlighted row and a digit toggles its option, whatever
    // is highlighted; the answer lists the checked options in their own order.
    assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
    assert!(checked(&s, &[true, false, false]));
    assert!(matches!(key(&mut s, KeyCode::Char('3')), Action::None));
    assert!(checked(&s, &[true, false, true]));
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Char(' '));
    assert!(checked(&s, &[true, true, true]));
    key(&mut s, KeyCode::Char(' '));
    assert!(checked(&s, &[true, false, true]));
    assert_eq!(
        rows(&s)[..3],
        [
            "[x] 1. 方案 A：轻量",
            "[ ] 2. 方案 B：完整",
            "[x] 3. 方案 C：延后"
        ]
    );
    assert!(matches!(answer.try_recv(), Err(Empty)));
    assert!(
        matches!(
            key(&mut s, KeyCode::Enter),
            Action::Answer(text) if text == Some("方案 A：轻量, 方案 C：延后".into())
        ),
        "the answer is the checked options joined with a comma"
    );

    // A custom answer becomes a checked row between the options and the custom
    // row; an option's own text checks that option instead.
    key(&mut s, KeyCode::Down);
    key(&mut s, KeyCode::Down);
    assert_eq!(s.question_selected, 3, "the custom row");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert!(s.question_input.is_some());
    typed(&mut s, "都不要");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.question_input, None, "back in the list");
    assert_eq!(s.question_extras, [("都不要".to_owned(), true)]);
    assert_eq!(s.question_selected, 3, "the new row is the highlighted one");
    assert_eq!(
        rows(&s),
        [
            "[x] 1. 方案 A：轻量",
            "[ ] 2. 方案 B：完整",
            "[x] 3. 方案 C：延后",
            "[x] 都不要",
            "4. 自定义输入…"
        ]
    );
    key(&mut s, KeyCode::Down);
    assert_eq!(s.question_selected, 4, "the custom row moved down");
    assert!(
        matches!(key(&mut s, KeyCode::Char(' ')), Action::None),
        "Space opens the input on the custom row"
    );
    assert!(s.question_input.is_some());
    typed(&mut s, OPTIONS[1]);
    key(&mut s, KeyCode::Enter);
    assert!(
        checked(&s, &[true, true, true]),
        "an option's text checks it"
    );
    assert_eq!(s.question_extras.len(), 1);
    key(&mut s, KeyCode::Enter);
    assert!(s.question_input.is_some());
    typed(&mut s, "都不要");
    key(&mut s, KeyCode::Enter);
    assert_eq!(
        s.question_extras,
        [("都不要".to_owned(), true)],
        "the same answer again checks the existing row"
    );

    // The extra row toggles like an option and joins the answer after them.
    key(&mut s, KeyCode::Up);
    assert_eq!(s.question_selected, 3);
    key(&mut s, KeyCode::Char(' '));
    assert_eq!(s.question_extras, [("都不要".to_owned(), false)]);
    assert!(
        matches!(
            key(&mut s, KeyCode::Enter),
            Action::Answer(text) if text == Some("方案 A：轻量, 方案 B：完整, 方案 C：延后".into())
        ),
        "an unchecked custom answer is left out"
    );
    key(&mut s, KeyCode::Char(' '));
    for digit in ['1', '2', '3'] {
        key(&mut s, KeyCode::Char(digit));
    }
    assert!(
        matches!(key(&mut s, KeyCode::Enter), Action::Answer(text) if text == Some("都不要".into())),
        "a custom answer alone is the answer"
    );

    // ↑/↓ wrap over the options, the custom answer and the custom row.
    s.question_selected = 0;
    key(&mut s, KeyCode::Up);
    assert_eq!(s.question_selected, 4);
    for expected in 0..=4 {
        key(&mut s, KeyCode::Down);
        assert_eq!(s.question_selected, expected);
    }
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::Answer(None)));
    assert!(matches!(answer.try_recv(), Err(Empty)));
    assert_eq!(s.draft, "kept");
}

#[test]
fn question_popup_plain_wraps_and_inline_books_its_rows() {
    let options: Vec<String> = OPTIONS.iter().map(|option| (*option).to_owned()).collect();
    let custom_label = format!("4. {QUESTION_CUSTOM}");
    let custom = row_text(&custom_label, QUESTION_CUSTOM_NOTE);
    assert!(
        custom.starts_with(&custom_label) && custom.ends_with(QUESTION_CUSTOM_NOTE),
        "the custom row is its label, padded to the note column, then the note: {custom:?}"
    );
    assert_eq!(question_head("用哪个方案？"), "? 用哪个方案？");
    assert_eq!(
        question_head("用哪个方案？\n\x1b[2J\tx"),
        "? 用哪个方案？ [2J x",
        "control codes and line breaks cannot forge a second line"
    );
    assert_eq!(question_hint(false, 3, false), SINGLE_HINT);
    assert_eq!(
        question_hint(false, 9, false),
        "↑↓ 选择 · Enter 确认 · 1-9 快捷 · Esc 取消"
    );
    assert_eq!(question_hint(true, 3, false), QUESTION_HINT_MULTI);
    assert_eq!(question_hint(false, 3, true), QUESTION_HINT_INPUT);
    assert_eq!(
        question_plain("用哪个方案？", &options, false, 200),
        [
            "? 用哪个方案？",
            "1. 方案 A：轻量",
            "2. 方案 B：完整",
            "3. 方案 C：延后",
            &custom,
            SINGLE_HINT,
        ]
    );
    assert_eq!(
        question_plain("用哪个方案？", &options, true, 200),
        [
            "? 用哪个方案？",
            "[ ] 1. 方案 A：轻量",
            "[ ] 2. 方案 B：完整",
            "[ ] 3. 方案 C：延后",
            custom.as_str(),
            QUESTION_HINT_MULTI,
        ]
    );
    let squashed = |text: &str| text.replace(' ', "");
    let whole = format!(
        "? 用哪个方案？ 1. 方案 A：轻量 2. 方案 B：完整 3. 方案 C：延后 4. {QUESTION_CUSTOM} {QUESTION_CUSTOM_NOTE} {SINGLE_HINT}"
    );
    for width in [10, 12, 24, 40, 47] {
        let rows = question_plain("用哪个方案？", &options, false, width);
        assert_eq!(
            squashed(&rows.concat()),
            squashed(&whole),
            "width {width}: {rows:?}"
        );
        assert!(
            rows.iter()
                .all(|row| row.width() <= width && !row.is_empty()),
            "width {width}: {rows:?}"
        );
    }
    assert_eq!(
        question_plain("用哪个方案？", &options, false, 10)[..3],
        ["?", "用哪个方案", "？"],
        "a header without spaces is split by cells, every row within the width"
    );

    // The view: the header page, the hint of the mode and the running status; the
    // input shows the typed text instead and never pages.
    let (mut state, _answer) = question(false, &OPTIONS);
    state.status = "⠋ 3s · 调用工具".into();
    state.question_selected = 1;
    let view = question_view(&mut state, 100).unwrap();
    assert_eq!(view.page, "? 用哪个方案？");
    assert_eq!(view.selected, 1);
    assert_eq!(view.hint, SINGLE_HINT);
    assert_eq!(view.status, "⠋ 3s · 调用工具");
    let (reply, _) = tokio::sync::oneshot::channel();
    state.question = Some(crate::engine::Question {
        question: "x".repeat(5000),
        options: options.clone(),
        multi: false,
        reply,
    });
    let pages = cells(&question_head(&"x".repeat(5000)), 80);
    assert!(pages.len() > 40);
    state.question_page = 5;
    let view = question_view(&mut state, 80).unwrap();
    assert_eq!(view.page, pages[5]);
    assert_eq!(view.hint, format!("{SINGLE_HINT}{APPROVAL_PAGES}"));
    assert_eq!(view.status, format!("PgUp/PgDn 6/{}", pages.len()));
    state.question_page = pages.len() + 3;
    let view = question_view(&mut state, 80).unwrap();
    assert_eq!(
        state.question_page,
        pages.len() - 1,
        "clamped to the last page"
    );
    assert_eq!(view.page, pages[pages.len() - 1]);
    state.question_input = Some("答案".into());
    let view = question_view(&mut state, 80).unwrap();
    assert_eq!(
        view.hint, QUESTION_HINT_INPUT,
        "the input carries no paging suffix"
    );
    assert_eq!(view.status, "> 答案");
    let mut none = State::default();
    assert!(question_view(&mut none, 100).is_none());

    // Alternate mode: the header page and the rows in the menu area, the footer
    // below it, the highlighted row marked.
    let (mut state, _answer) = question(false, &OPTIONS);
    state.status = "⠋ 3s · 调用工具".into();
    let view = question_view(&mut state, 100).unwrap();
    let items = state.question_rows();
    let mut out = Screen::new(Vec::new(), true);
    list_rows(&mut out, &view, &items, true, Theme::Default, 24, 100).unwrap();
    let text = String::from_utf8(out.writer).unwrap();
    assert!(
        text.starts_with("\x1b[17;1H\r\x1b[?7l\x1b[1;33m? 用哪个方案？\x1b[0m\x1b[?7h\x1b[K"),
        "{text:?}"
    );
    assert!(
        text.contains(&format!(
            "\x1b[18;1H\r\x1b[?7l\x1b[1;36m[1. 方案 A：轻量]\x1b[0m\x1b[?7h\x1b[K\x1b[19;1H\r\x1b[?7l 2. 方案 B：完整\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l 3. 方案 C：延后\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l {custom}\x1b[?7h\x1b[K"
        )),
        "the first row highlighted, the others plain, the custom row with its note: {text:?}"
    );
    assert!(
        text.ends_with(&format!(
            "\x1b[22;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[23;1H\r\x1b[?7l\x1b[1m{SINGLE_HINT}\x1b[0m\x1b[?7h\x1b[K\x1b[24;1H\r\x1b[?7l\x1b[2m⠋ 3s · 调用工具\x1b[0m\x1b[?7h\x1b[K\x1b[?25l",
            "─".repeat(100)
        )),
        "separator, hint, status, cursor hidden: {text:?}"
    );
    assert_eq!(text.matches("\x1b[?7l").count(), 8, "every row disables autowrap: {text:?}");
    assert_eq!(
        text.matches("\x1b[?7h").count(),
        text.matches("\x1b[?7l").count(),
        "autowrap is restored after every row: {text:?}"
    );
    assert!(text.ends_with("\x1b[?7h\x1b[K\x1b[?25l"), "the last row restores autowrap: {text:?}");
    assert_eq!(text.matches("\x1b[1;36m").count(), 1, "{text:?}");
    assert!(
        !text.contains('›'),
        "no prompt while the question waits: {text:?}"
    );

    // A small terminal keeps the highlighted row visible.
    state.question_selected = 3;
    let view = question_view(&mut state, 100).unwrap();
    let mut short = Screen::new(Vec::new(), true);
    list_rows(&mut short, &view, &items, true, Theme::Default, 7, 100).unwrap();
    let text = String::from_utf8(short.writer).unwrap();
    assert!(
        text.contains(&format!(
            "\x1b[3;1H\r\x1b[?7l\x1b[1;33m? 用哪个方案？\x1b[0m\x1b[?7h\x1b[K\x1b[4;1H\r\x1b[?7l\x1b[1;36m{}\x1b[0m\x1b[?7h\x1b[K\x1b[5;1H\r\x1b[?7l\x1b[2m",
            row_text(&format!("[4. {QUESTION_CUSTOM}]"), QUESTION_CUSTOM_NOTE)
        )) && !text.contains("方案 A"),
        "the header and the highlighted row above the footer: {text:?}"
    );
    assert_eq!(text.matches("\x1b[?7l").count(), 5, "every short-window row disables autowrap: {text:?}");
    assert_eq!(
        text.matches("\x1b[?7h").count(),
        text.matches("\x1b[?7l").count(),
        "the short window restores autowrap after every row: {text:?}"
    );
    assert!(text.ends_with("\x1b[?7h\x1b[K\x1b[?25l"), "the short window ends with autowrap on: {text:?}");

    // Multi rows carry their boxes, the custom answers between options and the
    // custom row; NO_COLOR keeps the text and the positioning without a style.
    let (mut state, _answer) = question(true, &OPTIONS);
    state.question_checked = vec![true, false, true];
    state.question_extras = vec![("都不要".into(), false)];
    state.question_selected = 3;
    let view = question_view(&mut state, 100).unwrap();
    assert_eq!(view.hint, QUESTION_HINT_MULTI);
    let items = state.question_rows();
    assert_eq!(
        items
            .iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>(),
        [
            "[x] 1. 方案 A：轻量",
            "[ ] 2. 方案 B：完整",
            "[x] 3. 方案 C：延后",
            "[ ] 都不要",
            "4. 自定义输入…"
        ]
    );
    let mut plain = Screen::new(Vec::new(), false);
    list_rows(&mut plain, &view, &items, false, Theme::Default, 24, 30).unwrap();
    let text = String::from_utf8(plain.writer).unwrap();
    assert!(
        text.contains("\x1b[16;1H\r\x1b[?7l? 用哪个方案？\x1b[?7h\x1b[K\x1b[17;1H\r\x1b[?7l [x] 1. 方案 A：轻量\x1b[?7h\x1b[K\x1b[18;1H\r\x1b[?7l [ ] 2. 方案 B：完整\x1b[?7h\x1b[K\x1b[19;1H\r\x1b[?7l [x] 3. 方案 C：延后\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l[[ ] 都不要]\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l 4. 自定义输入… 输入自己的答案\x1b[?7h\x1b[K\x1b[22;1H\r\x1b[?7l──────────────────────────────\x1b[?7h\x1b[K\x1b[23;1H\r\x1b[?7l↑↓ 选择 · Space 勾选 · Enter\x1b[?7h\x1b[K\x1b[24;1H\r\x1b[?7l提交 · Esc 取消\x1b[?7h\x1b[K"),
        "NO_COLOR keeps the rows, the highlighted one bracketed: {text:?}"
    );
    assert_eq!(text.matches("\x1b[?7l").count(), 9, "every NO_COLOR row disables autowrap: {text:?}");
    assert_eq!(
        text.matches("\x1b[?7h").count(),
        text.matches("\x1b[?7l").count(),
        "NO_COLOR restores autowrap after every row: {text:?}"
    );
    assert!(text.ends_with("\x1b[?7h\x1b[K\x1b[?25l"), "NO_COLOR ends with autowrap on: {text:?}");
    assert!(
        !text.contains("\x1b[1;36m")
            && !text.contains("\x1b[1;33m")
            && !text.contains("\x1b[0m")
            && !text.contains("\x1b[1m")
            && !text.contains("\x1b[2m"),
        "NO_COLOR drops the styles and keeps only positioning: {text:?}"
    );

    // Inline mode: the same rows one after another, the status row last, booked
    // for the next redraw; only SGR codes are emitted.
    let (mut state, _answer) = question(false, &OPTIONS);
    state.question_selected = 1;
    let view = question_view(&mut state, 100).unwrap();
    let items = state.question_rows();
    let mut inline = Screen::new(Vec::new(), true);
    inline.inline = true;
    list_inline(&mut inline, &view, &items, true, Theme::Default, 24, 100).unwrap();
    assert_eq!(
        view.status, "",
        "no running status leaves the status row empty"
    );
    let text = inline_list_text(&inline.writer);
    assert_eq!(
        text,
        format!(
            "\x1b[1;33m? 用哪个方案？\x1b[0m\r\n 1. 方案 A：轻量\r\n\x1b[1;36m[2. 方案 B：完整]\x1b[0m\r\n 3. 方案 C：延后\r\n {custom}\r\n\x1b[2m{}\x1b[0m\r\n\x1b[1m{SINGLE_HINT}\x1b[0m\r\n",
            "─".repeat(20)
        ),
        "the highlighted row follows `selected`: {text:?}"
    );
    assert!(inline.inline_drawn && inline.inline_up == 7);
    assert_eq!(
        inline.inline_row_widths,
        [
            "? 用哪个方案？".width(),
            " 1. 方案 A：轻量".width(),
            "[2. 方案 B：完整]".width(),
            " 3. 方案 C：延后".width(),
            format!(" {custom}").width(),
            20,
            SINGLE_HINT.width(),
            0
        ],
        "every row is booked for a narrowing redraw, the empty status included"
    );
    for at in text.match_indices("\x1b[").map(|(at, _)| at) {
        let tail = &text[at + 2..];
        let end = tail
            .find(|c: char| !c.is_ascii_digit() && c != ';')
            .unwrap();
        assert_eq!(tail.as_bytes()[end], b'm', "only SGR codes: {text:?}");
    }
    inline.restore_at(inline.width, 24).unwrap();
    let erased = String::from_utf8(inline.writer).unwrap();
    assert!(
        erased.ends_with("\x1b[?25l\x1b[7A\x1b[1G\x1b[J"),
        "the next redraw erases exactly the seven rows above the status: {erased:?}"
    );
    assert!(!inline.inline_drawn && inline.inline_up == 0);

    // The plain transcript prints the row the highlight moved to, a toggle and a
    // custom answer, and the hint of the mode entered, instead of redrawing.
    let (mut state, _answer) = question(true, &OPTIONS);
    let noted = |out: &mut Screen<Vec<u8>>, state: &mut State, code: KeyCode| -> String {
        let before = (
            state.question_selected,
            state.question_rows(),
            state.question_input.clone(),
        );
        assert!(matches!(key(state, code), Action::None), "{code:?}");
        let written = out.writer.len();
        question_plain_note(out, state, before.0, &before.1, before.2.as_deref(), code)
            .unwrap();
        String::from_utf8(out.writer[written..].to_vec()).unwrap()
    };
    let mut plain = Screen::new(Vec::new(), false);
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::Down),
        "> [ ] 2. 方案 B：完整\r\n"
    );
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::Char(' ')),
        "> [x] 2. 方案 B：完整\r\n"
    );
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::Char('2')),
        "> [ ] 2. 方案 B：完整\r\n"
    );
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::PageDown),
        "",
        "paging prints nothing"
    );
    key(&mut state, KeyCode::Down);
    key(&mut state, KeyCode::Down);
    assert_eq!(state.question_selected, 3);
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::Enter),
        format!("{QUESTION_HINT_INPUT}\r\n"),
        "opening the input prints its hint"
    );
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::Char('都')),
        "",
        "typing is echoed in place"
    );
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::Esc),
        format!("{QUESTION_HINT_MULTI}\r\n"),
        "Esc discards the typed text: only the hint of the list returns"
    );
    assert!(state.question_extras.is_empty());
    key(&mut state, KeyCode::Enter);
    state.question_input = Some("都不要".into());
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::Enter),
        format!("> 都不要\r\n{QUESTION_HINT_MULTI}\r\n"),
        "a custom answer, then the hint of the list"
    );
    assert_eq!(
        noted(&mut plain, &mut state, KeyCode::Up),
        "> [ ] 3. 方案 C：延后\r\n"
    );

    // In the plain transcript the prompt line echoes the answer being typed in
    // place of the draft, and shows nothing while the list waits.
    state.question_input = Some("都不要".into());
    plain.width = 20;
    plain_input(&mut plain, &mut state).unwrap();
    assert!(
        plain.writer.ends_with("\r> 都不要".as_bytes()),
        "the answer replaces the prompt: {:?}",
        plain.writer
    );
    assert_eq!(plain.plain_draft, 2 + "都不要".width());
    state.question_input = None;
    plain_input(&mut plain, &mut state).unwrap();
    assert_eq!(plain.plain_draft, 0, "the echo is erased with the input");
    assert_eq!(state.draft, "");
}

#[test]
fn mention_menu_completes_paths_and_dismisses_without_clearing() {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "lyon-mention-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    for path in ["src/alpha.rs", "src/beryl.rs", "docs/read"] {
        std::fs::write(root.join(path), "x").unwrap();
    }
    let mut s = State {
        tools: Some(crate::tools::Tools::new(&root, false, false).unwrap()),
        ..State::default()
    };
    let tab = |s: &mut State| key(s, KeyCode::Tab);

    s.insert("@src/alpha.rs，继续");
    for _ in 0..6 {
        key(&mut s, KeyCode::Left);
    }
    tab(&mut s);
    assert_eq!(s.draft, "@src/alpha.rs，继续");
    assert_eq!(s.cursor, "@src/alpha.rs".len());
    key(&mut s, KeyCode::End);
    key(&mut s, KeyCode::Esc);
    key(&mut s, KeyCode::Esc);

    s.insert("请看@src/a");
    assert!(s.shown().is_some());
    assert!(matches!(s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)), Action::None));
    assert_eq!(s.draft, "请看@src/a\n");
    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    s.insert("请看@src/a");
    assert_eq!(
        s.menu(),
        Some(Menu::Mention {
            at: 6,
            query: "src/a".into()
        }),
        "CJK text before @ opens the menu without a space"
    );
    assert_eq!(s.entries(), [("@src/alpha.rs".to_owned(), String::new())]);
    assert!(matches!(tab(&mut s), Action::None));
    assert_eq!(s.draft, "请看@src/alpha.rs ");
    assert_eq!(s.cursor, s.draft.len());
    assert_eq!(s.menu(), None, "the trailing space ends the mention");
    assert_eq!(
        s.mentions.as_ref().unwrap().0,
        "src/a",
        "the walk is cached per query"
    );

    s.insert("@src/beryl.rs");
    assert!(
        matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "请看@src/alpha.rs @src/beryl.rs")
    );
    s.insert("@src/be");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
    assert_eq!(s.draft, "@src/beryl.rs ");

    s.insert("@docs/r");
    assert!(matches!(tab(&mut s), Action::None));
    assert_eq!(s.draft, "@src/beryl.rs @docs/read ");

    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    s.insert("/read @src/a");
    assert_eq!(
        s.mention(),
        Some((6, "src/a".into())),
        "slash arguments complete too"
    );
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert_eq!(s.draft, "/read @src/a");
    assert_eq!(s.menu(), None);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/read @src/a"));
    assert_eq!(s.history.last(), Some(&"/read @src/a".to_owned()));

    s.insert("@src/");
    assert_eq!(s.entries().len(), 2);
    key(&mut s, KeyCode::Down);
    assert_eq!(s.selected, 1);
    assert!(matches!(tab(&mut s), Action::None));
    assert_eq!(s.draft, "@src/beryl.rs ");
    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    s.insert("@");
    assert_eq!(
        s.entries(),
        [
            ("@docs/read".to_owned(), String::new()),
            ("@src/alpha.rs".to_owned(), String::new()),
            ("@src/beryl.rs".to_owned(), String::new())
        ],
        "an empty query lists everything, sorted"
    );
    assert!(matches!(
        s.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)),
        Action::None
    ));
    assert!(matches!(tab(&mut s), Action::None));
    assert_eq!(s.draft, "@docs/read ");

    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    s.insert("mail me@example.com");
    assert_eq!(s.menu(), None);
    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    s.insert("/he");
    assert_eq!(s.menu(), Some(Menu::Slash));
    assert_eq!(
        State {
            tools: None,
            ..State::default()
        }
        .mention(),
        None,
        "preview has no completion source"
    );

    for (draft, steps, expected, cursor) in [
        ("@src/a and more", 6, "@src/alpha.rs and more", 13),
        ("@src/a, x", 6, "@src/alpha.rs, x", 13),
        ("@src/a中文", 6, "@src/alpha.rs 中文", 14),
        ("@src/alpha.rsmore", 13, "@src/alpha.rs more", 14),
    ] {
        key(&mut s, KeyCode::End);
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        s.insert(draft);
        key(&mut s, KeyCode::Home);
        for _ in 0..steps {
            key(&mut s, KeyCode::Right);
        }
        assert!(s.menu().is_some(), "{draft}");
        assert!(matches!(tab(&mut s), Action::None), "{draft}");
        assert_eq!(s.draft, expected);
        assert_eq!(s.cursor, cursor, "{draft}");
    }
    assert!(matches!(
        s.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        Action::None
    ));
    assert!(matches!(key(&mut s, KeyCode::Backspace), Action::None));
    assert!(s.menu().is_some(), "editing brings the dismissed menu back");

    key(&mut s, KeyCode::End);
    s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    s.insert("@src/a");
    for code in [KeyCode::Right, KeyCode::Left, KeyCode::Home, KeyCode::End] {
        key(&mut s, KeyCode::Home);
        key(&mut s, KeyCode::Right);
        assert_eq!(s.entries().len(), 3, "the cursor after @ lists every file");
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Down);
        assert_eq!(s.selected, 2);
        key(&mut s, code);
        assert_eq!(s.selected, 0, "{code:?} restarts the @ selection");
    }
    assert!(matches!(tab(&mut s), Action::None));
    assert_eq!(s.draft, "@src/alpha.rs ");

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn shift_enter_edits_instead_of_accepting_completion() {
    let shift = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
    for draft in ["/he", "/help", "/permissions mode", "/effort "] {
        let mut s = State::default();
        s.insert(draft);
        assert_eq!(s.shown(), Some(Menu::Slash), "{draft}");
        if draft.ends_with(' ') { key(&mut s, KeyCode::Down); }
        assert!(matches!(s.key(shift), Action::None));
        assert_eq!(s.draft, format!("{draft}\n"));
        assert_eq!(s.cursor, s.draft.len());
        assert!(s.history.is_empty() && s.shown().is_none() && !s.menu_navigated);
    }
    let mut s = State::default();
    s.insert("/he中文");
    key(&mut s, KeyCode::Left);
    assert!(matches!(s.key(shift), Action::None));
    assert_eq!(s.draft, "/he中\n文");
    assert_eq!(s.cursor, "/he中\n".len());
}

#[test]
fn ctr42_handoff_preserves_history_and_completions_match() -> io::Result<()> {
    for pinned in [true, false] {
        let mut out = Screen::new(Vec::new(), true);
        out.set_mode(Mode::Inline);
        out.pinned_dock = pinned;
        clear_view(&mut out, &mut State::default(), None)?;
        prepare_live_page(&mut out)?;
        let frame = String::from_utf8(out.writer).unwrap();
        assert_eq!(frame.matches("\x1b[2K").count(), usize::from(out.rows));
        assert!(!frame.contains("\x1b[2J") && !frame.contains("\x1b[3J"));
    }
    let entries = |cmd: &str| SUBCOMMANDS.iter().find(|(c, _)| *c == cmd).unwrap().1
        .iter().map(|(sub, _)| *sub).collect::<std::collections::BTreeSet<_>>();
    assert_eq!(entries("/plugin"), entries("/plugins"));
    assert!(entries("/effort").contains("minimal"));
    for key in ["mode reset", "mode read-only", "mode full-access", "global status", "once cancel", "check shell "] {
        assert!(entries("/permissions").contains(key));
    }
    Ok(())
}

#[test]
fn review_pages_the_transcript_and_any_key_returns_to_the_bottom() {
    let mut s = State {
        scrollable: true,
        ..State::default()
    };
    s.insert("/");
    assert!(matches!(key(&mut s, KeyCode::PageUp), Action::None));
    let size = page_size(terminal::size().map_or(24, |(_, rows)| rows));
    let last_page = (s.entries().len() - 1) / size * size;
    assert_eq!(
        s.selected, last_page,
        "the open slash menu pages first: its last page"
    );
    key(&mut s, KeyCode::Esc);
    let Action::Scroll(up) = key(&mut s, KeyCode::PageUp) else {
        panic!("PageUp reviews");
    };
    let Action::Scroll(down) = key(&mut s, KeyCode::PageDown) else {
        panic!("PageDown reviews");
    };
    assert!(up < 0 && down == -up);
    assert!(
        matches!(
            key(
                &mut State {
                    scrollable: false,
                    ..State::default()
                },
                KeyCode::PageUp
            ),
            Action::None
        ),
        "inline and plain modes keep their native scrollback"
    );
    assert_eq!(
        s.draft, "/",
        "the first Esc hid the picker and kept the draft"
    );
    key(&mut s, KeyCode::Esc);
    key(&mut s, KeyCode::Esc);
    assert!(s.draft.is_empty(), "double Esc clears it");

    s.insert("hello");
    s.scroll = Some(4);
    assert!(matches!(key(&mut s, KeyCode::PageUp), Action::Scroll(_)));
    assert_eq!(s.scroll, Some(4), "paging keeps the review position");
    for code in [KeyCode::End, KeyCode::Esc] {
        s.scroll = Some(4);
        assert!(matches!(key(&mut s, code), Action::None));
        assert_eq!(s.scroll, None);
        assert_eq!(s.draft, "hello", "leaving the review never edits the draft");
    }
    s.scroll = Some(4);
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "hello"));
    assert_eq!(s.scroll, None);
    s.scroll = Some(4);
    key(&mut s, KeyCode::Char('中'));
    assert_eq!(s.scroll, None);
    assert_eq!(s.draft, "中");

    assert_eq!(scrolled(30, 21, None, -20), Some(0));
    assert_eq!(scrolled(30, 21, Some(0), 20), None);
    assert_eq!(scrolled(30, 21, None, -3), Some(6));
    assert_eq!(scrolled(30, 21, Some(6), 3), None);
    assert_eq!(scrolled(30, 21, Some(6), -3), Some(3));
    assert_eq!(
        scrolled(30, 21, Some(3), 100),
        None,
        "overshoot lands at the bottom"
    );
    assert_eq!(
        scrolled(30, 21, None, -100),
        Some(0),
        "overshoot stops at the oldest row"
    );
    assert_eq!(
        scrolled(5, 21, None, -20),
        None,
        "a short transcript cannot scroll"
    );
    assert_eq!(
        scrolled(21, 21, Some(0), -1),
        None,
        "a full single screen has no older rows"
    );

    let line = status_line("⠋ 3s · 调用工具 · 排队 0 · Ctrl+C 取消", SCROLL_HINT, 60);
    assert!(
        line.ends_with(SCROLL_HINT) && line.width() == 60,
        "{line:?}"
    );
    assert!(line.starts_with('⠋'));
    let narrow = status_line("abcdefghij", "↑ 回看中", 14);
    assert_eq!(narrow, "abcde ↑ 回看中");
    assert_eq!(
        status_line("abcdefghij", "↑ 回看中", 9),
        " ↑ 回看中",
        "the label yields first"
    );
    assert_eq!(status_line("", "就绪", 10), "      就绪");
    assert_eq!(
        status_line("标签", "就绪", 4),
        "就绪",
        "the right label wins when cramped"
    );
}

#[test]
fn review_view_draws_buffered_rows_with_their_style_and_holds_new_text() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 10;
    for text in ["L01", "L02", "L03", "L04", "L05", "L06", "L07", "L08"] {
        transcript(&mut out, text).unwrap();
    }
    assert_eq!(transcript_rows(&out), 9, "eight lines plus the cursor row");
    assert_eq!(line_rows("abc\n", 10), (1, vec![0]));
    assert_eq!(line_rows("abc", 10), (1, vec![0]));
    assert_eq!(line_rows("", 10), (0, vec![0]));
    assert_eq!(line_rows("\n", 10), (1, vec![0]));
    assert_eq!(
        line_rows(&format!("{}\n", "a".repeat(23)), 10),
        (3, vec![0, 10, 20]),
        "wrapped rows start where the terminal would break"
    );

    out.writer.clear();
    draw_scroll(&mut out, 2, 8).unwrap();
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert_eq!(text.matches("\x1b[2K").count(), 5, "clear only the transcript");
    assert!(!text.contains("\x1b[J"));
    for (row, line) in ["L03", "L04", "L05", "L06", "L07"].iter().enumerate() {
        assert!(
            text.contains(&format!("\x1b[{};1H{line}", row + 1)),
            "{text:?}"
        );
    }
    for hidden in ["L01", "L02", "L08"] {
        assert!(
            !text.contains(hidden),
            "{hidden} is outside the reviewed rows: {text:?}"
        );
    }
    assert_eq!(
        out.column, 0,
        "reviewing leaves the transcript cursor alone"
    );

    let mut styled_out = Screen::new(Vec::new(), true);
    styled_out.width = 6;
    styled_out.append("\x1b[2m· 中文字太多啦\n").unwrap();
    styled_out.append("\x1b[1;36mT\x1b[0m plain\n").unwrap();
    let (count, starts) = line_rows("\x1b[2m· 中文字太多啦\n", 6);
    assert_eq!((count, starts), (3, vec![0, 13, 22]));
    draw_scroll(&mut styled_out, 0, 9).unwrap();
    let text = String::from_utf8(styled_out.writer).unwrap();
    assert!(text.contains("\x1b[1;1H\x1b[2m· 中文"), "{text:?}");
    assert!(
        text.contains("· 中文字太多啦\x1b[0m\x1b[4;1H"),
        "wrapped rows stay contiguous: {text:?}"
    );
    assert!(text.contains("\x1b[1;36mT\x1b[0m plain"), "{text:?}");
    assert_eq!(style_at("\x1b[1;36mabc\x1b[0mdef", 15), "\x1b[0m");
    assert_eq!(style_at("\x1b[1;36mabc\x1b[0mdef", 7), "\x1b[1;36m");
    assert_eq!(
        style_at("\x1b[2mfrom\x1b[0m", 7),
        "\x1b[2m",
        "only the escape's own m ends it"
    );
    assert_eq!(style_at("abcdef", 3), "");

    out.held = true;
    out.writer.clear();
    transcript(&mut out, "L09").unwrap();
    reply_save(&mut out);
    assert!(
        out.writer.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.writer)
    );
    assert_eq!(out.lines.back().map(String::as_str), Some("L09\n"));
    assert_eq!(transcript_rows(&out), 10);
    assert_eq!(out.column, 0);
    out.held = false;
    transcript(&mut out, "L10").unwrap();
    assert!(
        String::from_utf8(out.writer.clone())
            .unwrap()
            .contains("L10\r\n")
    );

    let mut bounded = Screen::new(Vec::new(), true);
    for index in 0..TRANSCRIPT_MAX_LINES + 8 {
        bounded.append(&format!("{index}\n")).unwrap();
    }
    assert_eq!(bounded.lines.len(), TRANSCRIPT_MAX_LINES);
    assert_eq!(bounded.lines_bytes, bounded.lines.iter().map(String::len).sum::<usize>());
    assert_eq!(bounded.lines.front().map(String::as_str), Some("8\n"));
}

#[test]
fn multi_turn_review_reaches_banner_and_preserves_clipped_anchor() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 80;
    let mut state = State::default();
    brand(&mut out,&state,None).unwrap();
    for i in 0..650 { out.append(&format!("user {i}\nanswer {i}\n")).unwrap(); }
    let top = scrolled(transcript_rows(&out),20,None,-2000).unwrap();
    assert_eq!((top,out.base),(0,0));
    out.writer.clear();
    draw_scroll(&mut out,top,FOOTER+20).unwrap();
    let view = String::from_utf8_lossy(&out.writer);
    assert!(view.contains(out.lines[0].trim_end()) && view.contains("user 0") && view.contains("answer 0"));
    out.forget();
    out.width = 20;
    let cmd = "curl ".to_owned()+&"x".repeat(135);
    out.append(&cmd).unwrap();
    out.append("\nafter\n").unwrap();
    out.writer.clear();
    draw_scroll(&mut out,0,FOOTER+7).unwrap();
    assert!(String::from_utf8_lossy(&out.writer).contains(&cmd));
    state.scroll = Some(2);
    out.held = true;
    out.writer.clear();
    resized(&mut out,&mut state,10,FOOTER+3,true).unwrap();
    assert_eq!(state.scroll,Some(4));
    let view = String::from_utf8_lossy(&out.writer);
    assert!(view.contains(&cmd[40..70]) && !view.contains(&cmd[40..71]) && !view.contains("after"));
    assert_eq!(line_row_count("e\u{301}👩‍💻中\n",3),2);
    out.append(&"a".repeat(TRANSCRIPT_MAX_BYTES)).unwrap();
    assert_eq!((out.lines_bytes,out.lines.len()),(TRANSCRIPT_MAX_BYTES,1));
    assert_eq!(out.evicted_rows,15);
    out.forget();
    assert_eq!(out.lines_bytes,0);
    assert_eq!(scrolled(15,10,Some(999),-1),Some(4));
}

fn reply_save(out: &mut Screen<Vec<u8>>) {
    out.save().unwrap();
}
#[test]
fn language_picker_shows_all_languages_and_filters_by_code_or_name() {
    let picker = Picker::languages(crate::i18n::Lang::Ja);
    assert_eq!(picker.items.len(), 12);
    assert_eq!(picker.items[3].key, "ja");
    assert_eq!(picker.items[3].note, "当前");
    assert_eq!(picker.items[0].key, "zh-CN");
    assert!(picker.items[0].note.is_empty());
    let mut picker = Picker::languages(crate::i18n::Lang::ZhCn);
    picker.insert("日本語");
    assert_eq!(picker.matches(), vec![3]);
    assert_eq!(picker.chosen(0).unwrap().key, "ja");
    assert_eq!(picker.command("ja"), "/language ja");
    picker.query.clear();
    picker.insert("english");
    assert_eq!(picker.matches(), vec![2]);
    picker.query.clear();
    picker.insert("zh-tw");
    assert_eq!(picker.matches(), vec![1]);
}

#[test]
fn language_command_switches_at_once_and_persists_to_the_config_file() {
    let root = std::env::temp_dir().join(format!("lyon-terminal-lang-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("language");
    let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
    let mut out = Screen::new(Vec::new(), false);
    let mut state = State::default();
    let mut committed = None;
    language_command_with(&mut out, &mut state, " ja ", true, |lang| {
        committed = Some(lang);
        crate::platform::atomic_config(&file, format!("{}\n", lang.code()).as_bytes())
    })
    .unwrap();
    assert_eq!(committed, Some(crate::i18n::Lang::Ja));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "ja\n");
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        text.contains(
            "UI language switched to: ja · 日本語 (Japanese). Restart Lyon to apply across the full UI."
        ),
        "{text:?}"
    );

    let mut rejected = None;
    let mut out = Screen::new(Vec::new(), false);
    let error = language_command_with(&mut out, &mut state, "xx", true, |lang| {
        rejected = Some(lang);
        Ok(())
    })
    .unwrap_err()
    .to_string();
    assert_eq!(error, "unknown language: xx");
    assert_eq!(rejected, None, "an invalid code commits nothing");

    let blocker = root.join("blocker");
    std::fs::write(&blocker, b"x").unwrap();
    let invalid_path = blocker.join("language");
    let mut out = Screen::new(Vec::new(), false);
    language_command_with(&mut out, &mut state, "en", true, |lang| {
        crate::platform::atomic_config(&invalid_path, format!("{}\n", lang.code()).as_bytes())
    })
    .unwrap();
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        text.contains("UI language switched to: en"),
        "{text:?}"
    );
    assert!(text.contains("failed to save the language:"), "{text:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn language_command_confirms_in_the_previous_language_and_asks_for_a_restart() {
    let root = std::env::temp_dir().join(format!("lyon-terminal-lang-prev-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("language");
    let mut state = State::default();

    // en -> zh-CN: the commit flips the interface to zh-CN and saves it, yet the
    // notice is English, the language the user was reading, and asks for a restart.
    let mut committed = None;
    let mut out = Screen::new(Vec::new(), false);
    let mut reading = Some(crate::i18n::scoped(crate::i18n::Lang::En));
    let mut switched = None;
    language_command_with(&mut out, &mut state, "zh-CN", true, |lang| {
        committed = Some(lang);
        // What the real commit does: the interface flips before the closure returns,
        // so the notice can only be English if the language was captured before it.
        drop(reading.take());
        switched = Some(crate::i18n::scoped(lang));
        crate::platform::atomic_config(&file, format!("{}\n", lang.code()).as_bytes())
    })
    .unwrap();
    assert_eq!(committed, Some(crate::i18n::Lang::ZhCn));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "zh-CN\n");
    assert_eq!(crate::i18n::current(), crate::i18n::Lang::ZhCn);
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        text.contains(
            "UI language switched to: zh-CN · 简体中文 (Simplified Chinese). Restart Lyon to apply across the full UI."
        ),
        "{text:?}"
    );
    assert!(!text.contains("已切换界面语言"), "{text:?}");
    drop(switched.take());

    // zh-CN -> ja: the notice is Simplified Chinese, the previous language.
    let mut out = Screen::new(Vec::new(), false);
    let mut reading = Some(crate::i18n::scoped(crate::i18n::Lang::ZhCn));
    language_command_with(&mut out, &mut state, "ja", true, |lang| {
        committed = Some(lang);
        drop(reading.take());
        switched = Some(crate::i18n::scoped(lang));
        crate::platform::atomic_config(&file, format!("{}\n", lang.code()).as_bytes())
    })
    .unwrap();
    assert_eq!(committed, Some(crate::i18n::Lang::Ja));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "ja\n");
    assert_eq!(crate::i18n::current(), crate::i18n::Lang::Ja);
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        text.contains("已切换界面语言：ja · 日本語 (Japanese)。重启 Lyon 后全部界面生效。"),
        "{text:?}"
    );
    assert!(!text.contains("インターフェース言語"), "{text:?}");
    drop(switched.take());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn language_picker_enter_returns_the_language_command() {
    let mut state = State {
        picker: Some(Picker::languages(crate::i18n::Lang::ZhCn)),
        ..State::default()
    };
    state.insert("en");
    assert!(matches!(
        key(&mut state, KeyCode::Enter),
        Action::Preview(text) if text == "/language en"
    ));
}

#[test]
fn core_ui_surfaces_follow_the_interface_language() {
    let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
    assert_eq!(
        approval_head("read_file", "src/a\nb"),
        "authorization needed: read_file (src/a b)"
    );
    assert_eq!(
        decision_note("read_file", &crate::engine::Decision::Once),
        "allowed once: read_file"
    );
    assert_eq!(
        question_hint(false, 3, false),
        "↑↓ select · Enter confirm · 1-3 shortcut · Esc cancel"
    );
    assert_eq!(
        question_hint(true, 3, false),
        "↑↓ select · Space check · Enter submit · Esc cancel"
    );
    assert_eq!(
        question_hint(false, 3, true),
        "type an answer · Enter submit · Esc back"
    );
    let plain = approval_plain("read_file", "src/a", 80, None, false, SandboxChoice::None);
    assert!(plain[0].starts_with("authorization needed:"));
    assert!(plain.iter().any(|row| row.contains("1. Allow once")));
    let rows = cheat_sheet();
    assert_eq!(
        rows[0],
        crate::i18n::lookup(crate::i18n::Lang::En, "快捷键")
    );
    let picker = Picker::languages(crate::i18n::Lang::En);
    let entries = picker.entries();
    let hint = picker.hint(&entries, 1, 12, 10, 0);
    assert!(hint.starts_with("Language · select the interface language"));
}

#[test]
fn approval_anti_hijack_blocks_bare_letters_and_grace_enter() {
    let mut s = State::default();
    s.insert("pl");
    let (reply, _rx) = tokio::sync::oneshot::channel();
    s.open_approval(crate::engine::Approval {
        rule: None,
        once_only: false, sandbox_choice: SandboxChoice::None,
        name: "write_file".into(),
        summary: "Write plan.md".into(),
        reply: crate::engine::ApprovalReply::new(reply),
    });
    assert_eq!(
        s.approval_selected, 2,
        "interrupted draft defaults highlight to Deny"
    );
    assert!(s.approval_in_grace());
    for code in [
        KeyCode::Char('a'),
        KeyCode::Char('y'),
        KeyCode::Char('1'),
        KeyCode::Enter,
    ] {
        assert!(
            matches!(key(&mut s, code), Action::None),
            "{code:?} ignored during grace period"
        );
    }
    assert_eq!(s.approval_selected, 2, "'a' moves nothing during the grace period");
    for code in [KeyCode::Char('n'), KeyCode::Char('3'), KeyCode::Esc] {
        assert!(
            matches!(key(&mut s, code), Action::Approve(crate::engine::Decision::Deny)),
            "{code:?} denies during the grace period"
        );
    }
    key(&mut s, KeyCode::Down);
    assert_eq!(s.approval_selected, 0);
    assert!(!s.approval_in_grace());
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Approve(crate::engine::Decision::Once)
    ));

    let mut s = State::default();
    s.insert("pl");
    s.open_approval(pending(SandboxChoice::None));
    assert_eq!(s.approval_selected, 2);
    s.approval_opened_at = Some(
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap(),
    );
    assert!(!s.approval_in_grace());
    assert!(matches!(
        key(&mut s, KeyCode::Char('y')),
        Action::Approve(crate::engine::Decision::Once)
    ));
    assert!(matches!(
        key(&mut s, KeyCode::Char('n')),
        Action::Approve(crate::engine::Decision::Deny)
    ));
    assert!(matches!(key(&mut s, KeyCode::Char('a')), Action::None));
    assert_eq!(s.approval_selected, 1, "'a' highlights session-allow");
    assert_eq!(s.draft, "pl", "nothing typed or deleted reaches the draft");
    assert!(matches!(
        key(&mut s, KeyCode::Enter),
        Action::Approve(crate::engine::Decision::Session)
    ));
}

#[test]
fn bound_schedule_follows_first_message_before_next_key() -> Result<()> {
    let root = scratch("schedule-first");
    let (rt, mut chat) =
        crate::commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
    let mut sched = BoundSchedule::new();
    let before = ScheduleScope::of(&chat);
    assert!(before.session_id.is_none());
    sched.run(rt.handle(), "60 later", before.clone());
    sched.run(rt.handle(), "60 waiting", before.clone());
    sched.run(rt.handle(), "60 due", before.clone());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    sched.inner.fired = rx;
    tx.send(2)?;
    sched.harvest_fired(&before);
    tx.send(3)?;

    get_or_create_session(&mut chat, &mut sched, "first")?;
    let current = ScheduleScope::of(&chat);
    sched.harvest_fired(&current);
    assert_eq!(sched.cancel_except(Some(&current)), 0);
    assert_eq!(sched.pop_matching(&current), Some((2, "waiting".into())));
    assert_eq!(sched.pop_matching(&current), Some((3, "due".into())));
    assert!(sched.pop_matching(&current).is_none());
    assert_eq!(sched.scopes.get(&1), Some(&current));
    drop((sched, chat, rt));
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn bound_schedule_does_not_follow_explicit_switch_from_anonymous() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let anonymous = ScheduleScope { session_id: None, workspace_root: "a".into() };
    for next in [
        Some(ScheduleScope { session_id: Some("other".into()), workspace_root: "a".into() }),
        Some(ScheduleScope { session_id: None, workspace_root: "b".into() }),
        None, // `/cd .` resets the workspace even if the path is unchanged.
    ] {
        let mut sched = BoundSchedule::new();
        sched.run(rt.handle(), "60 later", anonymous.clone());
        sched.pending.push((2, "waiting".into(), anonymous.clone()));
        assert_eq!(sched.cancel_except(next.as_ref()), 2);
        assert!(sched.next_deadline().is_none());
        assert!(!sched.has_pending());
    }
}

#[test]
fn bound_schedule_cancels_tasks_when_session_or_workspace_changes() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut sched = BoundSchedule::new();
    let scope_a = ScheduleScope {
        session_id: Some("session-a".into()),
        workspace_root: std::path::PathBuf::from("/tmp/ws-a"),
    };
    let scope_b = ScheduleScope {
        session_id: Some("session-b".into()),
        workspace_root: std::path::PathBuf::from("/tmp/ws-a"),
    };
    let scope_cd = ScheduleScope {
        session_id: Some("session-a".into()),
        workspace_root: std::path::PathBuf::from("/tmp/ws-b"),
    };

    let out = sched.run(rt.handle(), "60 from-A", scope_a.clone());
    assert!(out.contains("#1"), "{out}");
    assert_eq!(sched.cancel_except(Some(&scope_b)), 1);
    assert_eq!(sched.cancel_except(Some(&scope_b)), 0);

    // Also test an already-fired pending prompt is dropped on /cd.
    sched.pending.push((99, "stale".into(), scope_a));
    assert_eq!(sched.cancel_except(Some(&scope_cd)), 1);
    assert!(sched.pop_matching(&scope_cd).is_none());
}

#[test]
fn bound_schedule_cancel_covers_armed_and_harvested_prompts_after_real_deadline() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let scope = ScheduleScope { session_id: Some("deadline".into()), workspace_root: "/tmp/ws".into() };
    let mut sched = BoundSchedule::new();
    let fired = sched.run(rt.handle(), "1 due", scope.clone());
    assert!(fired.contains("#1"), "{fired}");
    let cancelled = sched.run(rt.handle(), "1 dropped", scope.clone());
    assert!(cancelled.contains("#2"), "{cancelled}");
    let armed_cancel = sched.run(rt.handle(), "cancel 2", scope.clone());
    assert_eq!(armed_cancel, crate::commands::cancelled_text(2));
    assert!(sched.next_deadline().is_some());
    // The dropped timer's deadline is crossed; it must never fire or become pending.
    rt.block_on(async { tokio::time::sleep(std::time::Duration::from_millis(1200)).await; });
    sched.harvest_fired(&scope);
    assert_eq!(sched.pop_matching(&scope), Some((1, "due".into())));
    assert!(sched.pop_matching(&scope).is_none(), "cancelled stale timer must not fire");
    assert!(sched.inner.fired.try_recv().is_err());
    assert!(sched.next_deadline().is_none());
    // Now arm another and cancel it after its prompt was harvested (timer gone, prompt pending).
    sched.run(rt.handle(), "1 second", scope.clone());
    rt.block_on(async { tokio::time::sleep(std::time::Duration::from_millis(1200)).await; });
    sched.harvest_fired(&scope);
    assert_eq!(sched.pending.len(), 1);
    let pending_cancel = sched.run(rt.handle(), "cancel 3", scope.clone());
    assert_eq!(pending_cancel, crate::commands::cancelled_text(3));
    assert!(!sched.has_pending());
    assert!(sched.next_deadline().is_none());
    let missing = sched.run(rt.handle(), "cancel 3", scope);
    assert!(missing.contains("没有定时任务"), "{missing}");
}

#[test]
fn clear_question_resets_hidden_custom_input_so_paste_reaches_draft() {
    let (mut s, _rx) = question(false, &OPTIONS);
    // Select custom row and open custom input.
    s.question_selected = OPTIONS.len();
    key(&mut s, KeyCode::Enter);
    assert_eq!(s.question_input.as_deref(), Some(""));
    s.insert("abc");
    assert_eq!(s.question_input.as_deref(), Some("abc"));

    // Simulate Ctrl+C cancelling the running job and closing the question.
    s.clear_question();
    assert!(s.question.is_none());
    assert!(s.question_input.is_none());

    s.insert("new");
    s.insert("PASTE");
    assert_eq!(s.draft, "newPASTE");
}

#[test]
fn manual_update_check_polls_asynchronously_without_blocking() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let mut update = StartupUpdate::ManualChecking(
        rt.spawn(async move { Ok(rx.await.unwrap_or_default()) }),
    );
    assert!(update.poll(rt.handle()).is_none());
    tx.send("当前已是最新版本".into()).unwrap();
    rt.block_on(tokio::task::yield_now());
    let result = update.poll(rt.handle()).unwrap().unwrap();
    assert_eq!(result, "当前已是最新版本");
    assert!(matches!(update, StartupUpdate::Done));
}

#[test]
fn extension_panel_aliases_confirm_without_running_fuzzy_actions() {
    let mut s = State::default();
    s.insert("/plub");
    assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Local("/plugins"))));
    assert!(s.draft.is_empty());
    let mut s = State::default();
    s.insert("/plub");
    assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
    assert_eq!(s.draft.trim(), "/plugins");
    let mut s = State::default();
    s.insert("/clea");
    assert!(!matches!(key(&mut s, KeyCode::Enter), Action::Run(_)));
}

#[test]
fn round46_permissions_arguments_do_not_autocomplete() {
    for arg in ["/permissions mode", "/permissions mode auto", "/permissions mode bad"] {
        let mut state = State::default();
        state.insert(arg);
        match key(&mut state, KeyCode::Enter) {
            Action::Preview(text) => assert_eq!(text, arg),
            _ => panic!("command altered before dispatch: {arg}"),
        }
    }
}

#[test]
fn diagnostic_shortcuts_are_searchable_and_complete_to_runnable_commands() {
    for (query, command) in [("/vrbs", "/verbose"), ("/mcp doc", "/mcp doctor"),
                             ("/autosafe", "/permissions mode autosafe")] {
        let mut s = State::default();
        s.insert(query);
        let position = s.entries().iter().position(|(name, _)| name == command).unwrap();
        s.complete_slash(position, false);
        assert_eq!(s.draft, command);
        assert!(matches!(s.resolve(command), Resolved::Builtin(..)));
        match key(&mut s, KeyCode::Enter) {
            Action::Run(Command::Local("/verbose")) => assert_eq!(command, "/verbose"),
            Action::Preview(text) => assert_eq!(text, command),
            _ => panic!("not executable: {command}"),
        }
    }
}

#[test]
fn slash_fuzzy_matching_tab_space_and_hidden_menu_arrows() {
    let mut s = State::default();
    s.insert("/mdl");
    let names: Vec<String> = s.entries().into_iter().map(|(name, _)| name).collect();
    assert!(
        names.iter().any(|name| name == "/models"),
        "subsequence /mdl must match /models: {names:?}"
    );

    let mut s = State::default();
    s.insert("/ren");
    key(&mut s, KeyCode::Tab);
    assert_eq!(s.draft, "/rename ");
    s.insert("ABC");
    assert_eq!(s.draft, "/rename ABC");

    // No-arg command: Tab hides the menu, and Down does not reopen it.
    let mut s = State::default();
    s.insert("/exi");
    key(&mut s, KeyCode::Tab);
    assert_eq!(s.draft, "/exit");
    assert_eq!(s.shown(), None);
    key(&mut s, KeyCode::Down);
    assert_eq!(
        s.shown(),
        None,
        "arrow key must not reopen a hidden slash menu"
    );
}

#[test]
fn loading_throttle_limits_redraw_frequency() {
    let mut throttle = LoadingThrottle::default();
    let t0 = std::time::Instant::now();
    assert!(throttle.should_redraw(true, t0));
    throttle.mark_drawn(true, t0);
    assert!(!throttle.should_redraw(true, t0 + std::time::Duration::from_millis(8)));
    assert!(!throttle.should_redraw(true, t0 + std::time::Duration::from_millis(50)));
    assert!(throttle.should_redraw(true, t0 + std::time::Duration::from_millis(100)));
    assert!(!throttle.should_redraw(false, t0 + std::time::Duration::from_millis(100)));
}

#[test]
fn sanitize_paste_preserves_tab_normalizes_cr_and_strips_ansi() {
    let raw = "a\tb\rc\r\nd\x1b[31mred\x1b[0m\x1b]0;title\x07";
    assert_eq!(sanitize_paste(raw, true), "a\tb\nc\ndred");
    assert_eq!(sanitize_paste(raw, false), "abcdred");

    struct UnsupportedWriter;
    impl Write for UnsupportedWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    assert!(!try_enable_bracketed_paste(&mut UnsupportedWriter).unwrap());
}

#[test]
fn question_custom_input_stays_visible_in_narrow_window_and_inline_bounds_height() {
    let (mut state, _rx) = question(false, &OPTIONS);
    state.question_input = Some("abc".into());
    let view = question_view(&mut state, 22).unwrap();
    assert!(view.pinned_status);
    let items = state.question_rows();

    let mut alt = Screen::new(Vec::new(), true);
    list_rows(&mut alt, &view, &items, true, Theme::Default, 12, 22).unwrap();
    let alt_text = String::from_utf8(alt.writer).unwrap();
    assert!(
        alt_text.contains("> abc"),
        "custom answer must stay visible in narrow Alternate window: {alt_text:?}"
    );

    let mut inline = Screen::new(Vec::new(), true);
    inline.inline = true;
    list_inline(&mut inline, &view, &items, true, Theme::Default, 12, 22).unwrap();
    let inline_text = String::from_utf8(inline.writer).unwrap();
    assert!(
        inline_text.contains("> abc"),
        "custom answer must stay visible in narrow Inline window: {inline_text:?}"
    );

    // Inline mode bounds list height on short terminals.
    let many: Vec<&str> = vec!["1", "2", "3", "4", "5", "6", "7", "8", "9"];
    let (mut short_state, _rx2) = question(false, &many);
    short_state.question_selected = 7;
    let short_view = question_view(&mut short_state, 60).unwrap();
    let short_items = short_state.question_rows();
    let mut short_inline = Screen::new(Vec::new(), true);
    short_inline.inline = true;
    list_inline(
        &mut short_inline,
        &short_view,
        &short_items,
        true,
        Theme::Default,
        8,
        60,
    )
    .unwrap();
    // On an 8-row terminal, list_height(10, 8) = 3 => header + 2 visible items => inline_up = 2 + 3 = 5.
    assert_eq!(short_inline.inline_up, 5);
    let rendered = String::from_utf8(short_inline.writer).unwrap();
    assert!(
        rendered.contains("[8. 8]"),
        "highlighted row stays visible in bounded Inline window: {rendered:?}"
    );
    assert!(
        !rendered.contains("1. 1"),
        "off-window rows are not rendered in bounded Inline mode: {rendered:?}"
    );
}

#[test]
fn resume_while_busy_cancels_old_turn_clears_queue_and_does_not_leak_events() -> Result<()> {
    let rt = crate::runtime()?;
    let root = std::env::temp_dir().join(format!(
        "lyon-resume-busy-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root)?;
    let store = crate::store::Store::open(&root.join("sessions.db"))?;
    let session_a = rt.block_on(store.create("Session A"))?;
    let session_b = rt.block_on(store.create("Session B"))?;
    let (expected_b, _) = rt.block_on(store.snapshot(&session_b))?;
    rt.block_on(store.save(
        &session_b,
        expected_b,
        &[
            serde_json::json!({"role": "user", "content": "hello from B"}),
            serde_json::json!({"role": "assistant", "content": "reply from B"}),
        ],
    ))?;

    // Bind a local listener that accepts a connection and holds it open so the
    // old turn genuinely stays in-flight until `resume_session` cancels it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            let _ = accepted_tx.send(());
            let _ = stop_rx.recv();
        }
    });

    let settings = crate::Settings {
        overrides: crate::Overrides::default(),
        local: true,
        permissions: crate::permissions::Permissions::default(),
        session_policy: false,
        permission_cli: crate::permissions::Change::default(),
        root: root.clone(),
        tools: Some(crate::tools::Tools::new(&root, false, false)?),
        jobs: 2,
        schedule: crate::scheduler::Policy::fixed(2),
        compact_bytes: 1024,
        agents: 0,
        files: Vec::new(),
        effort: crate::Effort::None,
        execution: crate::Execution::Auto,
        thinking: true,
        model: crate::model::Model::new(&format!("http://{addr}/v1"), None, "fixture")?,
        agent: None,
        hooks: crate::hooks::Hooks::default(),
    };
    let mut chat = crate::Chat {
        preset: None,
        engine: settings.engine(&store)?,
        settings,
        store,
        id: Some(session_a.clone()),
        runtime: rt.handle().clone(),
        envelope: Default::default(),
    };

    let control = chat.engine.clone().cancellable_job();
    let (event_tx, events) = tokio::sync::mpsc::channel(16);
    event_tx
        .try_send(Update::Delta("STALE_OLD_TURN_EVENT".to_owned()))
        .unwrap();
    let (_notice_tx, notices) = tokio::sync::mpsc::channel(8);
    let (_approval_tx, approvals) = tokio::sync::mpsc::channel(8);
    let (_question_tx, questions) = tokio::sync::mpsc::channel(8);
    let cancelled_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag_task = std::sync::Arc::clone(&cancelled_flag);
    let task = rt.spawn({
        let engine = control.clone();
        let sid = session_a.clone();
        async move {
            let res = engine.turn(&sid, "slow task", event_tx).await;
            flag_task.store(true, std::sync::atomic::Ordering::SeqCst);
            res.map_err(|e| e.to_string())
        }
    });
    accepted_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("old turn should connect and stay in-flight");
    assert!(!task.is_finished(), "old turn must still be running before /resume");

    let mut running = Some(Running {
        turn_id: next_turn_id(),
        task,
        events,
        job: control,
        notices,
        approvals,
        questions,
        started: std::time::Instant::now(),
        status: "思考中".to_owned(),
            envelope: Default::default(),
            task_id: String::new(),
            gate: crate::progress::StatusGate::new(std::time::Duration::from_secs(60)),
        });
    let mut queue = std::collections::VecDeque::from([Job::Turn {
        id: session_a.clone(),
        prompt: "queued for A".to_owned(),
    }]);
    let mut reply = Reply::default();
    let mut state = State {
        status: "思考中".to_owned(),
        ..State::default()
    };
    let mut peer = SessionPeer::None;
    let mut out = Screen::new(Vec::new(), false);

    let mut background_runs = std::collections::HashMap::new();
    // Invalid session ID while busy must fail WITHOUT cancelling or parking the running task.
    let err = resume_session(
        &mut out,
        &mut chat,
        "nonexistent-session-id".to_owned(),
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    );
    assert!(err.is_err());
    assert!(running.is_some());
    assert_eq!(queue.len(), 1);
    assert!(background_runs.is_empty());
    assert_eq!(chat.id.as_deref(), Some(session_a.as_str()));

    // Valid `/resume <session_b>` while busy parks session_a into background_runs WITHOUT
    // cancelling it, clears foreground running/queue, replays B, and leaks zero stale events.
    resume_session(
        &mut out,
        &mut chat,
        session_b.clone(),
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    )?;

    assert_eq!(chat.id.as_deref(), Some(session_b.as_str()));
    assert!(running.is_none());
    assert!(queue.is_empty());
    assert!(state.status.is_empty());
    assert!(!cancelled_flag.load(std::sync::atomic::Ordering::SeqCst));
    assert!(background_runs.contains_key(&session_a));

    // Switching back via `/resume <session_a>` re-attaches the still-running task & queue.
    resume_session(
        &mut out,
        &mut chat,
        session_a.clone(),
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    )?;
    assert_eq!(chat.id.as_deref(), Some(session_a.as_str()));
    assert!(running.is_some());
    assert_eq!(queue.len(), 1);
    assert!(background_runs.is_empty());
    // Switch back to B for the remaining assertions on rendered output, then cancel bg cleanly.
    resume_session(
        &mut out,
        &mut chat,
        session_b.clone(),
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    )?;
    for (_, bg) in background_runs.drain() {
        if let Some(active) = bg.running { let _ = active.job.try_cancel(); }
    }

    let rendered = String::from_utf8(out.writer)?;
    assert!(
        rendered.contains("reply from B"),
        "resumed session history should be replayed: {rendered:?}"
    );
    assert!(
        rendered.contains(&session_b),
        "resumed confirmation should include target session id: {rendered:?}"
    );
    assert!(
        !rendered.contains("STALE_OLD_TURN_EVENT"),
        "stale events from cancelled turn must not leak into resumed session: {rendered:?}"
    );

    let _ = stop_tx.send(());
    let _ = server.join();
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

/// A chat whose current session `a` holds `history`, with a turn in flight on it:
/// the model's connection is accepted and held until `stop` is dropped, so the turn
/// runs for as long as a test needs it to.
struct BusyFixture {
    rt: tokio::runtime::Runtime,
    root: std::path::PathBuf,
    chat: crate::Chat,
    a: String,
    running: Option<Running>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::mpsc::Sender<()>,
    server: std::thread::JoinHandle<()>,
}

impl BusyFixture {
    fn new(history: &[serde_json::Value]) -> Result<Self> {
        let rt = crate::runtime()?;
        let root = std::env::temp_dir().join(format!(
            "lyon-busy-fixture-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root)?;
        let store = crate::store::Store::open(&root.join("sessions.db"))?;
        let a = rt.block_on(store.create("Session A"))?;
        let (expected, _) = rt.block_on(store.snapshot(&a))?;
        rt.block_on(store.save(&a, expected, history))?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let (stop, stop_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                let _ = accepted_tx.send(());
                let _ = stop_rx.recv();
            }
        });
        let settings = crate::Settings {
            overrides: crate::Overrides::default(),
            local: true,
            permissions: crate::permissions::Permissions::default(),
            session_policy: false,
            permission_cli: crate::permissions::Change::default(),
            root: root.clone(),
            tools: Some(crate::tools::Tools::new(&root, false, false)?),
            jobs: 2,
            schedule: crate::scheduler::Policy::fixed(2),
            compact_bytes: 1024,
            agents: 0,
            files: Vec::new(),
            effort: crate::Effort::None,
            execution: crate::Execution::Auto,
            thinking: true,
            model: crate::model::Model::new(&format!("http://{addr}/v1"), None, "fixture")?,
            agent: None,
            hooks: crate::hooks::Hooks::default(),
        };
        let chat = crate::Chat {
            preset: None,
            engine: settings.engine(&store)?,
            settings,
            store,
            id: Some(a.clone()),
            runtime: rt.handle().clone(),
            envelope: Default::default(),
        };
        let control = chat.engine.clone().cancellable_job();
        let (event_tx, events) = tokio::sync::mpsc::channel(16);
        event_tx
            .try_send(Update::Delta("STALE_OLD_TURN_EVENT".to_owned()))
            .unwrap();
        let (_notice_tx, notices) = tokio::sync::mpsc::channel(8);
        let (_approval_tx, approvals) = tokio::sync::mpsc::channel(8);
        let (_question_tx, questions) = tokio::sync::mpsc::channel(8);
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&cancelled);
        let task = rt.spawn({
            let engine = control.clone();
            let sid = a.clone();
            async move {
                let res = engine.turn(&sid, "slow task", event_tx).await;
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                res.map_err(|e| e.to_string())
            }
        });
        accepted_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("the turn should connect and stay in flight");
        let running = Some(Running {
            turn_id: next_turn_id(),
            task,
            events,
            job: control,
            notices,
            approvals,
            questions,
        started: std::time::Instant::now(),
        status: "思考中".to_owned(),
            envelope: Default::default(),
            task_id: String::new(),
            gate: crate::progress::StatusGate::new(std::time::Duration::from_secs(60)),
        });
        Ok(Self {
            rt,
            root,
            chat,
            a,
            running,
            cancelled,
            stop,
            server,
        })
    }

    fn queue(&self) -> std::collections::VecDeque<Job> {
        std::collections::VecDeque::from([Job::Turn {
            id: self.a.clone(),
            prompt: "queued for A".to_owned(),
        }])
    }

    fn finish(mut self) {
        if let Some(running) = self.running.take() {
            let _ = running.job.try_cancel();
            drop(running);
        }
        let _ = self.stop.send(());
        let _ = self.server.join();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn workspace_agent_page_and_parked_runs56() -> Result<()> {
    use crate::agents::{Agent, Origin};
    let mut f = BusyFixture::new(&[])?;
    std::fs::create_dir(f.root.join("other"))?;
    let mut state = State { status: "old page".into(), scroll: Some(10), checklist: "old task".into(), ..Default::default() };
    let mut out = Screen::new(Vec::new(), true);
    out.width = 80;
    out.rows = 28;
    transcript(&mut out, "old text")?;
    let agent = Agent { name: "private".into(), description: String::new(), prompt: "private agent".into(),
        model: None, effort: None, permissions: None, max_tool_calls: None, timeout_secs: None, origin: Origin::Project };
    f.chat.settings.agent = Some(agent.clone());
    f.chat.engine = f.chat.engine.clone().with_agent(Some(agent));
    let mut parked = std::collections::HashMap::new();
    parked.insert(f.a.clone(), BackgroundRun { running: f.running.take(), queue: f.queue(), pending_approval: None,
        pending_question: None, notified_wait: false });
    for name in ["/cd", "/open", "/project", "/projects"] {
        let err = workspace_command(&mut out, &mut state, &mut f.chat, name, "other", false, &parked).unwrap_err();
        assert!(err.to_string().contains("/resume"));
        assert_eq!(parked[&f.a].queue.len(), 1);
        assert!(!parked[&f.a].running.as_ref().unwrap().task.is_finished());
    }
    let mut run = parked.remove(&f.a).unwrap();
    assert!(workspace_command(&mut out, &mut state, &mut f.chat, "/cd", "missing", false, &parked).is_err());
    assert_eq!(state.scroll, Some(10));
    assert!(f.chat.engine.agent().is_some());
    let active = run.running.take().unwrap();
    let _ = active.job.try_cancel();
    drop(active);
    workspace_command(&mut out, &mut state, &mut f.chat, "/cd", "other", false, &parked)?;
    assert!(state.status.is_empty() && state.scroll.is_none() && state.checklist.is_empty());
    assert!(f.chat.id.is_none() && f.chat.settings.agent.is_none() && f.chat.engine.agent().is_none());
    assert_eq!(f.chat.settings.root, f.root.join("other").canonicalize()?);
    f.finish();
    Ok(())
}

#[test]
fn sm10_unowned_queue_blocks_new_before_creation() -> Result<()> {
    let mut f = BusyFixture::new(&[])?;
    f.chat.id = None;
    let mut queue = std::collections::VecDeque::from([Job::SideQuestion { prompt: "pending".into() }]);
    let before = f.rt.block_on(f.chat.store.list())?;
    let error = new_session(
        &mut Screen::new(Vec::new(), false), &mut f.chat, "B", &mut None, &mut queue,
        &mut std::collections::HashMap::new(), &mut Reply::default(), &mut State::default(),
        &mut SessionPeer::None,
    ).unwrap_err();
    assert!(error.to_string().contains("排队任务"));
    assert!(f.chat.id.is_none() && queue.len() == 1);
    assert_eq!(before, f.rt.block_on(f.chat.store.list())?);
    f.finish();
    Ok(())
}

#[test]
fn sm10_parked_queue_survives_success_failure_and_cancellation() -> Result<()> {
    for outcome in ["success", "failure", "cancel"] {
        let mut f = BusyFixture::new(&[])?;
        let mut running = f.running.take();
        let active = running.as_mut().unwrap();
        active.task.abort();
        let _ = f.rt.block_on(&mut active.task);
        active.task = f.rt.spawn(async move {
            match outcome {
                "success" => Ok(()),
                "failure" => Err("failed once".to_owned()),
                _ => std::future::pending().await,
            }
        });
        if outcome == "cancel" { active.task.abort(); }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !active.task.is_finished() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut queue = f.queue();
        queue.push_back(Job::Turn { id: f.a.clone(), prompt: "second".to_owned() });
        let mut parked = std::collections::HashMap::new();
        let mut out = Screen::new(Vec::new(), false);
        let mut reply = Reply::default();
        let mut state = State::default();
        let mut peer = SessionPeer::None;
        for pass in 0..2 {
            new_session(&mut out, &mut f.chat, "B", &mut running, &mut queue,
                &mut parked, &mut reply, &mut state, &mut peer)?;
            assert!(running.is_none() && queue.is_empty());
            assert_eq!(poll_background_runs(&mut out, &f.chat, &mut parked)?, pass == 0);
            assert!(!poll_background_runs(&mut out, &f.chat, &mut parked)?);
            assert!(parked.contains_key(&f.a), "{outcome}, pass {pass}");
            assert!(!String::from_utf8_lossy(&out.writer).contains("已完成（/resume"));
            resume_session(&mut out, &mut f.chat, f.a.clone(), &mut running, &mut queue,
                &mut parked, &mut reply, &mut state, &mut peer)?;
            assert!(running.is_none() && parked.is_empty());
            assert_eq!(queue.len(), 2);
            for (job, expected) in queue.iter().zip(["queued for A", "second"]) {
                assert!(matches!(job, Job::Turn { id, prompt } if id == &f.a && prompt == expected));
            }
            // Switch again before the foreground loop can dequeue anything.
        }
        f.finish();
    }
    Ok(())
}

#[test]
fn r46_new_and_fork_park_a_running_turn_and_reset_the_page() -> Result<()> {
    let mut f = BusyFixture::new(&[
        serde_json::json!({"role": "user", "content": "hello from A"}),
        serde_json::json!({"role": "assistant", "content": "reply from A"}),
    ])?;
    let a = f.a.clone();
    let mut running = f.running.take();
    let mut queue = f.queue();
    let mut background_runs = std::collections::HashMap::new();
    let mut reply = Reply::default();
    let mut state = State {
        status: "思考中".to_owned(),
        scroll: Some(3),
        checklist: "☐ stale task".to_owned(),
        ..State::default()
    };
    let mut peer = SessionPeer::None;
    let mut out = Screen::new(Vec::new(), true);
    out.width = 76;
    out.rows = 39;
    for text in ["STALE ROW 1", "STALE ROW 2"] {
        transcript(&mut out, text)?;
    }
    let short: String = a.chars().take(8).collect();

    // `/new` while busy: the session exists, the turn and its queue are parked
    // under the old one, the page opens on the new session's banner alone, and
    // the notices follow it.
    new_session(
        &mut out,
        &mut f.chat,
        "fresh",
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    )?;
    let fresh = f.chat.id.clone().unwrap();
    assert_ne!(fresh, a);
    assert!(f.rt.block_on(f.chat.store.load(&fresh))?.is_empty());
    assert!(running.is_none() && queue.is_empty());
    assert!(background_runs.contains_key(&a));
    assert!(!f.cancelled.load(std::sync::atomic::Ordering::SeqCst));
    assert!(state.scroll.is_none() && state.status.is_empty() && state.checklist.is_empty());
    assert!(!out.held && out.column == 0);
    let mark = out.banner.as_ref().expect("the new page opens on a banner");
    assert_eq!((mark.start, mark.width), (0, 76));
    assert!(
        !out.lines.iter().any(|row| row.contains("STALE ROW")),
        "{:?}",
        out.lines
    );
    let rendered = String::from_utf8(out.writer.clone())?;
    assert!(rendered.contains("\x1b[2J"), "the alternate screen is cleared: {rendered:?}");
    let margin = format!("\x1b[1;{}r", out.rows - FOOTER);
    assert!(rendered.contains(&margin), "the prompt uses the screen height: {rendered:?}");
    assert!(rendered.contains(&crate::t!("新会话：{}", safe(&fresh))), "{rendered:?}");
    assert!(
        rendered.contains(&format!("原会话 {short} 已转入后台继续执行（输入 /resume {short} 可随时切回）")),
        "{rendered:?}"
    );
    assert!(!rendered.contains("STALE_OLD_TURN_EVENT"), "{rendered:?}");

    // `/fork` of the fresh, idle session replays nothing and parks nothing.
    out.writer.clear();
    fork_session(
        &mut out,
        &mut f.chat,
        "branch of fresh",
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    )?;
    let branch = f.chat.id.clone().unwrap();
    assert_ne!(branch, fresh);
    assert!(f.rt.block_on(f.chat.store.load(&branch))?.is_empty());
    assert_eq!(background_runs.len(), 1, "an idle fork parks nothing");
    let rendered = String::from_utf8(out.writer.clone())?;
    assert!(rendered.contains(&crate::t!("已分叉会话：{}", safe(&branch))), "{rendered:?}");
    assert!(!rendered.contains("转入后台"), "{rendered:?}");

    // Back on A, the parked turn and its queue are re-attached.
    resume_session(
        &mut out,
        &mut f.chat,
        a.clone(),
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    )?;
    assert!(running.is_some() && queue.len() == 1 && background_runs.is_empty());

    #[cfg(unix)]
    {
        let tools = crate::tools::Tools::new(&f.root, true, true)?.with_sandbox(crate::sandbox::SandboxPolicy::Off);
        let status = f.rt.block_on(f.chat.engine.start_fork_fixture(&a, &tools))?;
        assert!(status.contains("running"));
    }
    // `/fork` while busy: the committed snapshot of A is copied, the turn is parked
    // under A while A is still current, and the fork's page replays that snapshot.
    out.writer.clear();
    fork_session(
        &mut out,
        &mut f.chat,
        "",
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    )?;
    let forked = f.chat.id.clone().unwrap();
    assert_ne!(forked, a);
    assert_eq!(f.chat.id.as_deref(), Some(forked.as_str()));
    let copied = f.rt.block_on(f.chat.store.load(&forked))?;
    assert_eq!(copied.len(), 2, "{copied:?}");
    assert_eq!(copied[1]["content"], "reply from A");
    let title = f.rt.block_on(f.chat.store.list())?.into_iter().find(|(id, _)| id == &forked).unwrap().1;
    assert_eq!(title, crate::t!("会话分支"));
    assert!(running.is_none() && queue.is_empty());
    assert!(background_runs.contains_key(&a));
    assert!(!f.cancelled.load(std::sync::atomic::Ordering::SeqCst));
    let mark = out.banner.as_ref().unwrap();
    assert_eq!((mark.start, mark.width), (0, 76));
    let rendered = String::from_utf8(out.writer.clone())?;
    assert!(rendered.contains("reply from A"), "{rendered:?}");
    assert!(rendered.contains(&crate::t!("已分叉会话：{}", safe(&forked))), "{rendered:?}");
    assert!(
        rendered.contains(&format!("原会话 {short} 已转入后台继续执行（输入 /resume {short} 可随时切回）")),
        "{rendered:?}"
    );
    assert!(!rendered.contains("STALE_OLD_TURN_EVENT"), "{rendered:?}");
    assert!(!rendered.contains("STALE ROW"), "{rendered:?}");

    #[cfg(unix)]
    {
        assert!(f.rt.block_on(f.chat.engine.drain_tasks(&forked)).is_empty());
        std::fs::write(f.root.join("resume56"), "go")?;
        let ended = f.rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), f.chat.engine.drain_tasks(&a)).await
        })?;
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0]["exit_code"], 0);
        assert_eq!(std::fs::read_to_string(f.root.join("proof56"))?, "once\n");
    }
    // Without a current session there is nothing to fork, and nothing changes.
    f.chat.id = None;
    let error = fork_session(
        &mut out,
        &mut f.chat,
        "",
        &mut running,
        &mut queue,
        &mut background_runs,
        &mut reply,
        &mut state,
        &mut peer,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), crate::t!("尚无当前会话"));
    assert!(f.chat.id.is_none() && background_runs.contains_key(&a));

    f.running = running;
    f.finish();
    Ok(())
}

#[test]
fn inline_rows_restore_wrap_and_never_pad_status() {
    assert_eq!(inline_hint_text("● demo   ", "就绪 ", 238), "● demo  ·  就绪");
    for width in 0..80 {
        let line = inline_hint_text("● 中文 · 👩‍💻 ›   ", "就绪", width);
        assert!(line.width_cjk() <= width && !line.ends_with(' '));
    }
    let mut out = Screen::new(Vec::new(), true);
    out.inline = true;
    let mut state = State { checklist: "[2/2] ✓".into(), ..State::default() };
    for (keys, count) in [("", 3), ("👩‍💻", 1)] {
        state.insert(keys);
        draw_input_at(&mut out, &mut state, 240, 30).unwrap();
        let frame = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
        assert_eq!(frame.matches("\r\x1b[?7l").count(), count);
        assert_eq!(frame.matches("\x1b[?7h").count(), count);
        for row in frame.split("\x1b[?7l").skip(1) {
            let (body, end) = row.split_once("\x1b[?7h").unwrap();
            assert!(!body.contains(['\r', '\n']));
            assert!(end.starts_with("\r\n") || end.starts_with("\x1b[K"));
        }
    }
    assert_eq!(out.inline_cursor_col, 4);
}

#[test]
fn inline_resize_flushes_once_and_bounds_move_on_height_loss() {
    for (clipped, rows, up) in [(true, 12, 1), (false, 12, 3), (false, 2, 1), (false, 1, 0)] {
        let mut out = Screen::new(io::BufWriter::new(Vec::new()), true);
        out.inline = true;
        out.clips_inline_rows = clipped;
        let mut state = State::default();
        state.insert(&"x".repeat(115));
        draw_input_at(&mut out, &mut state, 240, 30).unwrap();
        out.writer.get_mut().clear();
        resized(&mut out, &mut state, 50, rows, true).unwrap();
        let frame = std::str::from_utf8(out.writer.get_ref()).unwrap();
        let movement = if up == 0 { String::new() } else { format!("\x1b[{up}A") };
        assert_eq!(frame, format!("\x1b[?2026h\x1b[?25l{movement}\x1b[1G\x1b[J\x1b[?2026l"));
        assert!(!out.inline_drawn);
        out.writer.get_mut().clear();
        resized(&mut out, &mut state, 220, 20, true).unwrap();
        out.flush().unwrap();
        assert!(out.writer.get_ref().is_empty());
    }
}

#[test]
fn inline_resize_clears_every_reflowed_row_at_the_bottom() {
    for widths in [&[200, 80, 50][..], &[200, 160, 120, 80, 200, 50]] {
        let mut out = Screen::new(Vec::new(), true);
        out.inline = true;
        out.inline_row = 21;
        let mut state = State { status: "s".repeat(165), ..State::default() };
        for pair in widths.windows(2) {
            let (old, new) = (pair[0], pair[1]);
            draw_input_at(&mut out, &mut state, old, 24).unwrap();
            let divider = inline_rule_width(usize::from(old - 2));
            assert_eq!(out.inline_row_widths, [divider, 2, usize::from(old - 2).min(165)]);
            let frame = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
            assert_eq!(frame.matches('─').count(), divider);
            let up = divider.div_ceil(usize::from(new));
            resized(&mut out, &mut state, new, 24, true).unwrap();
            let erase = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
            // From the prompt, this reaches the first physical rule row, not
            // the transcript above or the wrapped status below the cursor.
            assert!(erase.ends_with(&format!("\x1b[{up}A\x1b[1G\x1b[J\x1b[?2026l")), "{pair:?} {erase:?}");
            assert!(out.inline_row_widths.is_empty() && !out.inline_drawn);
            out.inline_row = 21;
        }
    }
}

#[test]
fn clipped_initial_page_reframes_only_the_owned_banner() {
    let mut out = Screen::new(Vec::new(), true);
    out.inline = true;
    out.clips_initial_page = true;
    out.width = 200;
    out.rows = 24;
    let mut state = State::default();
    brand(&mut out, &state, None).unwrap();
    for cols in [80, 50, 120] {
        let old = out.width as u16;
        draw_input_at(&mut out, &mut state, old, 24).unwrap();
        let up = out.lines.len() + out.inline_up as usize;
        out.writer.clear();
        resized(&mut out, &mut state, cols, 24, true).unwrap();
        let frame = String::from_utf8(out.writer.clone()).unwrap();
        assert!(frame.contains(&format!("\x1b[{up}A\x1b[1G\x1b[J")));
        assert_eq!(frame.matches('╯').count(), 1);
        assert_eq!(out.banner.as_ref().unwrap().width, cols as usize);
    }
}

#[test]
fn inline_resize_counts_only_the_prompt_prefix_and_an_exact_divider() {
    let mut out = Screen::new(Vec::new(), true);
    out.inline = true;
    let mut state = State { checklist: "短".repeat(12), ..State::default() };
    state.insert(&"x".repeat(115));
    draw_input_at(&mut out, &mut state, 200, 24).unwrap();
    assert_eq!(&out.inline_row_widths[..2], &[24, 117]);
    out.writer.clear();
    out.restore_at(50, 24).unwrap();
    assert!(out.writer.ends_with(b"\x1b[3A\x1b[1G\x1b[J"));
}

#[test]
fn tab_and_grapheme_width_match_between_layout_and_hit_testing() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 8;
    out.rows = 12;
    out.held = true;
    out.lines.push_back("a\tb\n".to_owned());
    out.row_cache.push_back(Default::default());
    assert_eq!(out.row_count(0), 2, "tab reaches the 8-column stop and wraps b");
    let start = screen_pos_to_anchor(&out, 0, 0, 0).unwrap();
    let end = screen_pos_to_anchor(&out, 0, 1, 1).unwrap();
    assert_eq!(start, TextAnchor { line_abs: 0, byte: 0 });
    assert_eq!(end, TextAnchor { line_abs: 0, byte: 3 });
    let forward = extract_selection_text(&out, Selection { start, end, dragging: false });
    let reverse = extract_selection_text(&out, Selection { start: end, end: start, dragging: false });
    assert_eq!(forward, "a\tb");
    assert_eq!(reverse, forward, "reverse drag lost tab-spanning selection");

    let mut wide = Screen::new(Vec::new(), true);
    wide.width = 3;
    wide.rows = 12;
    wide.held = true;
    let cluster = "e\u{301}\u{200d}👩\u{200d}💻";
    let line = format!("{cluster}x\n");
    wide.lines.push_back(line.clone());
    wide.row_cache.push_back(Default::default());
    assert_eq!(wide.row_count(0), 2, "wide cluster wraps trailing x");
    let pos = screen_pos_to_anchor(&wide, 0, 0, 1).unwrap();
    assert_eq!(pos.byte, cluster.len(), "hit-test must not split the ZWJ cluster");
}

#[test]
fn resize_preserves_logical_selection_and_redraws_highlight() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 40;
    out.rows = 8;
    out.held = true;
    for i in 0..8 {
        let line = if i == 2 { "alpha beta gamma delta\n".to_owned() } else { format!("row{i}\n") };
        out.lines.push_back(line);
        out.row_cache.push_back(Default::default());
    }
    let mut state = State { scrollable: true, ..State::default() };
    state.scroll = Some(2);
    state.scroll_anchor = Some(TextAnchor { line_abs: 2, byte: 0 });
    let start = screen_pos_to_anchor(&out, 2, 0, 0).unwrap();
    let end = screen_pos_to_anchor(&out, 2, 10, 0).unwrap();
    let sel = Selection { start, end, dragging: false };
    state.selection = Some(sel);
    assert_eq!(extract_selection_text(&out, sel), "alpha beta");
    out.writer.clear();
    resized(&mut out, &mut state, 20, 8, true).unwrap();
    assert_eq!(state.selection, Some(sel), "resize dropped or shifted the selection");
    assert_eq!(state.scroll, Some(2));
    assert_eq!(state.scroll_anchor, Some(TextAnchor { line_abs: 2, byte: 0 }));
    assert_eq!(extract_selection_text(&out, sel), "alpha beta");
    let frame = String::from_utf8(out.writer.clone()).unwrap();
    assert!(frame.contains("\x1b[7malpha beta\x1b[27m"), "resize redraw lost selection highlight: {frame:?}");
}

#[test]
fn resize_widening_preserves_selection_when_viewport_reaches_bottom() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 20;
    out.rows = 8;
    out.held = true;
    for i in 0..8 {
        let line = if i == 3 {
            format!("{}\n", "wide words ".repeat(6))
        } else {
            format!("row{i} alpha beta\n")
        };
        out.lines.push_back(line);
        out.row_cache.push_back(Default::default());
    }
    let mut state = State { scrollable: true, ..State::default() };
    state.scroll = Some(4);
    state.scroll_anchor = Some(TextAnchor { line_abs: 4, byte: 0 });
    let start = TextAnchor { line_abs: 4, byte: 0 };
    let end = TextAnchor { line_abs: 4, byte: 4 };
    let sel = Selection { start, end, dragging: false };
    state.selection = Some(sel);
    out.writer.clear();
    resized(&mut out, &mut state, 100, 8, true).unwrap();
    assert_eq!(state.scroll, None, "widening should settle the anchored viewport at the bottom");
    assert_eq!(state.selection, Some(sel), "widening dropped a valid selection at the bottom");
    let frame = String::from_utf8(out.writer.clone()).unwrap();
    assert!(frame.contains("\x1b[7m"), "bottom selection lost highlight: {frame:?}");
    assert_eq!(extract_selection_text(&out, sel), "row4");
}

#[test]
fn resize_height_growth_preserves_selection_when_viewport_reaches_bottom() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 40;
    out.rows = 8;
    out.held = true;
    for i in 0..8 {
        out.lines.push_back(format!("row{i} alpha beta\n"));
        out.row_cache.push_back(Default::default());
    }
    let mut state = State { scrollable: true, ..State::default() };
    state.scroll = Some(3);
    state.scroll_anchor = Some(TextAnchor { line_abs: 3, byte: 0 });
    let start = TextAnchor { line_abs: 3, byte: 0 };
    let end = TextAnchor { line_abs: 3, byte: 7 };
    let sel = Selection { start, end, dragging: false };
    state.selection = Some(sel);
    out.writer.clear();
    resized(&mut out, &mut state, 40, 9, true).unwrap();
    assert_eq!(state.scroll, None, "viewport should settle at the bottom");
    assert_eq!(state.selection, Some(sel), "height growth dropped a valid selection at the bottom");
    let frame = String::from_utf8(out.writer.clone()).unwrap();
    assert!(frame.contains("\x1b[7m"), "bottom selection lost highlight: {frame:?}");
    assert_eq!(extract_selection_text(&out, sel), "row3 al");
}

#[test]
fn resize_rebases_scroll_anchor_and_selection_after_banner_reflow() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 40;
    out.rows = 36;
    out.held = true;
    let wide = crate::render::banner(40, false, true, true, "/tmp/lyon", "gpt", "ask");
    let narrow = crate::render::banner(12, false, true, true, "/tmp/lyon", "gpt", "ask");
    let old_n = wide.split_inclusive('\n').count();
    let new_n = narrow.split_inclusive('\n').count();
    assert_ne!(old_n, new_n, "banner did not change height");
    out.append(&wide).unwrap();
    for i in 0..60 {
        out.append(&format!("row{i}\n")).unwrap();
    }
    out.banner = Some(BannerMark {
        start: 0, lines: old_n, width: 40, sigil: false, compact: true,
        path: "/tmp/lyon".into(), model: "gpt".into(), mode: "ask".into(),
    });
    let mut state = State { scrollable: true, ..State::default() };
    state.scroll = Some(old_n + 2);
    state.scroll_anchor = Some(TextAnchor { line_abs: old_n + 2, byte: 0 });
    state.selection = Some(Selection {
        start: TextAnchor { line_abs: old_n + 4, byte: 0 },
        end: TextAnchor { line_abs: old_n + 4, byte: 3 },
        dragging: false,
    });
    resized(&mut out, &mut state, 12, 36, true).unwrap();
    assert_eq!(out.banner.as_ref().map(|m| m.lines), Some(new_n));
    assert_eq!(state.selection.unwrap().start.line_abs, new_n + 4, "selection not rebased past reflowed banner");
    let top = state.scroll.expect("resize should stay in review mode");
    let anchor = state.scroll_anchor.expect("viewport anchor");
    assert_eq!(anchor_to_row(&out, anchor), Some(top), "viewport top anchor drifted");
}

#[test]
fn resize_alternate_replays_once_and_dividers_stay_off_the_margin() {
    let mut out = Screen::new(Vec::new(), true);
    let mut state = State::default();
    out.append("history\n").unwrap();
    for cols in [200, 80, 50, 200, 160, 120, 80, 2, 1] {
        out.writer.clear();
        resized(&mut out, &mut state, cols, 24, true).unwrap();
        draw_input_at(&mut out, &mut state, cols, 24).unwrap();
        let frame = String::from_utf8(out.writer.clone()).unwrap();
        let (_, page) = frame.split_once("\x1b[1;1H\x1b[J").unwrap();
        assert_eq!(page.matches('─').count(), usize::from(cols - 1));
        assert!(page.contains(&"─".repeat(usize::from(cols - 1))));
        assert_eq!(out.lines.len(), 1);
    }
}

#[test]
fn inline_list_books_the_rule_and_both_hint_rows_before_shrink() {
    let (mut state, _answer) = question(false, &OPTIONS);
    let mut out = Screen::new(Vec::new(), true);
    out.inline = true;
    draw_input_at(&mut out, &mut state, 100, 24).unwrap();
    let widths = &out.inline_row_widths;
    assert!(widths.iter().all(|&w| w < 100));
    assert_eq!(widths[widths.len() - 3], inline_rule_width(98));
    let up: usize = widths.iter().map(|n| n.div_ceil(32).max(1)).sum::<usize>() - 1;
    out.restore_at(32, 24).unwrap();
    assert!(out.writer.ends_with(format!("\x1b[{up}A\x1b[1G\x1b[J").as_bytes()));
}

#[test]
fn r46_banner_reflows_in_place_when_the_grid_changes() {
    let state = State::default();
    let mut out = Screen::new(Vec::new(), true);
    out.width = 76;
    brand(&mut out, &state, None).unwrap();
    {
        let mark = out.banner.as_ref().unwrap();
        assert_eq!((mark.start, mark.lines, mark.width), (0, 10, 76));
    }
    for text in ["L01", "L02"] {
        transcript(&mut out, text).unwrap();
    }
    assert_eq!(out.lines.len(), 12);
    assert!(!grid_changed(&out, u16::try_from(out.width).unwrap(), out.rows));
    assert!(grid_changed(&out, 160, out.rows), "a wider grid");
    assert!(grid_changed(&out, u16::try_from(out.width).unwrap(), 50), "a taller grid");
    assert!(grid_changed(&out, 0, 0), "a zero grid counts as one by one");

    // A wider grid draws the frame again in place; the rows after it keep theirs.
    out.reflow_banner(160);
    let mark = out.banner.as_ref().unwrap();
    assert_eq!((mark.start, mark.lines, mark.width), (0, 10, 160));
    assert_eq!(out.lines.len(), 12);
    let fresh = crate::render::banner(160, false, false, true, &mark.path, &mark.model, &mark.mode);
    for (row, expected) in out.lines.iter().zip(fresh.split_inclusive('\n')) {
        assert_eq!(row, expected);
        assert_eq!(line_rows(row, 160).0, 1, "{row:?}");
    }
    assert_eq!(out.lines.back().map(String::as_str), Some("L02\n"));
    // The same width again leaves everything as it is.
    let before = out.lines.iter().cloned().collect::<Vec<_>>();
    out.reflow_banner(160);
    assert_eq!(out.lines.iter().cloned().collect::<Vec<_>>(), before);
    // A narrower grid draws the frame narrower as well.
    out.reflow_banner(80);
    let mark = out.banner.as_ref().unwrap();
    assert_eq!(mark.width, 80);
    let fresh = crate::render::banner(80, false, false, true, &mark.path, &mark.model, &mark.mode);
    for (row, expected) in out.lines.iter().zip(fresh.split_inclusive('\n')) {
        assert_eq!(row, expected);
        assert_eq!(line_rows(row, 80).0, 1, "{row:?}");
    }
    assert_eq!(out.lines.len(), 12);

    // A banner the deque has evicted is not resurrected: the mark goes with it.
    out.forget();
    assert!(out.banner.is_none() && out.lines.is_empty() && out.base == 0);
    brand(&mut out, &state, None).unwrap();
    for index in 0..TRANSCRIPT_MAX_LINES + 8 {
        out.append(&format!("{index}\n")).unwrap();
    }
    assert!(out.banner.is_some(), "the mark waits for the reflow");
    out.reflow_banner(120);
    assert!(out.banner.is_none());
    assert_eq!(out.lines.len(), TRANSCRIPT_MAX_LINES);
    assert_eq!(out.lines.front().map(String::as_str), Some("8\n"));

    // A banner appended mid-row (not at a row start) has no mark to reflow.
    let mut plain = Screen::new(Vec::new(), true);
    plain.width = 76;
    plain.append("tail without newline").unwrap();
    brand(&mut plain, &state, None).unwrap();
    assert!(plain.banner.is_none());
    // A plain screen keeps no transcript to reflow.
    let mut colorless = Screen::new(Vec::new(), false);
    colorless.width = 76;
    brand(&mut colorless, &state, None).unwrap();
    assert!(colorless.banner.is_none() && colorless.lines.is_empty());
    assert!(String::from_utf8(colorless.writer).unwrap().lines().count() >= 9);
}

// crossterm writes these commands to the writer only where ANSI is supported;
// on Windows mouse capture always goes through the console API, so this ANSI
// byte check is Unix-only while the transition state is covered cross-platform
// by `mouse_capture_tests`.
#[cfg(unix)]
#[test]
fn disable_mouse_capture_is_noop_until_enabled() {
    use std::sync::atomic::Ordering;
    MOUSE_CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
    let mut buf = Vec::new();
    disable_mouse_capture(&mut buf).unwrap();
    assert!(buf.is_empty(), "must not issue DisableMouseCapture before EnableMouseCapture");
    queue_disable_mouse_capture(&mut buf).unwrap();
    assert!(buf.is_empty());

    enable_mouse_capture(&mut buf).unwrap();
    assert!(MOUSE_CAPTURE_ACTIVE.load(Ordering::Relaxed));
    let enabled = String::from_utf8(std::mem::take(&mut buf)).unwrap();
    assert!(enabled.contains("\x1b[?1000h"), "{enabled:?}");

    disable_mouse_capture(&mut buf).unwrap();
    assert!(!MOUSE_CAPTURE_ACTIVE.load(Ordering::Relaxed));
    let disabled = String::from_utf8(std::mem::take(&mut buf)).unwrap();
    assert!(disabled.contains("\x1b[?1000l"), "{disabled:?}");

    disable_mouse_capture(&mut buf).unwrap();
    assert!(buf.is_empty(), "second disable must be a no-op");

    queue_enable_mouse_capture(&mut buf).unwrap();
    assert!(MOUSE_CAPTURE_ACTIVE.load(Ordering::Relaxed));
    let queued_enable = String::from_utf8(std::mem::take(&mut buf)).unwrap();
    assert!(queued_enable.contains("\x1b[?1000h"), "{queued_enable:?}");

    queue_disable_mouse_capture(&mut buf).unwrap();
    assert!(!MOUSE_CAPTURE_ACTIVE.load(Ordering::Relaxed));
    let queued_disable = String::from_utf8(std::mem::take(&mut buf)).unwrap();
    assert!(queued_disable.contains("\x1b[?1000l"), "{queued_disable:?}");
}

#[test]
fn inline_footer_inplace_diff_avoids_clearing_unchanged_status_row() {
    let mut out = Screen::new(Vec::new(), true);
    out.inline = true;
    out.width = 120;
    out.rows = 30;
    let mut state = State {
        idle: "● business-gpt-6.3-astra · auto · high · 69406  │  sandbox: workspace-write 不可用 · /doctor".into(),
        ..State::default()
    };

    // First draw renders the full inline footer and primes the cache.
    draw_input_at(&mut out, &mut state, 120, 30).unwrap();
    assert!(out.inline_footer.is_some());
    out.writer.clear();

    // Identical redraw must emit zero bytes (no flicker on idle/no-op events).
    draw_input_at(&mut out, &mut state, 120, 30).unwrap();
    assert!(out.writer.is_empty(), "unchanged inline footer must emit 0 bytes");

    // Typing updates only the prompt row inside synchronized output — never
    // clears from cursor down and never touches the status bar text.
    state.insert("hello");
    draw_input_at(&mut out, &mut state, 120, 30).unwrap();
    let frame = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
    assert!(frame.starts_with("\x1b[?2026h") && frame.ends_with("\x1b[?2026l"), "{frame:?}");
    assert!(!frame.contains("\x1b[J"), "must not Clear(FromCursorDown): {frame:?}");
    assert!(!frame.contains("sandbox:"), "must not rewrite unchanged status line: {frame:?}");
    assert!(!frame.contains('─'), "must not rewrite unchanged divider: {frame:?}");
    assert!(frame.contains("hello"), "must update prompt row: {frame:?}");

    // Status change updates only the status row in place, leaving divider untouched.
    state.status = "⠋ 1s · 思考中".into();
    draw_input_at(&mut out, &mut state, 120, 30).unwrap();
    let frame = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
    assert!(frame.starts_with("\x1b[?2026h") && frame.ends_with("\x1b[?2026l"), "{frame:?}");
    assert!(!frame.contains("\x1b[J"), "must not Clear(FromCursorDown): {frame:?}");
    assert!(!frame.contains('─'), "must not rewrite unchanged divider: {frame:?}");
    assert!(frame.contains("思考中"), "must update status row: {frame:?}");
}

#[test]
fn inline_cjk_ambiguous_slack_prevents_status_wrap() {
    let label = "● business-gpt-6.3-astra · auto · high · 69406  │  sandbox: workspace-write 不可用 · /doctor";
    let right = "就绪";
    for width in [60usize, 95, 119, 140] {
        let line = inline_hint_text(label, right, width);
        assert!(
            line.width_cjk() <= width,
            "CJK physical width {} exceeded {} for {:?}",
            line.width_cjk(),
            width,
            line
        );
    }
}

#[test]
fn live_clean_tools_fold_then_replay_and_never_hide_failures() {
    use crate::progress::ToolStatus::*;
    let mut out = Screen::new(Vec::new(), true);
    assert!(!out.collapse_tools);
    out.collapse_tools = true;
    out.density = Density::Rich;
    out.width = 100;
    let mut reply = Reply::default();
    let mut status = String::new();
    for (n, result) in [Succeeded, Partial, Failed].into_iter().enumerate() {
        reply.update(&mut out, Update::ToolStart {
            call_id: None, name: "shell".into(), title: format!("check {n}"),
        }, &mut status).unwrap();
        reply.update(&mut out, Update::ToolEnd {
            call_id: None, name: "shell".into(), summary: format!("result {n}"),
            status: result, ok: result == Succeeded,
            elapsed: std::time::Duration::from_millis(1400), preview: vec![format!("note {n}")],
        }, &mut status).unwrap();
    }
    let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
    assert!(text.contains("● Bash(check 0)") && text.contains("✓ 1.4s"), "{text}");
    assert!(text.contains("! Bash(check 1)") && !text.contains("note 1"), "{text}");
    assert!(text.contains("✗ Bash(check 2)") && text.contains("note 2"), "{text}");
    toggle_verbose(&mut out).unwrap();
    let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
    assert!(text.contains("● check 0") && text.contains("  result 1") && text.contains("note 1"));
    assert!(out.lines.iter().any(|line| line.contains(&crate::render::paint("[ ! · 1.4s ]", 8, true))));
    let mut state = State::default();
    state.insert("/verbose");
    let Action::Preview(text) = key(&mut state, KeyCode::Enter) else { panic!() };
    assert!(matches!(state.resolve(&text), Resolved::Builtin(Command::Local("/verbose"), "")));
    density_command(&mut out, &mut state, "normal").unwrap();
    assert!(!out.verbose_tools);
}

#[test]
fn fs_p1_005_verbose_reopen_replays_collapsed_tool_history() {
    let mut out = Screen::new(Vec::new(), true);
    out.collapse_tools = true;
    out.density = Density::Rich;
    out.width = 100;
    let mut reply = Reply::default();
    let mut status = String::new();
    reply.update(&mut out, Update::ToolStart {
        call_id: None, name: "shell".into(), title: "check".into(),
    }, &mut status).unwrap();
    reply.update(&mut out, Update::ToolEnd {
        call_id: None, name: "shell".into(), summary: "verbose-history-marker".into(),
        status: crate::progress::ToolStatus::Succeeded, ok: true,
        elapsed: std::time::Duration::from_millis(1400), preview: Vec::new(),
    }, &mut status).unwrap();
    toggle_verbose(&mut out).unwrap();
    let expanded = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
    assert_eq!(expanded.matches("verbose-history-marker").count(), 1, "{expanded:?}");
    toggle_verbose(&mut out).unwrap();
    toggle_verbose(&mut out).unwrap();
    let reopened = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
    assert_eq!(reopened.matches("verbose-history-marker").count(), 2, "{reopened:?}");
}

#[test]
fn fs_p1_005_attached_turns_reset_history_and_verbose_toggles_replay() {
    use crate::progress::ToolStatus::*;
    let mut out = Screen::new(Vec::new(), true);
    out.collapse_tools = true;
    out.density = Density::Rich;
    out.width = 100;
    let mut state = State::default();
    let mut remote_busy = false;
    let mut remote_status = String::new();
    let mut reply = Reply::default();
    let mut status = String::new();
    let fresh = |out: &Screen<Vec<u8>>, seen: usize| {
        strip_ansi_line(&out.lines.iter().skip(seen).cloned().collect::<String>())
    };

    attached_remote_state(&mut out, &mut state, &mut remote_busy, &mut remote_status, "回复中".into(), true);
    reply.update(&mut out, Update::ToolStart {
        call_id: None, name: "shell".into(), title: "check".into(),
    }, &mut status).unwrap();
    reply.update(&mut out, Update::ToolEnd {
        call_id: None, name: "shell".into(), summary: "turn-one-marker".into(),
        status: Succeeded, ok: true,
        elapsed: std::time::Duration::from_millis(1400), preview: Vec::new(),
    }, &mut status).unwrap();
    attached_turn_done(&mut out, &mut reply).unwrap();
    remote_busy = false;

    attached_remote_state(&mut out, &mut state, &mut remote_busy, &mut remote_status, "回复中".into(), true);
    reply.update(&mut out, Update::ToolStart {
        call_id: None, name: "shell".into(), title: "check".into(),
    }, &mut status).unwrap();
    reply.update(&mut out, Update::ToolEnd {
        call_id: None, name: "shell".into(), summary: "turn-two-marker".into(),
        status: Partial, ok: false,
        elapsed: std::time::Duration::from_millis(1400), preview: Vec::new(),
    }, &mut status).unwrap();
    let seen = out.lines.len();
    toggle_verbose(&mut out).unwrap();
    let first = fresh(&out, seen);
    assert_eq!(first.matches("turn-two-marker").count(), 1, "{first:?}");
    assert!(!first.contains("turn-one-marker"), "old turn replayed: {first:?}");
    let seen = out.lines.len();
    toggle_verbose(&mut out).unwrap();
    toggle_verbose(&mut out).unwrap();
    let reopened = fresh(&out, seen);
    assert_eq!(reopened.matches("turn-two-marker").count(), 1, "{reopened:?}");
    assert!(!reopened.contains("turn-one-marker"), "old turn replayed after reopen: {reopened:?}");
    let marquee = out.lines.iter().rev()
        .find(|line| line.contains("Bash(check)"))
        .map(|line| strip_ansi_line(line))
        .unwrap();
    assert_eq!(marquee.matches('!').count(), 1, "{marquee:?}");
}

#[test]
fn fs_p1_005_repeated_density_verbose_replays_only_on_transition() {
    let mut out = Screen::new(Vec::new(), true);
    out.collapse_tools = true;
    out.density = Density::Rich;
    out.width = 100;
    let mut state = State::default();
    let mut reply = Reply::default();
    let mut status = String::new();
    reply.update(&mut out, Update::ToolStart {
        call_id: None, name: "shell".into(), title: "check".into(),
    }, &mut status).unwrap();
    reply.update(&mut out, Update::ToolEnd {
        call_id: None, name: "shell".into(), summary: "density-marker".into(),
        status: crate::progress::ToolStatus::Succeeded, ok: true,
        elapsed: std::time::Duration::from_millis(1400), preview: Vec::new(),
    }, &mut status).unwrap();
    let fresh = |out: &Screen<Vec<u8>>, seen: usize| {
        strip_ansi_line(&out.lines.iter().skip(seen).cloned().collect::<String>())
    };
    let seen = out.lines.len();
    density_command(&mut out, &mut state, "verbose").unwrap();
    let first = fresh(&out, seen);
    assert!(out.verbose_tools);
    assert_eq!(first.matches("density-marker").count(), 1, "{first:?}");
    let seen = out.lines.len();
    density_command(&mut out, &mut state, "verbose").unwrap();
    let repeated = fresh(&out, seen);
    assert_eq!(repeated.matches("density-marker").count(), 0, "{repeated:?}");
    let seen = out.lines.len();
    density_command(&mut out, &mut state, "normal").unwrap();
    density_command(&mut out, &mut state, "verbose").unwrap();
    let transitioned = fresh(&out, seen);
    assert_eq!(transitioned.matches("density-marker").count(), 1, "{transitioned:?}");
}

#[test]
fn folded_success_flushes_once_before_reply_text() {
    let mut out = Screen::new(Vec::new(), true);
    let mut reply = Reply::default();
    reply.tools.count = 3;
    reply.tools.elapsed = std::time::Duration::from_millis(2800);
    reply.update(&mut out, Update::Delta("answer\n".into()), &mut String::new()).unwrap();
    reply.finish(&mut out).unwrap();
    let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
    assert_eq!(text.matches("✓ 已完成 3 项检查 · 2.8s").count(), 1);
    assert!(text.find("/verbose").unwrap() < text.find("answer").unwrap());
}

#[test]
fn review_marks_arriving_text_without_moving_the_viewport() {
    let mut out = Screen::new(Vec::new(), true);
    out.held = true;
    out.append("new line\n").unwrap();
    assert!(out.new_output && out.writer.is_empty());
}

#[test]
fn idle_only_warns_about_unavailable_sandboxes() {
    for sandbox in ["workspace-write", "off", "read-only"] {
        assert_eq!(idle_status("model".into(), sandbox), "model");
    }
    for sandbox in ["沙箱不可用", "sandbox: unavailable"] {
        assert!(idle_status("model".into(), sandbox).ends_with(sandbox));
    }
}

#[test]
fn parallel_tool_calls_pair_by_call_id_and_keep_status_until_all_finish() {
    let mut out = Screen::new(Vec::new(), false);
    out.width = 100;
    out.density = Density::Rich;
    let mut reply = Reply::default();
    let mut status = String::new();

    reply
        .update(
            &mut out,
            Update::ToolStart {
                call_id: Some("c1".into()),
                name: "read_file".into(),
                title: "Read alpha.rs".into(),
            },
            &mut status,
        )
        .unwrap();
    reply
        .update(
            &mut out,
            Update::ToolStart {
                call_id: Some("c2".into()),
                name: "read_file".into(),
                title: "Read beta.rs".into(),
            },
            &mut status,
        )
        .unwrap();
    assert!(status.contains("并行工具 (2)"), "status={status}");
    assert!(
        out.writer.is_empty(),
        "parallel headers wait to pair with their matching ToolEnd"
    );

    // Second tool finishes first: paired header+footer for c2, status stays on c1!
    reply
        .update(
            &mut out,
            Update::ToolEnd {
                call_id: Some("c2".into()),
                name: "read_file".into(),
                summary: "Read beta.rs · 12 lines".into(),
                status: crate::progress::ToolStatus::Succeeded,
                ok: true,
                elapsed: std::time::Duration::from_millis(9),
                preview: Vec::new(),
            },
            &mut status,
        )
        .unwrap();
    assert!(
        status.contains("Read alpha.rs") && !status.contains("思考中"),
        "status must not revert to Thinking while c1 is still active: {status}"
    );

    // First tool finishes: paired header+footer for c1, status finally reverts to Thinking!
    reply
        .update(
            &mut out,
            Update::ToolEnd {
                call_id: Some("c1".into()),
                name: "read_file".into(),
                summary: "Read alpha.rs · 8 lines".into(),
                status: crate::progress::ToolStatus::Succeeded,
                ok: true,
                elapsed: std::time::Duration::from_millis(14),
                preview: Vec::new(),
            },
            &mut status,
        )
        .unwrap();
    assert_eq!(status, crate::t!("思考中"));

    let rendered = String::from_utf8(out.writer).unwrap();
    let h2 = rendered.find("● Read beta.rs").unwrap();
    let t2 = rendered.find("  Read beta.rs").unwrap();
    let h1 = rendered.find("● Read alpha.rs").unwrap();
    let t1 = rendered.find("  Read alpha.rs").unwrap();
    assert!(h2 < t2 && t2 < h1 && h1 < t1, "must render paired头尾: {rendered}");
}

#[test]
fn claude_code_esc_and_ctrl_c_semantics() {
    let mut s = State {
        live: true,
        ..State::default()
    };
    // Non-empty draft: first Ctrl+C clears draft & saves to history instead of exiting.
    s.insert("hello world");
    assert!(matches!(s.handle_ctrl_c_idle(), Action::None));
    assert!(s.draft.is_empty());
    assert_eq!(s.history.last().map(String::as_str), Some("hello world"));

    // Empty draft: first Ctrl+C warns, second Ctrl+C exits.
    assert!(matches!(s.handle_ctrl_c_idle(), Action::None));
    assert!(s.active_ephemeral_hint().unwrap().contains("Ctrl+C"));
    assert!(matches!(s.handle_ctrl_c_idle(), Action::Run(Command::Exit)));

    // Non-empty draft: first Esc warns, second Esc clears & saves to history.
    s.insert("draft two");
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert_eq!(s.draft, "draft two");
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert!(s.draft.is_empty());
    assert_eq!(s.history.last().map(String::as_str), Some("draft two"));

    // Empty draft: double Esc opens history recall.
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
    assert!(matches!(key(&mut s, KeyCode::Esc), Action::Run(Command::History)));
}

#[test]
fn multiline_prompt_wraps_instead_of_horizontal_scrolling() {
    let long = "a".repeat(30);
    let wrapped = wrap_prompt_lines(&long, 30, 12, 6, None, false);
    assert_eq!(wrapped.lines.len(), 3, "30 chars at avail=10 wraps to 3 rows");
    assert!(wrapped.lines[0].starts_with("› "));
    assert!(wrapped.lines[1].starts_with("  "));
    assert_eq!(wrapped.cursor_row, 2);
    assert_eq!(wrapped.cursor_col, 12);
}

#[test]
fn fs_p1_010_mouse_selection_clipboard_and_highlight_keep_grapheme_clusters() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 40;
    out.rows = 12;
    out.append("a中e\u{301}\u{2764}\u{fe0f}\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}z\n").unwrap();
    out.held = true;
    let anchors: Vec<TextAnchor> = (0..=9)
        .map(|col| screen_pos_to_anchor(&out, 0, col, 0).unwrap())
        .collect();
    // Display cells: a=0, 中=1-2, e+combining=3, VS16 heart=4-5, ZWJ family=6-7, z=8.
    assert_eq!(anchors[0].byte, 0);
    assert_eq!(anchors[1].byte, 1, "left edge of CJK");
    assert_eq!(anchors[2].byte, 4, "right edge of CJK");
    assert_eq!(anchors[3].byte, 4, "combining cluster starts at its base");
    assert_eq!(anchors[4].byte, 7, "right edge of combining cluster");
    assert_eq!(anchors[5].byte, 13, "right edge of VS16 heart stays whole");
    assert_eq!(anchors[6].byte, 13, "left edge of ZWJ family");
    assert_eq!(anchors[7].byte, 31, "right edge of ZWJ family");
    assert_eq!(anchors[8].byte, 31, "z starts after the family");
    assert_eq!(anchors[9].byte, 32, "end of line");

    let sel = |start: usize, end: usize| Selection {
        start: anchors[start],
        end: anchors[end],
        dragging: false,
    };
    assert_eq!(extract_selection_text(&out, sel(1, 3)), "中");
    assert_eq!(extract_selection_text(&out, sel(3, 4)), "e\u{301}");
    assert_eq!(extract_selection_text(&out, sel(4, 6)), "\u{2764}\u{fe0f}");
    assert_eq!(
        extract_selection_text(&out, sel(6, 8)),
        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"
    );
    assert_eq!(
        extract_selection_text(&out, sel(6, 7)),
        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
        "dragging to the second cell of the ZWJ cluster keeps it whole"
    );
    let whole = "中e\u{301}\u{2764}\u{fe0f}\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    assert_eq!(extract_selection_text(&out, sel(1, 8)), whole);

    out.writer.clear();
    draw_scroll_with_selection(&mut out, 0, 8, Some(sel(1, 8))).unwrap();
    let rendered = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        rendered.contains(&format!("a\x1b[7m{whole}\x1b[27mz")),
        "highlight split a grapheme cluster: {rendered:?}"
    );
    assert_eq!(rendered.matches("\x1b[7m").count(), 1, "{rendered:?}");

    let combining = "e\u{301}";
    assert_eq!(
        highlight_plain_span(combining, 1, combining.len()),
        format!("\x1b[7m{combining}\x1b[27m"),
        "highlight snapped into the middle of a combining cluster"
    );
    let family = "\u{1f468}\u{200d}\u{1f469}";
    assert_eq!(
        highlight_plain_span(family, 4, family.len()),
        format!("\x1b[7m{family}\x1b[27m"),
        "highlight snapped inside a ZWJ sequence"
    );
}

#[test]
fn fs_p1_010_mouse_selection_maps_wide_clusters_across_soft_wrap() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 4;
    out.rows = 12;
    out.append("a中\u{2764}\u{fe0f}z\n").unwrap();
    out.held = true;
    assert_eq!(screen_pos_to_anchor(&out, 0, 1, 0).unwrap().byte, 1, "CJK starts after a");
    assert_eq!(screen_pos_to_anchor(&out, 0, 3, 0).unwrap().byte, 4, "right edge of row 0 is the heart start");
    assert_eq!(screen_pos_to_anchor(&out, 0, 0, 1).unwrap().byte, 4, "VS16 heart wraps to row 1");
    assert_eq!(screen_pos_to_anchor(&out, 0, 1, 1).unwrap().byte, 10, "right edge of heart is z");
    assert_eq!(screen_pos_to_anchor(&out, 0, 2, 1).unwrap().byte, 10, "z starts at column 2");
    assert_eq!(screen_pos_to_anchor(&out, 0, 3, 1).unwrap().byte, 11, "end of wrapped line");

    let sel = Selection {
        start: screen_pos_to_anchor(&out, 0, 1, 0).unwrap(),
        end: screen_pos_to_anchor(&out, 0, 2, 1).unwrap(),
        dragging: false,
    };
    assert_eq!(anchor_to_row(&out, sel.start), Some(0));
    assert_eq!(anchor_to_row(&out, sel.end), Some(1));
    assert_eq!(extract_selection_text(&out, sel), "中\u{2764}\u{fe0f}");
    out.writer.clear();
    draw_scroll_with_selection(&mut out, 0, 8, Some(sel)).unwrap();
    let rendered = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        rendered.contains("a\x1b[7m中\u{2764}\u{fe0f}\x1b[27mz"),
        "wrapped highlight or extraction split a wide cluster: {rendered:?}"
    );
}

#[test]
fn fs_p2_g1_c07_alternate_drag_keeps_compact_prose_gutter_stable() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 40;
    out.rows = 12;
    out.held = true;
    out.lines.push_back(format!("{}hello中\n", crate::render::PROSE_GUTTER));
    out.row_cache.push_back(Default::default());

    out.writer.clear();
    draw_scroll_with_selection(&mut out, 0, 8, None).unwrap();
    let before = String::from_utf8(out.writer.clone()).unwrap();
    assert!(before.contains("\x1b[1;1Hhello中\x1b[0m"), "{before:?}");

    let start = screen_pos_to_anchor(&out, 0, 0, 0).unwrap();
    assert_eq!(start, TextAnchor { line_abs: 0, byte: 2 }, "mouse column 0 starts at visible prose");
    let collapsed = Selection { start, end: start, dragging: true };
    out.writer.clear();
    draw_scroll_with_selection(&mut out, 0, 8, Some(collapsed)).unwrap();
    let during = String::from_utf8(out.writer.clone()).unwrap();
    assert!(!during.contains("  hello"), "prose shifted right when the drag started: {during:?}");
    assert!(during.contains("\x1b[1;1Hhello中\x1b[0m"), "{during:?}");

    let end = screen_pos_to_anchor(&out, 0, 3, 0).unwrap();
    assert_eq!(end, TextAnchor { line_abs: 0, byte: 5 });
    let sel = Selection { start, end, dragging: false };
    assert_eq!(extract_selection_text(&out, sel), "hel");
    out.writer.clear();
    draw_scroll_with_selection(&mut out, 0, 8, Some(sel)).unwrap();
    let selected = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        selected.contains("\x1b[1;1H\x1b[7mhel\x1b[27mlo中\x1b[0m"),
        "selected prose kept the hidden gutter: {selected:?}"
    );

    let mut multi = Screen::new(Vec::new(), true);
    multi.width = 40;
    multi.rows = 12;
    multi.held = true;
    for text in ["hello", "world"] {
        multi.lines.push_back(format!("{}{text}\n", crate::render::PROSE_GUTTER));
        multi.row_cache.push_back(Default::default());
    }
    let start = screen_pos_to_anchor(&multi, 0, 0, 0).unwrap();
    let end = screen_pos_to_anchor(&multi, 0, 0, 1).unwrap();
    assert_eq!(end, TextAnchor { line_abs: 1, byte: 2 });
    let across = Selection { start, end, dragging: false };
    assert_eq!(extract_selection_text(&multi, across), "hello\n");
    multi.writer.clear();
    draw_scroll_with_selection(&mut multi, 0, 8, Some(across)).unwrap();
    let rendered = String::from_utf8(multi.writer.clone()).unwrap();
    assert!(rendered.contains("world\x1b[0m"), "{rendered:?}");
    assert!(!rendered.contains("  world"), "{rendered:?}");
}

#[test]
fn fs_p2_g1_c07_return_live_gutter_selection_anchors_repaints_and_copies() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 40;
    out.rows = 12;
    out.lines.push_back(format!("{}hello\n", crate::render::PROSE_GUTTER));
    out.row_cache.push_back(Default::default());
    let mut state = State { scrollable: true, ..State::default() };

    // The live alternate view paints the prose gutter.
    out.writer.clear();
    repaint_at(&mut out, &mut state, 40, 12).unwrap();
    let live = String::from_utf8(out.writer.clone()).unwrap();
    assert!(live.contains("\x1b[0m  hello\r\n"), "live alternate view lost its gutter: {live:?}");

    // Actual live mouse down on column 2 (h) anchors on h, not on l.
    out.writer.clear();
    assert!(begin_mouse_selection(&mut out, &mut state, 12, 2, 0).unwrap());
    let start = state.selection.expect("live mouse down creates a selection").start;
    assert_eq!(start, TextAnchor { line_abs: 0, byte: 2 }, "col 2 of visible '  hello' must anchor on h");
    assert!(out.held);
    assert_eq!(state.scroll, Some(0));
    assert_eq!(state.scroll_anchor, Some(TextAnchor { line_abs: 0, byte: 0 }));
    assert!(!out.hides_gutter(), "live origin keeps the painted gutter policy");
    let during = String::from_utf8(out.writer.clone()).unwrap();
    assert!(!during.contains("\x1b[1;1Hhello"), "live prose shifted left when the drag began: {during:?}");
    assert!(during.contains("  hello"), "live gutter disappeared during the drag: {during:?}");

    let end = screen_pos_to_anchor(&out, 0, 5, 0).unwrap();
    assert_eq!(end, TextAnchor { line_abs: 0, byte: 5 }, "drag hit-testing keeps the live gutter policy");
    let sel = Selection { start, end, dragging: false };
    assert_eq!(extract_selection_text(&out, sel), "hel", "copy must use the originating live gutter policy");
    out.writer.clear();
    draw_scroll_with_selection(&mut out, 0, 8, Some(sel)).unwrap();
    let rendered = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        rendered.contains("\x1b[1;1H  \x1b[7mhel\x1b[27mlo\x1b[0m"),
        "live alternate gutter shifted or lost: {rendered:?}"
    );

    // Releasing a plain click leaves no selection but keeps the same live
    // held policy, so the row still does not jump left.
    out.writer.clear();
    draw_scroll_with_selection(&mut out, 0, 8, None).unwrap();
    let released = String::from_utf8(out.writer.clone()).unwrap();
    assert!(!released.contains("\x1b[1;1Hhello"), "plain click release shifted live prose: {released:?}");
    assert!(released.contains("\x1b[0m  hello"), "plain click release lost the live gutter: {released:?}");

    // Already-held compact history keeps hiding the display gutter.
    let mut compact = Screen::new(Vec::new(), true);
    compact.width = 40;
    compact.rows = 12;
    compact.held = true;
    compact.lines.push_back(format!("{}hello\n", crate::render::PROSE_GUTTER));
    compact.row_cache.push_back(Default::default());
    let start = screen_pos_to_anchor(&compact, 0, 0, 0).unwrap();
    let end = screen_pos_to_anchor(&compact, 0, 3, 0).unwrap();
    assert_eq!((start.byte, end.byte), (2, 5), "compact hit-testing still subtracts the gutter");
    let sel = Selection { start, end, dragging: false };
    assert_eq!(extract_selection_text(&compact, sel), "hel");
    compact.writer.clear();
    draw_scroll_with_selection(&mut compact, 0, 8, Some(sel)).unwrap();
    let compacted = String::from_utf8(compact.writer.clone()).unwrap();
    assert!(compacted.contains("\x1b[1;1H\x1b[7mhel\x1b[27mlo\x1b[0m"), "{compacted:?}");
    assert!(!compacted.contains("  hel"), "compact history painted the hidden gutter: {compacted:?}");
}

#[test]
fn fs_p2_g1_c07_resize_live_exit_clears_selection_anchor_and_restores_compact_gutter() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 40;
    out.rows = 8;
    for i in 0..6 {
        let line = if i == 4 { format!("{}hello\n", crate::render::PROSE_GUTTER) } else { format!("line{i}\n") };
        out.lines.push_back(line);
        out.row_cache.push_back(Default::default());
    }
    let mut state = State { scrollable: true, ..State::default() };

    out.writer.clear();
    assert!(begin_mouse_selection(&mut out, &mut state, 8, 2, 2).unwrap(), "live mouse down starts review");
    let live_sel = state.selection.expect("live selection");
    assert_eq!(live_sel.start, TextAnchor { line_abs: 4, byte: 2 });
    assert_eq!(live_sel.end, live_sel.start);
    assert_eq!(state.scroll, Some(2));
    assert_eq!(state.scroll_anchor, Some(TextAnchor { line_abs: 2, byte: 0 }));
    assert!(!out.hides_gutter(), "live mouse down keeps the painted gutter");
    let live_frame = String::from_utf8(out.writer.clone()).unwrap();
    assert!(live_frame.contains("  hello"), "live mouse down shifted the gutter: {live_frame:?}");

    // Growing the grid until the transcript fits exits review to live.
    out.writer.clear();
    resized(&mut out, &mut state, 40, 12, true).unwrap();
    assert!(!out.held, "grow exits the held review view");
    assert_eq!(state.scroll, None);
    assert_eq!(state.selection, None, "resize-to-live left a stale selection");
    assert_eq!(state.scroll_anchor, None, "resize-to-live left a stale scroll anchor");
    let live_repaint = String::from_utf8(out.writer.clone()).unwrap();
    assert!(live_repaint.contains("  hello"), "live repaint lost the painted gutter: {live_repaint:?}");

    // Shrinking while live does not revive the stale review state.
    out.writer.clear();
    resized(&mut out, &mut state, 40, 8, true).unwrap();
    assert!(!out.held);
    assert_eq!(state.selection, None);
    assert_eq!(state.scroll_anchor, None);

    // PageUp re-enters review in compact history with the gutter hidden again.
    let Action::Scroll(up) = key(&mut state, KeyCode::PageUp) else { panic!("PageUp reviews transcript"); };
    assert!(up < 0);
    out.writer.clear();
    scroll_by_at(&mut out, &mut state, 8, up).unwrap();
    assert_eq!(state.scroll, Some(0));
    assert_eq!(state.selection, None, "compact re-entry should have no stale selection");
    assert_eq!(state.scroll_anchor, Some(TextAnchor { line_abs: 0, byte: 0 }));
    assert!(out.hides_gutter(), "PageUp re-entry restores compact gutter hiding");
    let review = String::from_utf8(out.writer.clone()).unwrap();
    assert!(review.contains("\x1b[5;1Hhello\x1b[0m"), "compact re-entry row: {review:?}");
    assert!(!review.contains("  hello"), "compact re-entry painted the gutter: {review:?}");
    assert_eq!(
        screen_pos_to_anchor(&out, 0, 0, 4).unwrap(),
        TextAnchor { line_abs: 4, byte: 2 },
        "compact hit-testing subtracts the restored gutter"
    );
}

#[test]
fn fs_p1_010_styled_keycap_sgr_matches_clipped_viewport_selection_and_clipboard() {
    let styled = "abc1\x1b[31m\u{fe0f}\u{20e3}z";
    let mut out = Screen::new(Vec::new(), true);
    out.width = 4;
    out.rows = 12;
    out.held = true;
    out.lines.push_back(format!("{styled}\n"));
    out.row_cache.push_back(Default::default());
    assert_eq!(out.row_count(0), 2, "styled keycap wraps like plain grapheme cells");

    // A one-row clipped viewport at row 1 must show the whole keycap cluster and z.
    out.writer.clear();
    draw_scroll(&mut out, 1, FOOTER + 1).unwrap();
    let clipped = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        clipped.contains("\x1b[1;1H1\x1b[31m\u{fe0f}\u{20e3}z\x1b[0m"),
        "clipped row lost the styled keycap boundary: {clipped:?}"
    );
    assert!(!clipped.contains("abc"), "{clipped:?}");

    let start = screen_pos_to_anchor(&out, 1, 0, 0).unwrap();
    let end = screen_pos_to_anchor(&out, 1, 2, 0).unwrap();
    assert_eq!(start, TextAnchor { line_abs: 0, byte: 3 });
    assert_eq!(end, TextAnchor { line_abs: 0, byte: 10 });
    let sel = Selection { start, end, dragging: false };
    assert_eq!(extract_selection_text(&out, sel), "1\u{fe0f}\u{20e3}");
    out.writer.clear();
    draw_scroll_with_selection(&mut out, 1, FOOTER + 1, Some(sel)).unwrap();
    let highlighted = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        highlighted.contains("\x1b[1;1H\x1b[7m1\u{fe0f}\u{20e3}\x1b[27mz\x1b[0m"),
        "highlight did not match the clipped styled row: {highlighted:?}"
    );
}

#[test]
fn alternate_selection_unwraps_soft_wraps_and_anchor_survives_streaming() {
    let mut out = Screen::new(Vec::new(), true);
    out.width = 20;
    out.rows = 12;
    out.append("first_long_logical_line_that_wraps_across_rows\n").unwrap();
    out.append("second_line\n").unwrap();
    let anchor = viewport_top_anchor(&out, 1).unwrap();
    assert_eq!(anchor.line_abs, 0);
    let sel = Selection {
        start: TextAnchor { line_abs: 0, byte: 0 },
        end: TextAnchor { line_abs: 1, byte: 6 },
        dragging: false,
    };
    assert_eq!(
        extract_selection_text(&out, sel),
        "first_long_logical_line_that_wraps_across_rows\nsecond"
    );
    // Appending more streaming lines keeps anchor mapped to the exact same visual row.
    out.append("streamed_later\n").unwrap();
    assert_eq!(anchor_to_row(&out, anchor), Some(1));
}

#[test]
fn ctx_gauge_uses_actual_context_tokens_and_real_model_window() {
    let g = crate::ctx_gauge(50_000, crate::model::detect_capabilities(crate::model::Api::Chat, "business-gpt-6.3-astra").context_window).unwrap();
    assert!(g.contains("12%") && g.contains("50.0k/400.0k"), "{g}");
    let g2 = crate::ctx_gauge(64_000, crate::model::detect_capabilities(crate::model::Api::Chat, "deepseek-v4.1").context_window).unwrap();
    assert!(g2.contains("50%") && g2.contains("64.0k/128.0k"), "{g2}");
    assert!(crate::ctx_gauge(0, 200_000).is_none());
}

#[test]
fn fs_p2_g1_c08_cells_preserves_text_and_graphemes_at_width_one() {
    assert_eq!(
        cells("中a", 1),
        ["?", "a"],
        "a wide grapheme at width one must not drop the remaining text"
    );
    assert_eq!(
        cells("👨‍👩‍👧‍👦a", 1),
        ["?", "a"],
        "the placeholder consumes one whole grapheme cluster"
    );
    assert_eq!(
        cells("e\u{301}a", 1),
        ["e\u{301}", "a"],
        "a combining sequence stays intact"
    );
    assert_eq!(
        cells("\t中", 1),
        ["?", "?"],
        "overwide tabs and wide graphemes each get one row"
    );
    assert_eq!(
        wrap("👨‍👩‍👧‍👦a", 1),
        ["?", "a"],
        "wrap consumes whole grapheme clusters too"
    );
    assert_eq!(cells("中a", 2), ["中", "a"], "ordinary wide output is unchanged");
    assert_eq!(cells("abc", 2), ["ab", "c"], "ordinary ASCII output is unchanged");
    assert!(cells("中a", 0).is_empty(), "zero width has no rows");
}

#[test]
fn fs_p2_g1_c08_list_view_narrow_header_does_not_underflow() {
    let mut page = usize::MAX;
    let view = list_view("\tx", &mut page, 0, "hint", String::new(), 1, true);
    assert_eq!(view.page, "x", "usize::MAX clamps to the last page");
    assert_eq!(page, 1);
    let mut empty_page = 7;
    let empty = list_view("", &mut empty_page, 0, "hint", String::new(), 1, true);
    assert_eq!(empty.page, "");
    assert_eq!(empty_page, 0);
}

#[test]
fn fs_p2_g1_c08_list_view_pages_tabs_and_prompts_at_width_one() {
    let mut page = 0;
    let first = list_view("\tx", &mut page, 0, "hint", String::new(), 1, true);
    assert_eq!(first.page, "?");
    assert_eq!(page, 0);
    assert_eq!(first.status, "PgUp/PgDn 1/2");
    page = page.saturating_add(1);
    let second = list_view("\tx", &mut page, 0, "hint", String::new(), 1, true);
    assert_eq!(second.page, "x");
    assert_eq!(page, 1);
    assert_eq!(second.status, "PgUp/PgDn 2/2");
    page = page.saturating_sub(1);
    let back = list_view("\tx", &mut page, 0, "hint", String::new(), 1, true);
    assert_eq!(back.page, "?");
    assert_eq!(page, 0);

    let mut narrow_page = 0;
    let narrow = list_view("xyz", &mut narrow_page, 0, "hint", String::new(), 1, true);
    assert_eq!(narrow.page, "x");
    assert!(narrow.page.width() <= 1, "actual width one must not emit two columns");
    let mut narrow_last = usize::MAX;
    let narrow_end = list_view("xyz", &mut narrow_last, 0, "hint", String::new(), 1, true);
    assert_eq!(narrow_end.page, "z");
    assert_eq!(narrow_last, 2);

    // Actual approval at width one pages through single-column rows;
    // normal widths keep the whole header on one page.
    let (mut approval_state, _decision) = approval();
    let approval_header = approval_head("write_file", "Write src/sample.rs");
    let approval_pages = cells(&approval_header, 1);
    assert!(approval_pages.len() > 1);
    assert!(approval_pages.iter().all(|row| row.width() <= 1));
    let view = approval_view(&mut approval_state, 1).unwrap();
    assert_eq!(view.page, approval_pages[0]);
    assert_eq!(approval_state.approval_page, 0);
    assert!(matches!(key(&mut approval_state, KeyCode::PageDown), Action::None));
    assert_eq!(approval_state.approval_page, 1, "PageDown reaches the next approval page");
    let view = approval_view(&mut approval_state, 1).unwrap();
    assert_eq!(view.page, approval_pages[1]);
    assert_eq!(view.status, format!("PgUp/PgDn 2/{}", approval_pages.len()));
    assert!(matches!(key(&mut approval_state, KeyCode::PageUp), Action::None));
    let view = approval_view(&mut approval_state, 1).unwrap();
    assert_eq!(approval_state.approval_page, 0);
    assert_eq!(view.page, approval_pages[0]);
    approval_state.approval_page = usize::MAX;
    let view = approval_view(&mut approval_state, 1).unwrap();
    assert_eq!(approval_state.approval_page, approval_pages.len() - 1);
    assert_eq!(view.page, approval_pages[approval_pages.len() - 1]);
    assert!(view.page.width() <= 1);
    let normal = approval_view(&mut approval_state, 100).unwrap();
    assert_eq!(approval_state.approval_page, 0);
    assert_eq!(normal.page, approval_header);

    // Actual question at width one pages through single-column rows;
    // normal widths keep the whole header on one page.
    let (mut question_state, _answer) = question(false, &[]);
    question_state.question.as_mut().unwrap().question = "abcd".into();
    let question_header = question_head("abcd");
    let question_pages = cells(&question_header, 1);
    assert!(question_pages.len() > 1);
    assert!(question_pages.iter().all(|row| row.width() <= 1));
    let view = question_view(&mut question_state, 1).unwrap();
    assert_eq!(view.page, question_pages[0]);
    assert_eq!(question_state.question_page, 0);
    assert!(matches!(key(&mut question_state, KeyCode::PageDown), Action::None));
    assert_eq!(question_state.question_page, 1, "PageDown reaches the next question page");
    let view = question_view(&mut question_state, 1).unwrap();
    assert_eq!(view.page, question_pages[1]);
    assert_eq!(view.status, format!("PgUp/PgDn 2/{}", question_pages.len()));
    assert!(matches!(key(&mut question_state, KeyCode::PageUp), Action::None));
    let view = question_view(&mut question_state, 1).unwrap();
    assert_eq!(question_state.question_page, 0);
    assert_eq!(view.page, question_pages[0]);
    question_state.question_page = usize::MAX;
    let view = question_view(&mut question_state, 1).unwrap();
    assert_eq!(question_state.question_page, question_pages.len() - 1);
    assert_eq!(view.page, question_pages[question_pages.len() - 1]);
    let normal = question_view(&mut question_state, 100).unwrap();
    assert_eq!(question_state.question_page, 0);
    assert_eq!(normal.page, question_header);
}
