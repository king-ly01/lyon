use super::*;

fn snap(id: u64, status: &str, tools: usize) -> crate::engine::Snapshot {
    crate::engine::Snapshot {
        id,
        role: format!("Worker-{id}"),
        model: "local".into(),
        phase: if status == "running" { "tool" } else { "finished" }.to_owned(),
        current_tool: (status == "running").then(|| "read_file".to_owned()),
        tools_done: tools,
        elapsed_secs: 2.5,
        status: status.to_owned(),
        tail: "reading src/main.rs".into(),
    }
}

fn frame_plain(out: &Screen<Vec<u8>>) -> String {
    strip_ansi_line(&String::from_utf8_lossy(&out.writer))
}

#[test]
fn dock_shows_subagent_header_and_rows_with_active_tasks_on_small_terminals() {
    for (cols, rows) in [(80, 24), (80, 10)] {
        let mut out = Screen::new(Vec::new(), true);
        let mut state = State { turn_active: true, ..Default::default() };
        state.task_steps = (1..=4)
            .map(|i| TaskStep { text: format!("step {i}"), status: "pending".into() })
            .collect();
        state.activity.sync_agents(
            &[snap(1, "running", 3), snap(2, "running", 1), snap(3, "done", 2)],
            1,
        );
        draw_input_at(&mut out, &mut state, cols, rows).unwrap();
        let frame = frame_plain(&out);
        assert!(frame.contains("子代理") || frame.contains("Subagents"), "{cols}x{rows}: {frame}");
        assert!(frame.contains("#1 [Worker-1]"), "{cols}x{rows}: {frame}");
        // Header + at least one live row, never starved by the task checklist.
        let activity_rows = frame.split(['\r', '\n']).filter(|l| l.contains("#1 [Worker-1]") || l.contains("子代理") || l.contains("Subagents")).count();
        assert!(activity_rows >= 2, "{cols}x{rows}: {frame}");
        assert!(frame.contains("step 1") || frame.contains("1/4"), "{cols}x{rows}: {frame}");
        assert!(frame.contains("Ctrl+A"), "{cols}x{rows}: {frame}");
    }
}

#[test]
fn status_bar_always_carries_the_subagent_badge() {
    let mut state = State::default();
    state.activity.sync_agents(&[snap(1, "running", 1)], 2);
    let text = state.status_text();
    assert!(text == "子代理 1运行·2排队" || text == "agents 1 run·2 queued", "{text}");
    state.status = "思考中".into();
    let text = state.status_text();
    assert!(text.contains("思考中") && text.contains(&state.activity.subagent_summary_badge().unwrap()), "{text}");
    let mut out = Screen::new(Vec::new(), false);
    out.width = 60;
    plain_input(&mut out, &mut state).unwrap();
    let frame = frame_plain(&out);
    assert!(frame.contains("子代理") || frame.contains("agents"), "{frame}");
    // Visible through the footer hint path too (pinned dock).
    let (left, _) = footer_hint(&state, &[], 0, 0, 24, 60, None);
    assert!(left == text, "{left}");
    state.activity.clear_tools();
    assert_eq!(state.status_text(), "思考中");
}

#[test]
fn divider_lists_queued_and_done_without_running_titles_and_fits_80_cols() {
    let mut state = State { agent_counts: (2, 3), ..Default::default() };
    state.activity.sync_agents(&[snap(1, "done", 1)], 2);
    assert!(state.running_agent_titles.is_empty());
    let line = state.input_divider(79, false);
    assert!(line.contains("Agents") && line.contains("2 queued") && line.contains("3 done"), "{line}");
    assert!(line.width() <= 79, "{line}");
    assert!(!line.chars().all(|c| c == '─'), "{line}");
    let plain = strip_ansi_line(&state.input_divider(79, true));
    assert_eq!(plain, line);
}

#[test]
fn inline_row_renders_live_subagents_when_dock_is_not_pinned() {
    let mut out = Screen::new(Vec::new(), true);
    out.inline = true;
    out.pinned_dock = false;
    out.width = 80;
    let mut state = State::default();
    state.activity.sync_agents(&[snap(7, "running", 4)], 1);
    draw_input_row_inline(&mut out, &mut state, 78, 24).unwrap();
    let frame = frame_plain(&out);
    assert!(frame.contains("#7 [Worker-7]") && frame.contains("Read("), "{frame}");
    assert!(frame.contains("4 tools") || frame.contains("4 工具"), "{frame}");
    assert!(!out.inline_row_widths.is_empty(), "expected inline row widths recorded");
    for &w in &out.inline_row_widths {
        assert!(w <= 78, "ANSI escape codes must not inflate inline_row_widths beyond 78 (got {w})");
    }
}

#[test]
fn single_row_panel_with_tasks_renders_subagent_header() {
    // rows = 8 -> FOOTER(3) + 4 = 7 -> max_panel = 1 with active task_steps.
    let mut out = Screen::new(Vec::new(), true);
    out.pinned_dock = true;
    let mut state = State { turn_active: true, ..Default::default() };
    state.task_steps = vec![TaskStep {
        text: "step one".into(),
        status: "in_progress".into(),
    }];
    state.activity.sync_agents(&[snap(1, "running", 2)], 0);
    draw_input_at(&mut out, &mut state, 80, 8).unwrap();
    let frame = frame_plain(&out);
    assert!(
        frame.contains("1 运行中") || frame.contains("1 running"),
        "max_panel == 1 with tasks must still render subagent header: {frame}"
    );
}

#[test]
fn task_only_dock_keeps_agent_input_divider() {
    // When turn_active is false or activity renders 0 rows (width < 18) while tasks are in dock,
    // or when tasks render without activity, input_divider keeps subagent summary.
    let mut out = Screen::new(Vec::new(), true);
    out.pinned_dock = true;
    let mut state = State { turn_active: true, ..Default::default() };
    state.task_steps = vec![
        TaskStep { text: "t1".into(), status: "in_progress".into() },
        TaskStep { text: "t2".into(), status: "pending".into() },
    ];
    // Subagents exist via queued count, turn_active=false makes has_act=false so dock has only tasks?
    // Simulate running_agent_titles + agent_counts with no live activity rows:
    state.set_running_agent_titles(vec!["Worker-1".into()]);
    state.agent_counts = (1, 2);
    // Sync only a done agent whose linger expired by clearing live items via sync_agents + keeping counts:
    state.activity.sync_agents(&[snap(1, "done", 3)], 1);
    draw_input_at(&mut out, &mut state, 80, 12).unwrap();
    let frame = frame_plain(&out);
    assert!(
        frame.contains("1 运行中") || frame.contains("1 running") || frame.contains("1 排队") || frame.contains("1 queued"),
        "subagent status must remain visible in dock or divider: {frame}"
    );
}

#[test]
fn subagent_tool_events_are_tracked_only_through_sync_agents() {
    let mut state = State::default();
    assert!(!state.record_activity(&crate::progress::Event::ToolStart {
        call_id: Some("a".into()), name: "subagent".into(), title: "Agent review".into() }));
    assert!(!state.activity.has_live());
    assert!(state.record_activity(&crate::progress::Event::ToolStart {
        call_id: Some("b".into()), name: "orchestrate".into(), title: "Delegate x".into() }));
    assert!(state.activity.has_live());
}

#[test]
fn wire_subagents_event_round_trips_through_json() {
    let ev = crate::broker::WireEvent::Subagents {
        snapshots: vec![snap(1, "running", 2), snap(2, "failed", 0)],
        queued: 3,
    };
    let json = ev.to_json();
    let text = serde_json::to_string(&json).unwrap();
    let back = crate::broker::WireEvent::from_json(&serde_json::from_str(&text).unwrap()).unwrap();
    assert_eq!(back, ev);
    assert_eq!(json["type"], "subagents");
}
