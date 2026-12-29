use super::*;

/// Replays the escape sequences `draw_input_at` emits into a `columns × rows` cell
/// grid and returns the final visible frame, so a test can prove what the three dock
/// components actually left on screen instead of searching accumulated output.
fn final_frame(raw: &str, columns: usize, rows: usize) -> Vec<String> {
    let mut screen = vec![vec![String::new(); columns]; rows];
    let mut row = 0usize;
    let mut col = 0usize;
    let mut bottom = rows;
    let mut saved = None;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    let mut final_byte = ' ';
                    for c in chars.by_ref() {
                        if c.is_ascii_digit() || c == ';' || c == '?' {
                            params.push(c);
                        } else {
                            final_byte = c;
                            break;
                        }
                    }
                    match final_byte {
                        'H' | 'f' => {
                            let mut it = params.split(';').map(|p| p.parse::<usize>().unwrap_or(1));
                            row = it.next().unwrap_or(1).saturating_sub(1).min(rows - 1);
                            col = it.next().unwrap_or(1).saturating_sub(1).min(columns);
                        }
                        'A' => row = row.saturating_sub(params.parse::<usize>().unwrap_or(1).max(1)).min(bottom.saturating_sub(1)),
                        'B' => row = (row + params.parse::<usize>().unwrap_or(1).max(1)).min(bottom.saturating_sub(1)),
                        'C' => col = (col + params.parse::<usize>().unwrap_or(1).max(1)).min(columns),
                        'D' => col = col.saturating_sub(params.parse::<usize>().unwrap_or(1).max(1)),
                        'J' if params.is_empty() || params == "0" => {
                            for (offset, line) in screen[row..rows].iter_mut().enumerate() {
                                let start = if offset == 0 { col } else { 0 };
                                for cell in line[start..columns].iter_mut() {
                                    cell.clear();
                                }
                            }
                            col = 0;
                        }
                        'K' if params.is_empty() || matches!(params.as_str(), "0" | "2") => {
                            for cell in screen[row][col..columns].iter_mut() {
                                cell.clear();
                            }
                        }
                        'r' => {
                            let mut it = params.split(';').map(|p| p.parse::<usize>().unwrap_or(1));
                            let top = it.next().unwrap_or(1);
                            bottom = it.next().unwrap_or(rows).min(rows).max(top);
                        }
                        // SGR, DEC private modes (2026 sync, 7 autowrap), hide/show: no cells.
                        _ => {}
                    }
                }
                // OSC (hyperlinks, titles): skip to the string terminator.
                Some(']') => {
                    let mut prev = '\0';
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev == '\x1b' && c == '\\') {
                            break;
                        }
                        prev = c;
                    }
                }
                Some('7') => saved = Some((row, col)),
                Some('8') => {
                    if let Some((r, c)) = saved {
                        row = r;
                        col = c;
                    }
                }
                _ => {}
            }
            continue;
        }
        match c {
            '\r' => col = 0,
            '\n' => {
                row = (row + 1).min(rows - 1);
            }
            '\x08' => col = col.saturating_sub(1),
            _ if c.is_control() => {}
            _ => {
                if col < columns {
                    screen[row][col] = c.to_string();
                }
                col += 1;
            }
        }
    }
    screen
        .into_iter()
        .map(|cells| cells.concat().trim_end().to_owned())
        .collect()
}

fn strip(text: &str) -> String {
    strip_ansi_line(text)
}

fn snap(id: u64, status: &str, tools: usize) -> crate::engine::Snapshot {
    crate::engine::Snapshot {
        id,
        role: "explore".into(),
        model: "glm-5.4".into(),
        phase: if status == "running" { "tool" } else { "finished" }.to_owned(),
        current_tool: (status == "running").then(|| "read_file".to_owned()),
        tools_done: tools,
        elapsed_secs: 2.5,
        status: status.to_owned(),
        tail: "reading src/main.rs".into(),
    }
}

/// A busy turn with a live checklist, a running subagent and a three-line draft.
fn busy_state() -> State {
    let mut state = State::default();
    state.turn_active = true;
    state.draft = "line one\nline two\nline three".into();
    state.cursor = state.draft.len();
    state.task_progress(&Update::TasksUpdated {
        tasks: vec![
            serde_json::json!({"status":"completed","text":"audit layout"}),
            serde_json::json!({"status":"in_progress","text":"verify dock"}),
            serde_json::json!({"status":"pending","text":"ship it"}),
        ],
        done: 1,
    });
    state.activity.sync_agents(&[snap(7, "running", 3)], 0);
    state.set_running_agent_titles(vec!["#7 [explore]".into()]);
    state
}

#[test]
fn ui02_multiline_prompt_tasks_and_subagents_coexist_on_the_final_screen() {
    let (columns, rows) = (80usize, 24usize);
    let mut out: Screen<Vec<u8>> = Screen::new(Vec::new(), true);
    out.width = columns;
    out.rows = rows as u16;
    let mut state = busy_state();
    draw_input_at(&mut out, &mut state, columns as u16, rows as u16).unwrap();
    let raw = String::from_utf8(out.writer).unwrap();
    let frame = final_frame(&raw, columns, rows);
    assert_eq!(frame.len(), rows);
    let shown = |text: &str| -> Option<usize> { frame.iter().position(|row| row.contains(text)) };

    // Dock geometry: 3 task rows + subagent block + 3-line draft, above a 3-row footer.
    assert_eq!(state.menu_rows as usize, state.last_dock_panel_rows as usize + 2, "dock panel + 2 extra draft rows: {raw:?}");
    let top = rows - usize::from(FOOTER) - state.menu_rows as usize;
    assert_eq!(state.prompt_top, Some(top as u16));
    // Scroll region closes above the dock; the status bar stays on the physical bottom row.
    let bottom = rows - usize::from(FOOTER) - state.menu_rows as usize;
    assert!(raw.contains(&format!("\x1b[1;{bottom}r")), "DECSTBM must end above the dock: {raw:?}");
    assert!(raw.contains(&format!("\x1b[{};1H", rows)), "status bar must stay on the physical bottom row: {raw:?}");
    assert!(raw.contains("\x1b[?2026h") && raw.contains("\x1b[?2026l"), "missing DEC 2026 sync");

    // The three components each own distinct rows on the final frame: none overwrote another.
    let tasks = shown("任务清单 · 1/3").expect("task header missing");
    assert_eq!(tasks, top, "dock top must match prompt_top: {frame:?}");
    let step = shown("verify dock").expect("active step missing");
    let subagent = shown("子代理").expect("subagent header missing");
    let agent_row = shown("#7 [explore]").expect("running subagent row missing");
    let draft = shown("› line one").expect("prompt first line missing");
    assert_eq!(step, tasks + 1, "task rows must follow the header");
    assert_eq!(subagent, tasks + 3, "subagent block follows the task budget: {frame:?}");
    assert_eq!(agent_row, subagent + 1, "live subagent row follows its header: {frame:?}");
    assert!(draft > agent_row, "draft must sit below the subagent block: {frame:?}");
    assert!(draft + 2 == rows - 2, "three draft rows end right above the status row: {frame:?}");
    assert!(frame[draft + 1].starts_with("  line two") && frame[draft + 2].starts_with("  line three"), "{frame:?}");
    // The scroll region above the dock was wiped by the frame itself; nothing stale survives there.
    assert!(frame[..tasks].iter().all(String::is_empty), "rows above the dock top must be clear: {:?}", &frame[..tasks]);
    // The divider sits between the dock panel and the draft; the status row is last.
    assert!(frame[draft - 1].contains("─"), "missing divider: {frame:?}");
    assert!(frame[rows - 1].contains("就绪") || frame[rows - 1].contains("ready"), "status row: {frame:?}");
    // Each visible row fits the column budget once ANSI is stripped.
    for (i, row) in frame.iter().enumerate() {
        assert!(row.width() <= columns, "row {i} overflows: {row:?}");
    }
}

/// Finishing the turn retires the checklist; the next frame reclaims the dock rows
/// instead of leaving stale checklist text above the prompt.
#[test]
fn ui02_turn_done_clears_checklist_and_reclaims_dock_rows() {
    let (columns, rows) = (80usize, 24usize);
    let mut out: Screen<Vec<u8>> = Screen::new(Vec::new(), true);
    out.width = columns;
    out.rows = rows as u16;
    let mut state = busy_state();
    let mut peer = SessionPeer::None;
    draw_input_at(&mut out, &mut state, columns as u16, rows as u16).unwrap();
    let busy_rows = state.menu_rows;
    assert!(busy_rows >= 5, "busy dock must reserve several rows: {busy_rows}");
    peer.finish_turn(&mut state, Vec::new());
    assert!(state.task_steps.is_empty() && state.checklist.is_empty() && !state.turn_active);
    // The idle loop retires running subagents the same way (terminal.rs: `sync_agents(&[], 0)`).
    state.activity.sync_agents(&[], 0);
    state.set_running_agent_titles(Vec::new());
    // Keep busy frame bytes in out.writer so final_frame replays busy -> idle on one screen.
    draw_input_at(&mut out, &mut state, columns as u16, rows as u16).unwrap();
    let raw = String::from_utf8(out.writer).unwrap();
    assert_eq!(state.menu_rows, 2, "idle frame reserves only the two extra draft rows");
    let idle_bottom = rows - usize::from(FOOTER) - state.menu_rows as usize;
    assert!(raw.contains(&format!("\x1b[1;{idle_bottom}r")), "idle scroll region must reach the footer: {raw:?}");
    assert!(raw.contains(&format!("\x1b[{};1H", rows)), "status bar must stay on the physical bottom row: {raw:?}");
    let frame = final_frame(&raw, columns, rows);
    assert!(frame.iter().all(|row| !row.contains("任务清单") && !row.contains("audit layout") && !row.contains("#7 [explore]")), "{frame:?}");
    // Idle with the same three-line draft: divider, then the prompt directly above the status row.
    let draft = frame.iter().rposition(|row| row.contains("line one")).expect("idle prompt missing");
    assert_eq!(draft + 2, rows - 2, "idle draft must end right above the status row: {frame:?}");
    assert!(frame[draft - 1].contains("─"), "idle divider must sit above the prompt: {frame:?}");
    for (i, row) in frame[..draft - 1].iter().enumerate() {
        assert!(row.is_empty(), "stale row {i} above the idle prompt: {row:?}");
    }
}

#[test]
fn pinned_overlay_shrink_replays_bounded_visible_region_and_keeps_review() {
    let (columns, rows) = (80u16, 24u16);
    // Inline native-scrollback mode must NOT replay transcript lines when an overlay
    // closes (doing so duplicates history into scrollback and breaks /memory & /connect).
    let mut inline_out: Screen<Vec<u8>> = Screen::new(Vec::new(), true);
    inline_out.set_mode(Mode::Inline);
    inline_out.width = usize::from(columns);
    inline_out.rows = rows;
    inline_out.append("history alpha\nhistory omega\n").unwrap();
    let mut inline_state = State { draft: "word ".repeat(80), ..Default::default() };
    draw_input_at(&mut inline_out, &mut inline_state, columns, rows).unwrap();
    inline_state.draft = "short".into();
    inline_out.writer.clear();
    draw_input_at(&mut inline_out, &mut inline_state, columns, rows).unwrap();
    let inline_raw = String::from_utf8(inline_out.writer).unwrap();
    assert_eq!(inline_state.menu_rows, 0);
    assert!(!inline_raw.contains("history alpha"), "inline shrink must not duplicate history: {inline_raw:?}");
    assert!(inline_raw.contains("\x1b[J") && inline_raw.contains("short"), "inline shrink must clear and redraw prompt: {inline_raw:?}");

    let mut out: Screen<Vec<u8>> = Screen::new(Vec::new(), true);
    out.set_mode(Mode::Alternate);
    out.pinned_dock = true;
    out.width = usize::from(columns);
    out.rows = rows;
    out.append("history alpha\nhistory omega\n").unwrap();
    // Wrapped draft growth followed by shrink reclaims the extra prompt rows.
    let mut state = State { draft: "word ".repeat(80), ..Default::default() };
    draw_input_at(&mut out, &mut state, columns, rows).unwrap();
    assert!(state.menu_rows > 2, "long draft should wrap: {}", state.menu_rows);
    state.draft = "short".into();
    out.writer.clear();
    draw_input_at(&mut out, &mut state, columns, rows).unwrap();
    let raw = String::from_utf8(out.writer.clone()).unwrap();
    assert_eq!(state.menu_rows, 0);
    assert!(raw.contains("history alpha") && raw.contains("history omega"), "shrink replay missing: {raw:?}");
    assert_eq!(raw.matches("history alpha").count(), 1, "history replayed twice: {raw:?}");
    assert!(!raw.contains("\x1b[2J") && !raw.contains("\x1b[3J"), "shrink cleared scrollback: {raw:?}");
    assert!(raw.contains("\x1b7") || raw.contains("\x1b[s"), "saved cursor not restored: {raw:?}");

    // Closing an interactive slash menu shrinks the same reserved region.
    state.draft = "/".into();
    out.writer.clear();
    draw_input_at(&mut out, &mut state, columns, rows).unwrap();
    assert!(state.menu_rows > 2, "slash menu should reserve rows: {}", state.menu_rows);
    state.draft.clear();
    out.writer.clear();
    draw_input_at(&mut out, &mut state, columns, rows).unwrap();
    let raw = String::from_utf8(out.writer.clone()).unwrap();
    assert_eq!(state.menu_rows, 0);
    assert!(raw.contains("history alpha") && raw.contains("history omega"), "menu replay missing: {raw:?}");
    assert_eq!(raw.matches("history alpha").count(), 1, "history replayed twice after menu close: {raw:?}");
    assert!(!raw.contains("\x1b[2J") && !raw.contains("\x1b[3J"), "menu close cleared scrollback: {raw:?}");

    // Manual review keeps its viewport during a shrink instead of replaying the transcript.
    state.draft = "word ".repeat(80);
    out.writer.clear();
    draw_input_at(&mut out, &mut state, columns, rows).unwrap();
    assert!(state.menu_rows > 2);
    state.scroll = Some(0);
    state.scroll_anchor = Some(TextAnchor { line_abs: 1, byte: 3 });
    state.draft = "short".into();
    out.writer.clear();
    draw_input_at(&mut out, &mut state, columns, rows).unwrap();
    let raw = String::from_utf8(out.writer).unwrap();
    assert_eq!(state.scroll, Some(0), "manual review dropped by shrink");
    assert_eq!(state.scroll_anchor, Some(TextAnchor { line_abs: 1, byte: 3 }));
    assert!(!raw.contains("history alpha"), "manual review should not replay transcript: {raw:?}");
    assert!(raw.contains("\x1b[1;"), "scroll region should still be bounded: {raw:?}");
}

/// Production rendering of a copied reply: `/copy` payload and the Plain-density
/// transcript path emit no ANSI and keep the text, for the same markdown source.
#[test]
fn ui04_copy_and_plain_density_carry_no_ansi() {
    let src = "# 标题\n\n- **粗体** 与 `code`\n\n```sh\nprintf 'hi'\n```\n";
    let messages = vec![serde_json::json!({"role": "assistant", "content": src})];
    for mode in ["last", "all", "code"] {
        let payload = copy_payload(&messages, mode, true).unwrap();
        assert!(!payload.contains('\x1b'), "/copy {mode} leaked ANSI: {payload:?}");
    }
    assert!(copy_payload(&messages, "code", true).unwrap().contains("printf 'hi'"));
    // Production plain rendering (`user_line` with Density::Plain) carries no styling at all.
    let text = "## 标题\n- **粗体** 与 `code`";
    let mut plain: Screen<Vec<u8>> = Screen::new(Vec::new(), true);
    plain.density = Density::Plain;
    plain.width = 80;
    user_line(&mut plain, text).unwrap();
    let plain = String::from_utf8(plain.writer).unwrap();
    // `transcript` ends with a bare DECSC (`ESC 7`) for cursor management; no SGR/OSC may appear.
    assert!(!plain.contains("\x1b[") && !plain.contains("\x1b]"), "Plain density leaked styling: {plain:?}");
    assert!(plain.contains("## 标题") && plain.contains("`code`"), "{plain:?}");
    assert_eq!(plain.matches('\x1b').count(), 1, "{plain:?}");
    // Rich with color off (what /copy-style plain consumers see) is also free of SGR.
    let mut mono: Screen<Vec<u8>> = Screen::new(Vec::new(), false);
    mono.width = 80;
    user_line(&mut mono, text).unwrap();
    let mono = String::from_utf8(mono.writer).unwrap();
    assert!(!mono.contains("\x1b["), "color=false rendering leaked SGR: {mono:?}");
    assert!(mono.contains("粗体") && mono.contains("code"), "{mono:?}");
    // Rich with color on is styled, and stripping it yields the same visible text.
    let mut rich: Screen<Vec<u8>> = Screen::new(Vec::new(), true);
    rich.width = 80;
    user_line(&mut rich, text).unwrap();
    let rich = String::from_utf8(rich.writer).unwrap();
    assert!(rich.contains("\x1b["), "Rich color rendering must carry styling: {rich:?}");
    let stripped = strip(&rich);
    assert!(stripped.contains("粗体") && stripped.contains("code") && !stripped.contains('\x1b'), "{stripped:?}");
    // Narrow terminals force Plain even under Rich, and that path stays ANSI-free.
    let mut narrow: Screen<Vec<u8>> = Screen::new(Vec::new(), true);
    narrow.width = 10;
    user_line(&mut narrow, text).unwrap();
    let narrow = String::from_utf8(narrow.writer).unwrap();
    assert!(matches!(Density::Rich.effective(10), Density::Plain));
    assert!(!narrow.contains("\x1b["), "{narrow:?}");
}

const LANG_SAMPLES: [(&str, &str); 12] = [
    ("en", "Verify dock geometry"),
    ("zh-CN", "验证 Dock 几何"),
    ("zh-TW", "驗證 Dock 幾何"),
    ("ja", "ドックを検証"),
    ("ko", "독 기하 검증"),
    ("de", "Dock-Geometrie prüfen"),
    ("fr", "Vérifier la géométrie"),
    ("es", "Verificar geometría"),
    ("pt", "Verificar geometria"),
    ("ru", "Проверить геометрию"),
    ("ar", "التحقق من الهندسة"),
    ("hi", "डॉक ज्यामिति सत्यापित करें"),
];

/// Every UI language renders the dock with its own localized status, a localized
/// task text and a running subagent at narrow and wide widths, in color and plain,
/// without overflow or ANSI in plain mode.
#[test]
fn ui13_dock_renders_in_all_12_languages_without_overflow() {
    assert_eq!(crate::i18n::ALL.len(), 12);
    let mut covered = std::collections::BTreeSet::new();
    for lang in crate::i18n::ALL {
        let _guard = crate::i18n::scoped(lang);
        let (_, sample) = *LANG_SAMPLES.iter().find(|(code, _)| *code == lang.code()).expect("no sample for language");
        covered.insert(lang.code());
        for width in [20usize, 40, 80] {
            for color in [true, false] {
                let mut state = State { turn_active: true, ..Default::default() };
                state.status = crate::t!("思考中").to_owned();
                state.task_progress(&Update::TasksUpdated {
                    tasks: vec![
                        serde_json::json!({"status":"completed","text": sample}),
                        serde_json::json!({"status":"in_progress","text": "👩‍💻🧪 complex graphemes"}),
                    ],
                    done: 1,
                });
                state.activity.sync_agents(&[snap(1, "running", 1)], 0);
                let tasks = state.task_panel_lines(width, 3, color);
                assert_eq!(tasks.len(), 3, "{lang:?}/{width}/{color}: {tasks:?}");
                assert!(strip(&tasks[1]).contains(&strip(sample).chars().take(3).collect::<String>()) || width < 24, "{lang:?}/{width}: {}", strip(&tasks[1]));
                for line in &tasks {
                    assert!(strip(line).width() <= width, "{lang:?}/{width}/{color} task row overflow: {}", strip(line));
                    if !color {
                        assert!(!line.contains('\x1b'), "plain task row carries ANSI: {line:?}");
                    }
                }
                let agents = state.activity.lines(width, 4, color);
                assert!(!agents.is_empty() && agents.len() <= 4, "{lang:?}: {agents:?}");
                for line in &agents {
                    assert!(strip(line).width() <= width, "{lang:?}/{width}/{color} subagent row overflow: {}", strip(line));
                }
                let status = safe(&state.status_text()).to_owned();
                let status = clip(&status, width).to_owned();
                assert!(strip(&status).width() <= width, "{lang:?} status overflow");
                if !matches!(lang, crate::i18n::Lang::ZhCn) {
                    assert_ne!(state.status_text(), "思考中", "{lang:?}: status text was not localized");
                }
            }
        }
    }
    assert_eq!(covered.len(), 12);
}

/// UI-13 final dock geometry: every language renders through the real `draw_input_at`
/// into a replayed final frame at a wide and a narrow width, in color and plain. The
/// checklist, the subagent block and the three-line draft each own distinct rows,
/// nothing stale survives above the dock, and no row exceeds the column budget.
#[test]
fn ui13_dock_final_frame_geometry_holds_in_all_12_languages() {
    for lang in crate::i18n::ALL {
        let (_, sample) = *LANG_SAMPLES.iter().find(|(code, _)| *code == lang.code()).expect("no sample for language");
        for (columns, rows) in [(80usize, 24usize), (40, 24)] {
            for color in [true, false] {
                let mut out: Screen<Vec<u8>> = Screen::new(Vec::new(), color);
                out.width = columns;
                out.rows = rows as u16;
                let mut state = busy_state();
                state.task_progress(&Update::TasksUpdated {
                    tasks: vec![
                        serde_json::json!({"status":"completed","text": sample}),
                        serde_json::json!({"status":"in_progress","text":"verify dock"}),
                        serde_json::json!({"status":"pending","text":"ship it"}),
                    ],
                    done: 1,
                });
                state.activity.sync_agents(&[snap(7, "running", 3)], 0);
                state.set_running_agent_titles(vec!["#7 [explore]".into()]);
                let _guard = crate::i18n::scoped(lang);
                draw_input_at(&mut out, &mut state, columns as u16, rows as u16).unwrap();
                let raw = String::from_utf8(out.writer).unwrap();
                let frame = final_frame(&raw, columns, rows);
                assert_eq!(frame.len(), rows, "{lang:?}/{columns}x{rows}/{color}");
                let tag = format!("{lang:?}/{columns}x{rows}/{color}: {frame:?}");
                let shown = |text: &str| frame.iter().position(|row| row.contains(text));

                let top = rows - usize::from(FOOTER) - state.menu_rows as usize;
                assert_eq!(state.prompt_top, Some(top as u16), "{tag}");
                let tasks = shown("任务清单 · 1/3").unwrap_or_else(|| panic!("task header missing {tag}"));
                assert_eq!(tasks, top, "dock top must match prompt_top {tag}");
                // The subagent header localizes per language (and clips at narrow widths),
                // so anchor the geometry on the locale-independent agent row and divider.
                let agent_row = shown("#7 [explore]").unwrap_or_else(|| panic!("subagent row missing {tag}"));
                assert_eq!(agent_row, tasks + 4, "subagent block follows the task budget {tag}");
                assert!(!frame[tasks + 3].is_empty() && !frame[tasks + 3].contains("任务清单"), "subagent header row {tag}");
                let draft = shown("› line one").unwrap_or_else(|| panic!("prompt first line missing {tag}"));
                assert!(draft > agent_row, "draft must sit below the subagent block {tag}");
                assert!(draft + 2 == rows - 2, "three draft rows end right above the status row {tag}");
                assert!(frame[..tasks].iter().all(String::is_empty), "rows above the dock top must be clear {tag}");
                assert!(!frame[rows - 1].is_empty(), "status row {tag}");
                for (i, row) in frame.iter().enumerate() {
                    assert!(row.width() <= columns, "row {i} overflows {tag}");
                }
                if !color {
                    assert!(!raw.contains("\x1b[38;5;") && !raw.contains("\x1b[1;3"), "plain frame carries SGR color {tag}");
                }
            }
        }
    }
}

/// The security regression asserts the exact absolute-path rejection rather than
/// accepting any unrelated filesystem error.
#[test]
fn ui07_mcp_read_fails_closed_on_relative_path_with_exact_message() {
    let err = crate::mcp::read(Path::new("mcp.json")).expect_err("relative path must be rejected").to_string();
    assert_eq!(err, "MCP configuration path must be absolute");
    let err = crate::mcp::read(Path::new("")).expect_err("empty path must be rejected").to_string();
    assert_eq!(err, "MCP configuration path must be absolute");
    let err = crate::mcp::read(Path::new("../mcp.json")).expect_err("parent-relative path must be rejected").to_string();
    assert_eq!(err, "MCP configuration path must be absolute");
}

#[test]
fn steering_remote_admission_enforces_turn_id_post_done_and_abandoned_responder() {
    use lyon_contracts::validate;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let dir = std::env::temp_dir().join(format!("lyon-admit-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = crate::store::Store::open(&dir.join("s.sqlite")).unwrap();
    let model = crate::model::Model::new("http://127.0.0.1:9/v1", None, "m").unwrap();

    let mk_running = |turn_id: &str| {
        let engine = crate::engine::Engine::new(model.clone(), store.clone(), None, 1)
            .unwrap()
            .cancellable_job();
        let (_ev_tx, events) = tokio::sync::mpsc::channel(4);
        let (_n_tx, notices) = tokio::sync::mpsc::channel(4);
        let (_a_tx, approvals) = tokio::sync::mpsc::channel(4);
        let (_q_tx, questions) = tokio::sync::mpsc::channel(4);
        let task = rt.spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(())
        });
        Running {
            turn_id: turn_id.to_owned(),
            job: engine,
            task,
            events,
            notices,
            approvals,
            questions,
            started: std::time::Instant::now(),
            status: "thinking".to_owned(),
            envelope: crate::progress::Envelope::default(),
            task_id: String::new(),
            gate: crate::progress::StatusGate::new(std::time::Duration::from_secs(60)),
        }
    };

    // 1. Stale explicit turn_id while idle -> 409 Conflict (no fallback enqueue).
    let (r1, rx1) = crate::broker::SteerResponder::new_for_test();
    let resp1 = admit_remote_steer(None, "turn_1", "stale".into(), None, None, None, &r1).unwrap();
    assert_eq!(resp1.status, 409);
    assert!(!resp1.accepted);
    assert_eq!(rx1.blocking_recv().unwrap(), resp1);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp1).unwrap()).unwrap();

    // 2. Rollover to successor turn_2: steer targeting turn_1 -> 409 and 0 items leaked into turn_2.
    let turn2 = mk_running("turn_2");
    let (r2, rx2) = crate::broker::SteerResponder::new_for_test();
    let resp2 = admit_remote_steer(Some(&turn2), "turn_1", "old steer".into(), None, None, None, &r2).unwrap();
    assert_eq!(resp2.status, 409);
    assert!(!resp2.accepted);
    assert_eq!(rx2.blocking_recv().unwrap(), resp2);
    assert_eq!(turn2.job.steering().counts().0, 0, "stale turn_1 steer must not leak into turn_2");
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp2).unwrap()).unwrap();

    // 3. Abandoned/timed-out responder (receiver dropped) -> None and 0 items admitted.
    let (r3, rx3) = crate::broker::SteerResponder::new_for_test();
    drop(rx3);
    let resp3 = admit_remote_steer(Some(&turn2), "turn_2", "timed out".into(), None, None, None, &r3);
    assert!(resp3.is_none());
    assert_eq!(turn2.job.steering().counts().0, 0, "dropped responder must never admit late steer");

    // 4. Matching explicit turn_2 while live -> 200 OK and 1 item admitted.
    let (r4, rx4) = crate::broker::SteerResponder::new_for_test();
    let resp4 = admit_remote_steer(Some(&turn2), "turn_2", "valid steer".into(), None, None, None, &r4).unwrap();
    assert_eq!(resp4.status, 200);
    assert!(resp4.accepted);
    assert_eq!(resp4.queue_depth, Some(1));
    assert_eq!(rx4.blocking_recv().unwrap(), resp4);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp4).unwrap()).unwrap();

    // 5. Post-done interval (steering channel closed before cleanup) with explicit turn_2 -> 409.
    turn2.job.steering().close();
    let (r5, rx5) = crate::broker::SteerResponder::new_for_test();
    let resp5 = admit_remote_steer(Some(&turn2), "turn_2", "post done".into(), None, None, None, &r5).unwrap();
    assert_eq!(resp5.status, 409);
    assert!(!resp5.accepted);
    assert_eq!(rx5.blocking_recv().unwrap(), resp5);
    validate("steering", "SteerHttpResponse", &serde_json::to_value(&resp5).unwrap()).unwrap();

    drop(turn2);
    let _ = std::fs::remove_dir_all(&dir);
}

struct TestVoiceCapture {
    active: bool,
    finished: usize,
    canceled: usize,
    result: std::result::Result<Vec<i16>, String>,
}

impl VoiceCaptureSlot for TestVoiceCapture {
    fn has_recording(&self) -> bool { self.active }
    fn finish_recording(&mut self) -> std::result::Result<Vec<i16>, String> {
        self.active = false;
        self.finished += 1;
        self.result.clone()
    }
    fn cancel_recording(&mut self) {
        self.active = false;
        self.canceled += 1;
    }
}

#[test]
fn production_voice_key_handler_covers_enter_esc_shortcuts_and_modal_precedence() {
    let f8 = KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let mut state = State::default();
    let mut draft_base = Some("saved ".to_owned());
    state.draft = "saved partial".into();
    let mut gate = VoiceTranscriptGate::default();
    let mut capture = TestVoiceCapture { active: true, finished: 0, canceled: 0, result: Ok(vec![7, -8]) };

    // Repeated/held record shortcuts are consumed without finishing or restarting.
    for _ in 0..3 {
        let outcome = handle_voice_key_event(&mut state, &f8, &mut capture, false, &mut draft_base, &mut gate);
        assert_eq!(outcome, VoiceKeyOutcome::Consumed);
    }
    assert!(capture.active && capture.finished == 0 && capture.canceled == 0);

    // Enter finishes through the production handler and issues a live transcript token.
    let outcome = handle_voice_key_event(&mut state, &enter, &mut capture, false, &mut draft_base, &mut gate);
    let token = match outcome {
        VoiceKeyOutcome::Finished { samples, token } => { assert_eq!(samples, vec![7, -8]); token }
        other => panic!("expected Finished, got {other:?}"),
    };
    assert!(!capture.active && capture.finished == 1 && capture.canceled == 0);
    assert!(gate.accepts(token));

    // While STT is pending, Esc cancels it, restores the draft and rejects the late transcript.
    state.draft = "saved live partial".into();
    draft_base = Some("saved ".to_owned());
    let outcome = handle_voice_key_event(&mut state, &esc, &mut capture, true, &mut draft_base, &mut gate);
    assert_eq!(outcome, VoiceKeyOutcome::CancelledTranscription);
    assert_eq!(state.draft, "saved ");
    assert!(draft_base.is_none());
    assert!(!gate.accepts(token), "late cancelled transcript must be rejected");
    assert_eq!(capture.finished, 1, "Esc during STT does not touch capture");

    // Esc during recording cancels the backend itself and restores the pre-recording draft.
    state.draft = "saved partial".into();
    draft_base = Some("saved ".to_owned());
    capture.active = true;
    let outcome = handle_voice_key_event(&mut state, &esc, &mut capture, false, &mut draft_base, &mut gate);
    assert_eq!(outcome, VoiceKeyOutcome::CancelledRecording);
    assert_eq!(state.draft, "saved ");
    assert_eq!((capture.active, capture.canceled), (false, 1));

    // Shortcuts remain consumed while transcribing without invalidating the token.
    let next_token = gate.issue();
    let outcome = handle_voice_key_event(&mut state, &f8, &mut capture, true, &mut draft_base, &mut gate);
    assert_eq!(outcome, VoiceKeyOutcome::Consumed);
    assert!(gate.accepts(next_token));

    // Open approval/update modal owns Enter/Esc; the capture stays untouched.
    let mut modal = State {
        update: StartupUpdate::Prompt {
        notice: crate::update::UpdateNotice { latest_version: "9.9.9".into(), recommended: false, notes: String::new() },
        selected: 0,
        page: 0,
        },
        ..Default::default()
    };
    let mut active = TestVoiceCapture { active: true, finished: 0, canceled: 0, result: Ok(vec![1]) };
    for key in [enter, esc] {
        let outcome = handle_voice_key_event(&mut modal, &key, &mut active, false, &mut draft_base, &mut gate);
        assert_eq!(outcome, VoiceKeyOutcome::NotHandled);
    }
    assert!(active.active && active.finished == 0 && active.canceled == 0);

    // Finish errors cancel the token and restore the draft.
    let mut failing = TestVoiceCapture { active: true, finished: 0, canceled: 0, result: Err("mic failed".into()) };
    let mut error_state = State { draft: "partial".into(), ..Default::default() };
    let mut error_base = Some("base".to_owned());
    let old_token = gate.issue();
    let outcome = handle_voice_key_event(&mut error_state, &enter, &mut failing, false, &mut error_base, &mut gate);
    assert!(matches!(outcome, VoiceKeyOutcome::FinishFailed(message) if message == "mic failed"));
    assert_eq!(error_state.draft, "base");
    assert!(!gate.accepts(old_token));
}
