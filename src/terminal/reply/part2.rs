#[allow(unused_imports)]
use super::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::ToolStatus;

    fn plain(out: &Screen<Vec<u8>>) -> String {
        strip_ansi_line(&out.lines.iter().cloned().collect::<String>())
    }

    #[test]
    fn collapsed_thought_header_reports_tokens() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("look into it".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(std::time::Duration::from_millis(320).into()),
                &mut status,
            )
            .unwrap();
        let text = plain(&out);
        assert!(text.contains("0.3s"), "{text:?}");
        assert!(text.contains("3 tokens"), "{text:?}");
        assert!(!text.contains("look into it"), "collapsed body stays hidden: {text:?}");
    }

    #[test]
    fn collapsed_thought_flushes_without_thought_event() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("plan the fix".into()), &mut status)
            .unwrap();
        reply
            .update(&mut out, Update::Delta("answer\n".into()), &mut status)
            .unwrap();
        let text = plain(&out);
        assert!(text.contains("3 tokens"), "{text:?}");
        assert!(!text.contains("plan the fix"), "collapsed body stays hidden: {text:?}");
        assert!(text.contains("answer"), "{text:?}");
    }

    #[tokio::test]
    async fn hidden_thought_tokens_reach_collapsed_header_without_text() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut thought = crate::progress::Thought::new(
            false,
            std::time::Instant::now() - std::time::Duration::from_millis(320),
        );
        thought.push("look into it", None, &tx).await.unwrap();
        thought.finish(&tx).await.unwrap();
        let mut later = crate::progress::Thought::new(
            false,
            std::time::Instant::now() - std::time::Duration::from_millis(520),
        );
        later.push("another hidden thought", None, &tx).await.unwrap();
        later.finish(&tx).await.unwrap();
        drop(tx);
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        while let Some(event) = rx.recv().await {
            reply.update(&mut out, event, &mut status).unwrap();
        }
        let text = plain(&out);
        assert!(text.contains("0.3s"), "{text:?}");
        assert!(text.contains("3 tokens"), "{text:?}");
        assert!(text.contains("0.5s"), "{text:?}");
        assert!(text.contains("6 tokens"), "{text:?}");
        assert!(!text.contains("look into it"), "hidden text leaked: {text:?}");
        assert!(!text.contains("another hidden thought"), "hidden text leaked: {text:?}");
    }

    #[tokio::test]
    async fn same_duration_hidden_thoughts_keep_their_own_tokens() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let future = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let mut first = crate::progress::Thought::new(false, future);
        first.push("look into it", None, &tx).await.unwrap();
        first.finish(&tx).await.unwrap();
        let mut second = crate::progress::Thought::new(false, future);
        second.push("another hidden thought", None, &tx).await.unwrap();
        second.finish(&tx).await.unwrap();
        drop(tx);
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        while let Some(event) = rx.recv().await {
            reply.update(&mut out, event, &mut status).unwrap();
        }
        let text = plain(&out);
        let first_at = text.find("3 tokens").expect(&text);
        let second_at = text.find("6 tokens").expect(&text);
        assert!(first_at < second_at, "{text:?}");
        assert!(!text.contains("look into it"), "hidden text leaked: {text:?}");
        assert!(!text.contains("another hidden thought"), "hidden text leaked: {text:?}");
    }

    #[test]
    fn status_flush_during_compact_thinking_keeps_one_header() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.density = Density::Compact;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("look into it".into()), &mut status)
            .unwrap();
        reply.finish(&mut out).unwrap();
        reply
            .update(&mut out, Update::Thinking(" more".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(420),
                    4,
                )),
                &mut status,
            )
            .unwrap();
        reply.finish(&mut out).unwrap();
        let text = plain(&out);
        assert_eq!(text.matches("tokens").count(), 1, "{text:?}");
        assert!(!text.contains("look into it"), "collapsed body stays hidden: {text:?}");
    }

    #[test]
    fn distinct_thought_events_after_status_flush_keep_separate_headers() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("first".into()), &mut status)
            .unwrap();
        reply.finish(&mut out).unwrap();
        reply
            .update(&mut out, Update::Thinking(" part".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(300),
                    3,
                )),
                &mut status,
            )
            .unwrap();
        reply
            .update(&mut out, Update::Thinking("second".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(400),
                    2,
                )),
                &mut status,
            )
            .unwrap();
        reply.finish(&mut out).unwrap();
        let text = plain(&out);
        assert_eq!(text.matches("tokens").count(), 2, "{text:?}");
    }

    #[test]
    fn status_flush_during_expanded_thought_keeps_single_header() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = true;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("first".into()), &mut status)
            .unwrap();
        reply.finish(&mut out).unwrap();
        reply
            .update(&mut out, Update::Thinking(" second".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(400),
                    4,
                )),
                &mut status,
            )
            .unwrap();
        reply.finish(&mut out).unwrap();
        let text = plain(&out);
        assert_eq!(text.matches("tokens").count(), 1, "{text:?}");
        assert!(text.contains("first") && text.contains("second"), "{text:?}");
    }

    #[test]
    fn partial_marquee_shows_single_exclamation() {
        let mut out = Screen::new(Vec::new(), true);
        out.collapse_tools = true;
        out.density = Density::Rich;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(
                &mut out,
                Update::ToolStart {
                    call_id: None,
                    name: "shell".into(),
                    title: "check".into(),
                },
                &mut status,
            )
            .unwrap();
        reply
            .update(
                &mut out,
                Update::ToolEnd {
                    call_id: None,
                    name: "shell".into(),
                    summary: "result".into(),
                    status: ToolStatus::Partial,
                    ok: false,
                    elapsed: std::time::Duration::from_millis(1400),
                    preview: Vec::new(),
                },
                &mut status,
            )
            .unwrap();
        let text = plain(&out);
        assert_eq!(text.matches('!').count(), 1, "{text:?}");
        assert!(text.contains("Bash(check)"), "{text:?}");
        assert!(text.contains("1.4s"), "{text:?}");
    }

    fn rendered_lines(out: &Screen<Vec<u8>>) -> Vec<String> {
        out.lines
            .iter()
            .map(|line| strip_ansi_line(line).trim_end_matches('\n').to_owned())
            .collect()
    }

    fn cjk_replay_messages() -> Vec<serde_json::Value> {
        let long_path = "中文路径".repeat(30);
        vec![
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{
                    "function": {
                        "name": "read_file",
                        "arguments": serde_json::json!({"path": long_path}).to_string()
                    }
                }]
            }),
            serde_json::json!({
                "role": "tool",
                "content": "这是一段非常长的中文工具输出用于检查窄屏回放裁剪行为"
            }),
            serde_json::json!({
                "role": "tool",
                "content": "第一行中文输出\n第二行中文输出"
            }),
            serde_json::json!({
                "role": "tool",
                "content": "error: 中文错误输出超过窄屏宽度"
            }),
        ]
    }

    #[test]
    fn fs_p2_g1_c05_narrow_replay_clips_cjk_to_display_width() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 40;
        show_messages(&mut out, &cjk_replay_messages()).unwrap();
        let lines = rendered_lines(&out);
        let rendered = lines.join("\n");
        assert!(rendered.contains("● Read"), "{rendered:?}");
        assert!(rendered.contains("└─ 这是一段"), "{rendered:?}");
        assert!(rendered.contains("(+1 lines)"), "{rendered:?}");
        assert!(rendered.contains("✗ "), "{rendered:?}");
        for line in &lines {
            let width = unicode_width::UnicodeWidthStr::width(line.as_str());
            assert!(width <= 40, "line is {width} cols wide at width 40: {line:?}");
        }
        assert!(
            !rendered.contains(&"中文路径".repeat(20)),
            "long CJK argument was not clipped: {rendered:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width_one_replay_does_not_overflow() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 1;
        show_messages(&mut out, &cjk_replay_messages()).unwrap();
        let lines = rendered_lines(&out);
        assert!(!lines.is_empty());
        for line in &lines {
            let width = unicode_width::UnicodeWidthStr::width(line.as_str());
            assert!(width <= 1, "line is {width} cols wide at width 1: {line:?}");
        }
    }

    #[test]
    fn fs_p2_g1_c05_normal_width_replay_keeps_cjk_visible() {
        let path = "文档/报告/总结.md";
        let output = "中文输出完整保留";
        let messages = vec![
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{
                    "function": {
                        "name": "read_file",
                        "arguments": serde_json::json!({"path": path}).to_string()
                    }
                }]
            }),
            serde_json::json!({"role": "tool", "content": output}),
            serde_json::json!({"role": "tool", "content": "error: 中文错误完整保留"}),
        ];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let rendered = lines.join("\n");
        assert!(rendered.contains(path), "{rendered:?}");
        assert!(rendered.contains(output), "{rendered:?}");
        assert!(rendered.contains("中文错误完整保留"), "{rendered:?}");
        for line in &lines {
            let width = unicode_width::UnicodeWidthStr::width(line.as_str());
            assert!(width <= 80, "line is {width} cols wide at width 80: {line:?}");
        }
    }

    #[test]
    fn fs_p2_g1_c05_shell_tab_normalized_before_clipping_at_width_120() {
        let ascii = "a".repeat(111);
        let command = format!("{ascii}\t中文命令");
        let messages = vec![serde_json::json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "shell",
                    "arguments": serde_json::json!({"command": command}).to_string()
                }
            }]
        })];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 120;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let header = lines
            .iter()
            .find(|line| line.starts_with("● Shell "))
            .expect("shell replay header");
        assert!(!header.contains('\t'), "tab was not normalized: {header:?}");
        assert!(!header.contains('中'), "CJK tail should be clipped at width 120: {header:?}");
        assert!(header.contains(&ascii), "{header:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(header.as_str()),
            120,
            "shell header width at 120 columns: {header:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width20_success_preserves_extra_lines_suffix() {
        let mut content = String::from("preview first line");
        for index in 1..=10 {
            content.push_str(&format!("\nextra {index}"));
        }
        let messages = vec![serde_json::json!({"role": "tool", "content": content})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 20;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.contains("(+10 lines)"))
            .unwrap_or_else(|| panic!("complete suffix missing: {lines:?}"));
        assert_eq!(line, "  └─ pr  (+10 lines)", "{lines:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(line.as_str()),
            20,
            "line does not fit width 20 exactly: {line:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width80_keeps_74_column_result() {
        let payload = "x".repeat(74);
        let messages = vec![serde_json::json!({"role": "tool", "content": payload})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.starts_with("  └─ "))
            .expect("tool replay line");
        assert_eq!(line, &format!("  └─ {payload}"), "{lines:?}");
        assert!(
            unicode_width::UnicodeWidthStr::width(line.as_str()) <= 80,
            "line exceeds width 80: {line:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width18_success_keeps_complete_extra_lines_suffix() {
        let mut content = String::from("preview first line");
        for index in 1..=10 {
            content.push_str(&format!("\nextra {index}"));
        }
        let messages = vec![serde_json::json!({"role": "tool", "content": content})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 18;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.contains("(+10 lines)"))
            .unwrap_or_else(|| panic!("complete suffix missing at width 18: {lines:?}"));
        assert_eq!(line, "  └─   (+10 lines)", "{lines:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(line.as_str()),
            18,
            "line does not fit width 18 exactly: {line:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c05_width80_result_tab_uses_one_space_normalization() {
        let payload = format!("{}\tyz", "x".repeat(71));
        let messages = vec![serde_json::json!({"role": "tool", "content": payload})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.starts_with("  └─ "))
            .expect("tool result replay line");
        assert_eq!(line, &format!("  └─ {} yz", "x".repeat(71)), "{lines:?}");
        assert!(line.ends_with(" yz"), "tab-normalized tail was clipped: {line:?}");
    }

    #[test]
    fn fs_p2_g1_c05_width140_caps_preview_at_120_before_suffix() {
        let first = "p".repeat(120);
        let content = format!("{first}\nextra line");
        let messages = vec![serde_json::json!({"role": "tool", "content": content})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 140;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.contains("(+1 lines)"))
            .unwrap_or_else(|| panic!("extra-lines suffix missing at width 140: {lines:?}"));
        assert_eq!(line, &format!("  └─ {first}  (+1 lines)"), "{lines:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(line.as_str()),
            137,
            "expected 120 preview + suffix + gutter: {line:?}"
        );

        let payload = "q".repeat(200);
        let messages = vec![serde_json::json!({"role": "tool", "content": payload})];
        let mut out = Screen::new(Vec::new(), true);
        out.width = 140;
        show_messages(&mut out, &messages).unwrap();
        let lines = rendered_lines(&out);
        let line = lines
            .iter()
            .find(|line| line.starts_with("  └─ "))
            .expect("single-line replay");
        assert_eq!(line, &format!("  └─ {}", "q".repeat(120)), "{lines:?}");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(line.as_str()),
            125,
            "preview alone must stay capped at 120: {line:?}"
        );
    }

    fn render_history_with_tool_args_at(arguments: &str, color: bool, width: usize) -> String {
        let messages = [serde_json::json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "name": "shell",
                    "arguments": arguments
                }
            }]
        })];
        let mut out = Screen::new(Vec::new(), color);
        out.width = width;
        show_messages(&mut out, &messages).unwrap();
        String::from_utf8(out.writer).unwrap()
    }

    fn render_history_with_tool_args(arguments: &str, color: bool) -> String {
        render_history_with_tool_args_at(arguments, color, 100)
    }

    fn without_emitted_crlf(raw: &str) -> String {
        raw.replace("\r\n", "\n")
    }

    fn has_unintended_control(text: &str) -> bool {
        text.chars().any(|ch| ch.is_control() && ch != '\n')
    }

    #[test]
    fn lyon_replay_cr_25_interior_cr_in_decoded_tool_args_stays_out_of_transcript() {
        let arguments = serde_json::json!({"command": "echo safe\rOVERWRITE"}).to_string();
        for color in [false, true] {
            let raw = render_history_with_tool_args(&arguments, color);
            let normalized = without_emitted_crlf(&raw);
            assert!(
                !normalized.contains('\r'),
                "interior CR in decoded tool arguments reached terminal output (color={color}): {raw:?}"
            );
            assert!(
                normalized.contains("Shell"),
                "historical tool name missing (color={color}): {normalized:?}"
            );
            if !color {
                assert!(
                    normalized.contains("echo safe") && normalized.contains("OVERWRITE"),
                    "decoded preview text lost: {normalized:?}"
                );
            }
        }
    }

    #[test]
    fn lyon_replay_cr_25_interior_cr_in_raw_tool_args_stays_out_of_transcript() {
        let arguments = "echo safe\rOVERWRITE";
        for color in [false, true] {
            let raw = render_history_with_tool_args(arguments, color);
            let normalized = without_emitted_crlf(&raw);
            assert!(
                !normalized.contains('\r'),
                "interior CR from raw fallback tool arguments reached terminal output (color={color}): {raw:?}"
            );
            assert!(
                normalized.contains("Shell"),
                "historical tool name missing (color={color}): {normalized:?}"
            );
            if !color {
                assert!(
                    normalized.contains("echo safe") && normalized.contains("OVERWRITE"),
                    "raw preview text lost: {normalized:?}"
                );
            }
        }
    }

    #[test]
    fn lyon_replay_cr_25_related_controls_are_removed_without_altering_text() {
        let dirty = "echo safe\u{7}\u{8}\u{1b}\u{0}\u{7f}\u{9b}中文🙂done";
        let decoded = serde_json::json!({"command": dirty}).to_string();
        for arguments in [decoded.as_str(), dirty] {
            let raw = render_history_with_tool_args(arguments, false);
            let normalized = without_emitted_crlf(&raw);
            assert!(
                !has_unintended_control(&normalized),
                "control character reached terminal output: {raw:?}"
            );
            assert!(
                normalized.contains("● Shell echo safe中文🙂done"),
                "normal preview text changed while removing controls: {normalized:?}"
            );
        }
    }

    #[test]
    fn lyon_replay_cr_25_control_keeps_emitted_crlf_and_ordinary_controls() {
        let decoded = serde_json::json!({"command": "echo safe"}).to_string();
        for color in [false, true] {
            for arguments in [decoded.as_str(), "echo safe"] {
                let raw = render_history_with_tool_args(arguments, color);
                assert!(
                    raw.contains("\r\n"),
                    "Screen must end rows with emitted CRLF: {raw:?}"
                );
                let normalized = without_emitted_crlf(&raw);
                assert!(
                    !normalized.contains('\r'),
                    "ordinary tool rendering produced a bare CR: {raw:?}"
                );
                assert!(
                    normalized.contains("Shell"),
                    "historical tool name missing: {normalized:?}"
                );
                if !color {
                    assert!(
                        normalized.contains("● Shell echo safe"),
                        "ordinary header rendering changed: {normalized:?}"
                    );
                }
            }
        }
        let tabbed = serde_json::json!({"command": "echo\tsafe"}).to_string();
        let raw = render_history_with_tool_args(&tabbed, false);
        let normalized = without_emitted_crlf(&raw);
        assert!(
            !has_unintended_control(&normalized),
            "tab produced an unintended control: {raw:?}"
        );
        assert!(
            normalized.contains("● Shell echo    safe"),
            "tab normalization changed: {normalized:?}"
        );
        let crlf = serde_json::json!({"command": "echo safe\r\nnext"}).to_string();
        let raw = render_history_with_tool_args(&crlf, false);
        let normalized = without_emitted_crlf(&raw);
        assert!(
            !has_unintended_control(&normalized),
            "argument CRLF produced an unintended control: {raw:?}"
        );
        assert!(
            normalized.contains("● Shell echo safe"),
            "first argument line changed: {normalized:?}"
        );
        assert!(
            !normalized.contains("next"),
            "later argument line leaked into the preview: {normalized:?}"
        );
        let path = serde_json::json!({"path": "文档/报告/总结/超长路径.md"}).to_string();
        let raw = render_history_with_tool_args_at(&path, false, 20);
        let normalized = without_emitted_crlf(&raw);
        assert!(
            !has_unintended_control(&normalized),
            "narrow replay produced an unintended control: {raw:?}"
        );
        for line in normalized.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= 20,
                "narrow replay overflowed width 20: {line:?}"
            );
        }
    }
}

#[cfg(test)]
mod r_ui_p0_1_qa {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[derive(Default)]
    struct TermView {
        visible: String,
        style_open: bool,
        link_open: bool,
    }

    fn parse_terminal(raw: &str) -> std::result::Result<TermView, String> {
        let b = raw.as_bytes();
        let mut i = 0usize;
        let mut view = TermView::default();
        while i < b.len() {
            match b[i] {
                0x1b => match b.get(i + 1).copied() {
                    Some(b'[') => {
                        let mut j = i + 2;
                        while j < b.len() && !(0x40..=0x7e).contains(&b[j]) {
                            if b[j] == 0x1b {
                                return Err(format!(
                                    "ESC interrupted CSI at byte {j} in {raw:?}"
                                ));
                            }
                            j += 1;
                        }
                        if j >= b.len() {
                            return Err(format!("unterminated CSI at end of {raw:?}"));
                        }
                        let params = &raw[i + 2..j];
                        if b[j] == b'm' {
                            let reset = params.is_empty()
                                || params
                                    .split(';')
                                    .all(|part| part.is_empty() || part == "0");
                            view.style_open = !reset;
                        }
                        i = j + 1;
                    }
                    Some(b']') => {
                        let mut j = i + 2;
                        let end = loop {
                            if j >= b.len() {
                                return Err(format!("unterminated OSC at end of {raw:?}"));
                            }
                            if b[j] == 0x07 {
                                break j + 1;
                            }
                            if b[j] == 0x1b {
                                if b.get(j + 1) == Some(&b'\\') {
                                    break j + 2;
                                }
                                return Err(format!(
                                    "ESC interrupted OSC before terminator in {raw:?}"
                                ));
                            }
                            j += 1;
                        };
                        let payload = &raw[i + 2..j];
                        if let Some(rest) = payload.strip_prefix("8;")
                            && let Some((_params, uri)) = rest.split_once(';')
                        {
                            view.link_open = !uri.is_empty();
                        }
                        i = end;
                    }
                    Some(b'7' | b'8' | b'=' | b'>' | b'\\') => {
                        i += 2;
                    }
                    other => {
                        return Err(format!("invalid ESC {other:?} at byte {i} in {raw:?}"));
                    }
                },
                0x0d => i += 1,
                0x0a => {
                    view.visible.push('\n');
                    i += 1;
                }
                c if c < 0x20 => {
                    return Err(format!(
                        "unexpected control 0x{c:02x} at byte {i} in {raw:?}"
                    ));
                }
                _ => {
                    let ch = raw[i..].chars().next().unwrap();
                    view.visible.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
        Ok(view)
    }

    fn parsed(raw: &str) -> TermView {
        parse_terminal(raw).unwrap_or_else(|error| panic!("malformed terminal stream: {error}"))
    }

    fn writer_prefix(out: &Screen<Vec<u8>>) -> String {
        String::from_utf8(out.writer.clone()).expect("writer output is UTF-8")
    }

    #[test]
    fn r_ui_p0_1_exact_width_reset_survives_chunk_boundary_without_naked_m() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 1;
        // Pending tail at the exact right margin from a colored reply chunk.
        let mut reply = Reply { edge: "d\x1b[0m".to_owned(), ..Default::default() };
        reply.write(&mut out, "").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert_eq!(first_view.visible, "\n", "naked text leaked: {first:?}");
        assert!(!first_view.style_open, "torn style left open: {first:?}");
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\nd\n", "naked m leaked: {raw:?}");
        assert!(raw.contains("d\x1b[0m"), "reset torn from glyph: {raw:?}");
    }

    #[test]
    fn r_ui_p0_1_exact_width_osc8_st_link_survives_chunk_boundary() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 10;
        let mut reply = Reply::default();
        reply.write(&mut out, "see [link](https://example.com)").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert!(!first_view.visible.contains('\\'));
        assert_eq!(first_view.visible, "\n  see lin");
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\n  see link\n");
        assert!(raw.contains("\x1b]8;;\x1b\\"), "OSC8 ST close torn: {raw:?}");
        assert!(raw.contains("k\x1b[0m"), "reset torn from link tail: {raw:?}");
        let line = view.visible.lines().find(|l| !l.is_empty()).unwrap();
        assert_eq!(UnicodeWidthStr::width(line), 10, "exact width drifted");
    }

    #[test]
    fn r_ui_p0_1_osc8_bel_pending_edge_survives_write_and_finish() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 1;
        let mut reply = Reply::default();
        let opener = "\x1b]8;;https://example.com\x07";
        let closer = "\x1b]8;;\x07";
        reply.edge = format!("{opener}l{closer}");
        reply.write(&mut out, "").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert_eq!(first_view.visible, "\n");
        assert!(
            !first_view.link_open && !first.contains("]8;"),
            "suspended output leaked an open OSC8 BEL link: {first:?}"
        );
        assert!(
            !first_view.style_open,
            "suspended output leaked open styling: {first:?}"
        );
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\nl\n");
        let resumed = &raw[first.len()..];
        let expected_link = format!("{opener}l{closer}");
        assert!(
            resumed.contains(&expected_link),
            "resume did not emit one complete untorn OSC8 BEL opener/l/closer with intended URL: resumed={resumed:?}, raw={raw:?}"
        );
        assert_eq!(
            raw.matches(opener).count(),
            1,
            "stray OSC8 BEL opener leaked: {raw:?}"
        );
        assert_eq!(
            raw.matches(closer).count(),
            1,
            "stray OSC8 BEL closer leaked: {raw:?}"
        );
        assert!(raw.contains("l\x1b]8;;\x07"), "OSC8 BEL close torn: {raw:?}");
    }

    #[test]
    fn r_ui_p0_1_exact_width_wide_and_combining_graphemes_survive_chunks() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 6;
        let mut reply = Reply::default();
        reply.write(&mut out, "[中文](https://example.com)").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert_eq!(first_view.visible, "\n  中", "wide grapheme split: {first:?}");
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\n  中文\n");
        assert!(raw.contains("文\x1b[0m"), "wide grapheme/reset torn: {raw:?}");
        assert!(raw.contains("\x1b]8;;\x1b\\"), "wide tail OSC torn: {raw:?}");
        let line = view.visible.lines().find(|l| !l.is_empty()).unwrap();
        assert_eq!(UnicodeWidthStr::width(line), 6, "{raw:?}");

        let mut out = Screen::new(Vec::new(), true);
        out.width = 5;
        let mut reply = Reply::default();
        reply.write(&mut out, "x [e\u{301}](https://example.com)").unwrap();
        let first = writer_prefix(&out);
        let first_view = parsed(&first);
        assert_eq!(first_view.visible, "\n  x ", "combining grapheme split: {first:?}");
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\n  x e\u{301}\n");
        assert!(
            raw.contains("e\u{301}\x1b[0m"),
            "combining grapheme/reset torn: {raw:?}"
        );
        assert!(raw.contains("\x1b]8;;\x1b\\"), "combining tail OSC torn: {raw:?}");
        let line = view.visible.lines().find(|l| !l.is_empty()).unwrap();
        assert_eq!(UnicodeWidthStr::width(line), 5, "{raw:?}");
    }

    #[test]
    fn r_ui_p0_1_streaming_holds_flush_once_at_width_neighbors() {
        let chunks = [
            "**粗体** ",
            "[👩\u{200d}💻](https://example.com) ",
            "`代码` e\u{301}",
        ];
        let full: String = chunks.concat();
        for width in [7usize, 8, 9] {
            let mut reference = Screen::new(Vec::new(), true);
            reference.width = width;
            let mut one = Reply::default();
            one.write(&mut reference, &full).unwrap();
            one.finish(&mut reference).unwrap();
            let reference_raw = writer_prefix(&reference);
            let reference_view = parsed(&reference_raw);
            assert!(!reference_view.style_open && !reference_view.link_open, "{reference_raw:?}");
            assert_eq!(reference_view.visible.matches("粗体").count(), 1);
            assert_eq!(reference_view.visible.matches("👩\u{200d}💻").count(), 1);
            assert_eq!(reference_view.visible.matches("代码").count(), 1);
            assert_eq!(reference_view.visible.matches("e\u{301}").count(), 1);

            let mut out = Screen::new(Vec::new(), true);
            out.set_mode(Mode::Inline);
            out.pinned_dock = false;
            out.width = width;
            out.rows = 24;
            let mut state = State::default();
            let mut reply = Reply::default();
            let mut reply_raw = String::new();
            let mut streamed = String::new();
            for chunk in chunks {
                let before = out.writer.len();
                reply.write(&mut out, chunk).unwrap();
                let slice = String::from_utf8(out.writer[before..].to_vec()).unwrap();
                let view = parsed(&slice);
                assert!(!view.style_open && !view.link_open, "width {width}: {slice:?}");
                streamed.push_str(&view.visible);
                reply_raw.push_str(&slice);
                draw_input_at(&mut out, &mut state, width as u16, 24).unwrap();
                assert!(out.inline_drawn);
                out.restore().unwrap();
            }
            let before = out.writer.len();
            reply.finish(&mut out).unwrap();
            let slice = String::from_utf8(out.writer[before..].to_vec()).unwrap();
            let view = parsed(&slice);
            assert!(!view.style_open && !view.link_open, "width {width}: {slice:?}");
            streamed.push_str(&view.visible);
            reply_raw.push_str(&slice);
            let before_second = out.writer.len();
            reply.finish(&mut out).unwrap();
            assert_eq!(out.writer.len(), before_second, "second finish re-emitted held tail");
            let combined = parsed(&reply_raw);
            assert!(!combined.style_open && !combined.link_open, "{reply_raw:?}");
            assert_eq!(combined.visible, reference_view.visible, "width {width} changed streamed output");
            assert_eq!(streamed, reference_view.visible, "width {width} chunk boundaries split visible text");
            for token in ["粗体", "👩\u{200d}💻", "代码", "e\u{301}"] {
                assert_eq!(streamed.matches(token).count(), 1, "width {width}: {token} duplicated");
            }
        }
        for width in [1usize, 2] {
            let mut out = Screen::new(Vec::new(), true);
            out.width = width;
            let mut reply = Reply::default();
            let opener = "\x1b]8;;https://example.com\x07";
            let closer = "\x1b]8;;\x07";
            reply.edge = format!("{opener}l{closer}");
            reply.write(&mut out, "").unwrap();
            let first = writer_prefix(&out);
            let first_view = parsed(&first);
            assert!(!first_view.style_open && !first_view.link_open, "{first:?}");
            assert_eq!(first_view.visible, if width == 1 { "\n" } else { "\nl" });
            reply.finish(&mut out).unwrap();
            let after = String::from_utf8(out.writer.clone()).unwrap();
            let view = parsed(&after);
            assert!(!view.style_open && !view.link_open, "{after:?}");
            assert_eq!(view.visible, "\nl\n", "width {width}: BEL edge leaked or duplicated");
            assert_eq!(after.matches(opener).count(), 1);
            assert_eq!(after.matches(closer).count(), 1);
            let len = out.writer.len();
            reply.finish(&mut out).unwrap();
            assert_eq!(out.writer.len(), len, "second finish duplicated BEL edge");
        }
    }

    #[test]
    fn r_ui_p0_1_plain_and_nonmargin_controls_keep_streaming_intact() {
        let mut out = Screen::new(Vec::new(), false);
        out.width = 14;
        let mut reply = Reply::default();
        reply.write(&mut out, "hello **world**!").unwrap();
        assert!(reply.edge.is_empty(), "plain edge held: {:?}", reply.edge);
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        assert!(!raw.contains('\x1b'), "plain output gained ANSI: {raw:?}");
        let view = parsed(&raw);
        assert!(!view.style_open && !view.link_open, "{raw:?}");
        assert_eq!(view.visible, "\n  hello world!\n");

        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        let mut reply = Reply::default();
        reply.write(&mut out, "hello **world**!").unwrap();
        let prefix = writer_prefix(&out);
        let view = parsed(&prefix);
        assert!(!view.style_open && !view.link_open, "{prefix:?}");
        assert_eq!(view.visible, "\n  hello world!");
        assert!(
            prefix.contains("world\x1b[0m!"),
            "nonmargin reset was delayed or torn: {prefix:?}"
        );
        assert!(reply.edge.is_empty(), "nonmargin edge held: {:?}", reply.edge);
        reply.write(&mut out, "\n").unwrap();
        reply.finish(&mut out).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        let view = parsed(&raw);
        assert_eq!(view.visible, "\n  hello world!\n");
        assert!(!view.style_open && !view.link_open, "{raw:?}");
    }
}
