    use super::*;

    use crate::terminal::{Action, State};

    use crossterm::event::KeyModifiers;

    use std::io::{Read, Write};

    use std::sync::mpsc;

    use std::time::{Duration, Instant};

mod part2;
#[allow(unused_imports)]
pub(crate) use part2::*;

    pub(crate) fn key(connect: &mut Connect, code: KeyCode) -> Outcome {
        connect.key(KeyEvent::new(code, KeyModifiers::NONE), &mut 0)
    }

    pub(crate) fn ctrl(connect: &mut Connect, code: KeyCode) -> Outcome {
        connect.key(KeyEvent::new(code, KeyModifiers::CONTROL), &mut 0)
    }

    pub(crate) fn enter(connect: &mut Connect) -> Outcome {
        key(connect, KeyCode::Enter)
    }

    pub(crate) fn insert(connect: &mut Connect, text: &str) {
        let mut selected = 0;
        connect.insert(text, &mut selected);
    }

    /// Types `id` at a provider step and confirms the row whose key it is, so a
    /// query that also matches a neighbour still lands on the wanted entry.
    pub(crate) fn pick(connect: &mut Connect, id: &str) {
        insert(connect, id);
        let mut selected = connect
            .picker()
            .unwrap()
            .matches()
            .iter()
            .position(|&index| connect.picker.items[index].key == id)
            .unwrap_or(0);
        assert!(
            matches!(
                connect.key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut selected
                ),
                Outcome::Keep
            ),
            "{}",
            connect.notice.clone().unwrap_or_default()
        );
    }

    pub(crate) fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    pub(crate) fn at_key_step(
        runtime: &tokio::runtime::Runtime,
        provider: &str,
        base: Option<&str>,
    ) -> Connect {
        let mut connect = Connect::start(runtime.handle().clone());
        pick(&mut connect, provider);
        assert_eq!(connect.step, Step::Base);
        if let Some(base) = base {
            ctrl(&mut connect, KeyCode::Char('u'));
            insert(&mut connect, base);
        }
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "{}",
            connect.notice.clone().unwrap_or_default()
        );
        assert_eq!(connect.step, Step::Key);
        connect
    }

    pub(crate) fn settle(connect: &mut Connect) -> Polled {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match connect.poll() {
                Some(polled) => break polled,
                None => assert!(Instant::now() < deadline, "discovery never finished"),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(crate) fn rows(connect: &Connect) -> Vec<(String, String)> {
        connect
            .picker()
            .map(|picker| {
                picker
                    .matches()
                    .into_iter()
                    .map(|index| {
                        let choice = &picker.items[index];
                        (choice.label.clone(), choice.note.clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    pub(crate) fn wizard_prompts_follow_the_interface_language() {
        let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        let entries = rows(&connect);
        assert!(
            entries
                .iter()
                .any(|(label, _)| label == "Ollama (OpenAI-compatible)"),
            "{entries:?}"
        );
        assert!(
            connect
                .hint(&entries, 1, entries.len())
                .starts_with("select provider")
        );
        insert(&mut connect, "ollama");
        assert_eq!(rows(&connect)[0].0, "Ollama (OpenAI-compatible)");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Base,
            "a compatible preset goes straight to the address"
        );
        assert_eq!(
            connect.hint(&[], 1, 0),
            "Base URL · Enter confirm · Ctrl-U clear · Esc cancel"
        );
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "ftp://host/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("invalid Base URL")),
            "{:?}",
            connect.notice
        );
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "http://127.0.0.1:11434/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key);
        assert!(
            connect
                .hint(&[], 1, 0)
                .starts_with("API Key · supports $ENV references ·")
        );
    }

    #[test]
    pub(crate) fn provider_step_filters_prefills_base_url_and_ctrl_u_clears_it() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        assert_eq!(connect.step, Step::Provider);
        assert_eq!(
            connect.picker().unwrap().items.len(),
            profiles::PROVIDERS.len()
        );
        let entries = rows(&connect);
        assert!(
            entries.iter().any(|(label, _)| label == "OpenAI"),
            "the preset list names OpenAI first: {entries:?}"
        );
        assert!(
            connect
                .hint(&entries, 1, entries.len())
                .contains("选择供应商 [1-")
        );
        insert(&mut connect, "OLLA");
        let entries = rows(&connect);
        assert_eq!(
            entries
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["Ollama（OpenAI 兼容）", "Ollama 原生"],
            "search is case-insensitive over labels"
        );
        assert!(
            connect
                .hint(&entries, 1, 2)
                .contains("选择供应商 [OLLA] [1-2/2]")
        );
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('u')),
            Outcome::Keep
        ));
        assert!(connect.picker.query.is_empty());

        let mut selected = 0;
        insert(&mut connect, "ollama");
        assert!(matches!(
            connect.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "http://127.0.0.1:11434/v1");
        assert_eq!(connect.field.cursor, connect.field.text.len());
        let (shown, cursor) = connect.prompt();
        assert_eq!(shown, "http://127.0.0.1:11434/v1");
        assert_eq!(cursor, shown.len());
        assert!(connect.picker().is_none(), "text steps have no list");
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("Base URL") && hint.contains("Esc 取消"),
            "{hint}"
        );

        key(&mut connect, KeyCode::Char('u'));
        assert_eq!(
            connect.field.text, "http://127.0.0.1:11434/v1u",
            "plain u is text"
        );
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('u')),
            Outcome::Keep
        ));
        assert_eq!(connect.field.text, "", "Ctrl-U clears the prefill");
        assert_eq!(connect.field.cursor, 0);
        insert(&mut connect, "http://127.0.0.1:11434/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key, "a loopback address needs no key");
        assert!(connect.field.text.is_empty() && connect.field.cursor == 0);
        assert!(connect.hint(&[], 1, 0).starts_with("API Key · "));
    }

    #[test]
    pub(crate) fn base_url_must_be_a_valid_endpoint() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        pick(&mut connect, "custom");
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "", "custom has no prefill");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        let notice = connect.notice.clone().unwrap();
        assert!(notice.contains("请输入 Base URL"), "{notice}");
        assert!(connect.hint(&[], 1, 0).starts_with(&notice));

        insert(&mut connect, "ftp://host/v1");
        assert!(connect.notice.is_none(), "editing clears the notice");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert!(connect.notice.as_deref().unwrap().contains("无效"));
        key(&mut connect, KeyCode::Backspace);
        assert!(connect.notice.is_none());
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('u')),
            Outcome::Keep
        ));
        assert!(connect.field.text.is_empty());

        insert(&mut connect, "host/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base, "a bare host is not a URL");
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("无效"))
        );
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('u')),
            Outcome::Keep
        ));
        insert(&mut connect, "https://example.org/v1/");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key);
        assert_eq!(
            connect.base, "https://example.org/v1",
            "trailing slash is dropped"
        );
        assert!(!connect.reuse, "nothing is stored for this provider yet");
    }

    #[test]
    pub(crate) fn base_url_loses_a_copied_endpoint_path() {
        let runtime = runtime();
        let connect = at_key_step(
            &runtime,
            "custom",
            Some(" https://example.org/v1/chat/completions/ "),
        );
        assert_eq!(connect.base, "https://example.org/v1");

        let mut connect = Connect::start(runtime.handle().clone());
        pick(&mut connect, "custom");
        insert(&mut connect, "https://example.org/models");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Key,
            "{}",
            connect.notice.clone().unwrap_or_default()
        );
        assert_eq!(connect.base, "https://example.org");
    }

    #[test]
    pub(crate) fn discovery_adopts_the_v1_base_of_a_bare_host() {
        let runtime = runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for (status, body) in [
                ("404 Not Found", ""),
                ("200 OK", r#"{"data":[{"id":"a-model"}]}"#),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut connect = at_key_step(&runtime, "custom", Some(&origin));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        assert!(matches!(settle(&mut connect), Polled::Ready));
        assert_eq!(connect.base, format!("{origin}/v1"));
        assert_eq!(
            connect.pending.as_ref().map(profiles::Pending::base_url),
            Some(format!("{origin}/v1").as_str())
        );
        assert_eq!(rows(&connect)[0].0, "a-model");
        handle.join().unwrap();
    }

    #[test]
    pub(crate) fn grapheme_edits_in_connect_picker_and_field() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        let emoji = "👩‍⚕️";
        insert(&mut connect, &format!("a{emoji}"));
        key(&mut connect, KeyCode::Backspace);
        assert_eq!(connect.prompt().0, "a");

        connect.step = Step::Base;
        insert(&mut connect, &format!("a{emoji}{emoji}z"));
        key(&mut connect, KeyCode::Home);
        key(&mut connect, KeyCode::Right);
        key(&mut connect, KeyCode::Right);
        assert_eq!(connect.field.cursor, 1 + emoji.len());
        let (text, cursor) = connect.prompt();
        let wrapped = crate::terminal::wrap_prompt_lines(&text, cursor, 16, 2, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (0, 5));
        key(&mut connect, KeyCode::Left);
        assert_eq!(connect.field.cursor, 1);
        key(&mut connect, KeyCode::Delete);
        assert_eq!(connect.field.text, format!("a{emoji}z"));
        key(&mut connect, KeyCode::Right);
        key(&mut connect, KeyCode::Backspace);
        assert_eq!((&*connect.field.text, connect.field.cursor), ("az", 1));

        connect.field = Field::new("👩⚕️");
        key(&mut connect, KeyCode::Left);
        key(&mut connect, KeyCode::Char('\u{200d}'));
        assert_eq!((&*connect.field.text, connect.field.cursor), (emoji, emoji.len()));
    }

    #[test]
    pub(crate) fn key_step_masks_input_and_escape_cancels_every_step() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        assert!(matches!(key(&mut connect, KeyCode::Esc), Outcome::Cancel));

        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "custom");
        enter(&mut connect);
        assert!(matches!(key(&mut connect, KeyCode::Esc), Outcome::Cancel));
        assert!(connect.job.is_none(), "nothing leaves without Enter");

        let mut connect = at_key_step(&runtime, "custom", Some("https://example.org/v1"));
        insert(&mut connect, "sk-live-secret");
        let (shown, cursor) = connect.prompt();
        assert_eq!(shown, "••••••••••••••");
        assert_eq!(cursor, shown.len());
        assert!(!shown.contains("secret"));
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("API Key") && hint.contains("留空则不发送"),
            "{hint}"
        );
        key(&mut connect, KeyCode::Left);
        key(&mut connect, KeyCode::Left);
        let (shown, cursor) = connect.prompt();
        assert_eq!(cursor, shown.len() - 2 * "•".len());
        key(&mut connect, KeyCode::Backspace);
        key(&mut connect, KeyCode::Delete);
        assert_eq!(connect.field.text, "sk-live-sect");
        assert_eq!(connect.prompt().0, "•".repeat("sk-live-sect".len()));
        key(&mut connect, KeyCode::Home);
        key(&mut connect, KeyCode::Char('$'));
        assert_eq!(connect.field.text, "$sk-live-sect");
        insert(&mut connect, "\x1b\n\r\t");
        assert_eq!(
            connect.field.text, "$sk-live-sect",
            "control codes never enter the key"
        );
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('c')),
            Outcome::Cancel
        ));

        let mut connect = at_key_step(&runtime, "ollama-openai", None);
        insert(&mut connect, "$MOCK_TOKEN");
        assert_eq!(connect.prompt().0, "•••••••••••");
        assert!(matches!(key(&mut connect, KeyCode::Esc), Outcome::Cancel));
    }

    #[test]
    pub(crate) fn invalid_key_is_reported_without_echoing_it() {
        let runtime = runtime();
        let mut connect = at_key_step(&runtime, "custom", Some("http://example.org/v1"));
        insert(&mut connect, "secret-with-\u{7f}?no");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Key,
            "a remote HTTP address cannot take a key"
        );
        assert_eq!(
            connect.field.text, "secret-with-?no",
            "the input stays editable, minus control codes"
        );
        assert_eq!(connect.field.cursor, connect.field.text.len());
        let notice = connect.notice.clone().unwrap();
        assert!(!notice.contains("secret-with"), "{notice}");
        assert!(!connect.hint(&[], 1, 0).contains("secret-with"));
        assert!(connect.job.is_none());

        let mut connect = at_key_step(&runtime, "ollama-openai", None);
        insert(&mut connect, "$NOT_A_VALID_NAME-1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key);
        assert!(connect.job.is_none());
        assert!(connect.notice.is_some());
    }

    #[test]
    pub(crate) fn failed_discovery_leaves_manual_entry_available() {
        let runtime = runtime();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut connect = at_key_step(
            &runtime,
            "custom",
            Some(&format!("http://127.0.0.1:{port}/v1")),
        );
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "an empty key is allowed"
        );
        assert_eq!(connect.step, Step::Discover);
        assert!(
            connect.field.text.is_empty(),
            "the key moved into the pending profile"
        );
        assert!(connect.discovering());
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.starts_with("发现模型中 ") && hint.ends_with("Esc 取消"),
            "{hint}"
        );
        assert!(matches!(
            key(&mut connect, KeyCode::Char('x')),
            Outcome::Keep
        ));
        assert!(matches!(
            connect.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut 0),
            Outcome::Keep
        ));
        assert_eq!(
            connect.step,
            Step::Discover,
            "typing during discovery is ignored"
        );

        let Polled::Failed(error) = settle(&mut connect) else {
            panic!("a closed port must fail");
        };
        assert!(!error.is_empty() && !error.contains("127.0.0.1"), "{error}");
        assert!(!connect.discovering());
        assert_eq!(connect.step, Step::Model);
        assert!(connect.failed && connect.picker().unwrap().items.is_empty());
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("未发现模型")
                && hint.contains("输入模型 ID")
                && hint.contains("Esc 取消"),
            "{hint}"
        );
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "an empty ID saves nothing"
        );
        insert(&mut connect, " manual/model ");
        assert!(
            connect
                .hint(&[], 1, 0)
                .starts_with("未发现模型 [ manual/model ]")
        );
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("manual/model"));
        assert!(
            connect.pending.is_some(),
            "a manual ID still saves after a failure"
        );
    }

    #[test]
    pub(crate) fn connect_rejects_leading_slash_model_id_and_keeps_middle_slash() {
        let runtime = runtime();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut connect = at_key_step(
            &runtime,
            "custom",
            Some(&format!("http://127.0.0.1:{port}/v1")),
        );
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        let Polled::Failed(_) = settle(&mut connect) else {
            panic!("expected failed discovery");
        };
        insert(&mut connect, "/mo");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(connect.chosen.is_none(), "slash command must not be saved as model id");
        let notice = connect.notice.as_deref().unwrap_or_default();
        assert!(notice.contains("不能以 / 开头"), "expected slash notice, got {notice:?}");

        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "deepseek-ai/DeepSeek-R1");
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("deepseek-ai/DeepSeek-R1"));
    }

    #[test]
    pub(crate) fn connect_discovery_auth_401_403_shows_clear_auth_hint() {
        assert!(is_discovery_auth_error("model list HTTP status 401"));
        assert!(is_discovery_auth_error("model list HTTP status 403"));
        assert!(!is_discovery_auth_error("model list HTTP status 404"));
        assert!(!is_discovery_auth_error("model list HTTP status 500"));

        for status in ["401 Unauthorized", "403 Forbidden"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
            let server = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            let runtime = runtime();
            let mut connect = at_key_step(
                &runtime,
                "custom",
                Some(&format!("http://127.0.0.1:{}/v1", addr.port())),
            );
            assert!(matches!(enter(&mut connect), Outcome::Keep));
            let Polled::Failed(error) = settle(&mut connect) else {
                panic!("expected auth failure for {status}");
            };
            let _ = server.join();
            assert!(is_discovery_auth_error(&error), "unexpected error: {error}");
            assert!(connect.auth_failed, "auth_failed must be set for {status}");
            let hint = connect.hint(&[], 1, 0);
            assert!(
                hint.contains("鉴权失败：API Key 无效或与接口地址不匹配，按 Esc 返回重填"),
                "hint for {status}: {hint}"
            );
        }
    }

    #[test]
    pub(crate) fn tri18_ctrl_s_on_overlong_model_id_keeps_notice_until_edit() {
        let runtime = runtime();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut connect = at_key_step(
            &runtime,
            "custom",
            Some(&format!("http://127.0.0.1:{port}/v1")),
        );
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        let Polled::Failed(_) = settle(&mut connect) else {
            panic!("a closed port must fail");
        };
        assert_eq!(connect.step, Step::Model);
        assert!(connect.notice.is_none());

        insert(&mut connect, &"x".repeat(MODEL_ID_LIMIT + 1));
        assert!(connect.notice.is_none());
        assert!(matches!(ctrl(&mut connect, KeyCode::Char('s')), Outcome::Keep));
        assert!(connect.chosen.is_none(), "an overlong ID must not save");
        let notice = connect.notice.as_deref().unwrap_or_default();
        assert!(
            notice.contains(&MODEL_ID_LIMIT.to_string()) && !notice.is_empty(),
            "Ctrl+S must keep the overlong notice: {notice:?}"
        );

        key(&mut connect, KeyCode::Backspace);
        assert!(
            connect.notice.is_none(),
            "editing clears the notice"
        );
        assert_eq!(connect.picker.query.len(), MODEL_ID_LIMIT);
    }

    #[test]
    pub(crate) fn escape_during_discovery_aborts_the_request() {
        let runtime = runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let mut connect = at_key_step(&runtime, "custom", Some(&base));
        let (started, began) = mpsc::channel();
        let (closed, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "the client closed before sending the request");
                request.extend_from_slice(&chunk[..read]);
            }
            assert!(
                request.starts_with(b"GET /v1/models HTTP/1.1"),
                "{request:?}"
            );
            assert!(
                request.windows(13).all(|w| w != b"authorization"),
                "{request:?}"
            );
            started.send(()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let eof = stream
                .read(&mut chunk)
                .map(|read| read == 0)
                .unwrap_or(false);
            closed.send(eof).unwrap();
        });
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        assert!(connect.poll().is_none(), "the server never answers");
        began.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(key(&mut connect, KeyCode::Esc), Outcome::Cancel));
        drop(connect);
        assert!(
            finished.recv_timeout(Duration::from_secs(10)).unwrap(),
            "the server must observe the socket close"
        );
    }

    #[test]
    pub(crate) fn highlighted_model_wins_on_enter_while_ctrl_s_uses_raw_input() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        connect.step = Step::Model;
        connect.picker = Picker::models(&["mini".into(), "mini-preview".into()]);
        insert(&mut connect, "mini");
        assert!(matches!(connect.choose(0), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("mini"));
        assert!(matches!(connect.choose(1), Outcome::Save));
        assert_eq!(
            connect.chosen.as_deref(),
            Some("mini-preview"),
            "Enter saves the highlighted model even when the query also matches another model exactly"
        );
        insert(&mut connect, "-pre");
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('s')),
            Outcome::Save
        ));
        assert_eq!(connect.chosen.as_deref(), Some("mini-pre"));
    }

    #[test]
    pub(crate) fn model_list_is_searchable_and_enter_saves_the_selection() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        connect.step = Step::Model;
        connect.picker = Picker::models(&["b-model".to_owned(), "a-model".to_owned()]);
        let mut selected = 0;
        connect.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut selected,
        );
        assert_eq!(selected, 1);
        let entries = rows(&connect);
        assert_eq!(entries[1].0, "a-model");
        assert!(
            connect
                .hint(&entries, 1, 2)
                .contains("选择模型 [1-2/2] ↑↓ 选择 · Enter 保存")
        );
        assert!(connect.hint(&entries, 1, 2).contains("直接输入模型 ID"));
        insert(&mut connect, "B");
        assert_eq!(rows(&connect)[0].0, "b-model");
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("b-model"));
        connect.insert("zz", &mut selected);
        assert!(rows(&connect).is_empty());
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("无匹配") && hint.contains("输入模型 ID"),
            "{hint}"
        );
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(
            connect.chosen.as_deref(),
            Some("Bzz"),
            "the query is saved exactly as typed"
        );
        connect.insert(&"x".repeat(MODEL_ID_LIMIT + 1), &mut selected);
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(connect.notice.as_deref().unwrap().contains("模型 ID"));
        assert_eq!(
            connect.chosen.as_deref(),
            Some("Bzz"),
            "a rejected ID keeps the last choice"
        );
    }

    #[test]
    pub(crate) fn wizard_state_stays_out_of_draft_history_and_renders_masked() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = State {
            connect: Some(Connect::start(runtime.handle().clone())),
            ..State::default()
        };
        state.insert("ollama-opena");
        assert!(state.draft.is_empty() && state.candidates().is_empty() && state.menu().is_none());
        assert_eq!(
            state.entries().len(),
            1,
            "the provider list replaces the menu"
        );
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::None
        ));
        state.insert("/connect secret");
        assert!(state.draft.is_empty(), "typing never reaches the draft");
        assert!(state.history.is_empty());
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::None
        ));
        assert_eq!(state.connect.as_ref().unwrap().step, Step::Key);
        state.insert("mock-secret");
        assert!(state.entries().is_empty(), "text steps have no rows");

        let mut out = crate::terminal::Screen::new(Vec::new(), false);
        crate::terminal::plain_input(&mut out, &mut state).unwrap();
        let text = String::from_utf8(out.writer).unwrap();
        assert!(
            text.contains("•••••••••••") && !text.contains("mock-secret"),
            "{text:?}"
        );
        assert!(
            text.contains("API Key") && text.ends_with("› •••••••••••"),
            "{text:?}"
        );
        let mut out = crate::terminal::Screen::new(Vec::new(), true);
        crate::terminal::draw_input_row(&mut out, &mut state).unwrap();
        let text = String::from_utf8_lossy(&out.writer).into_owned();
        assert!(
            text.contains("•••••••••••") && !text.contains("mock-secret"),
            "{text:?}"
        );
        assert!(
            text.contains("API Key") && !text.contains("就绪"),
            "{text:?}"
        );

        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE)),
            Action::None
        ));
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            Action::None
        ));
        assert!(state.connect.is_some());
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Action::None
        ));
        assert!(state.connect.is_none() && state.selected == 0);
        assert!(state.entries().is_empty() && state.history.is_empty());
        state.insert("/help");
        assert_eq!(state.draft, "/help", "the draft works again after cancel");

        state.connect = Some(Connect::start(runtime.handle().clone()));
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::None
        ));
        assert!(state.connect.is_none(), "Ctrl+C cancels instead of exiting");
        state.insert("x");
        assert_eq!(state.draft, "/helpx", "the draft survives the wizard");

        let mut state = State {
            connect: Some(Connect::start(runtime.handle().clone())),
            ..State::default()
        };
        state.insert("custom-nativ");
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.connect.as_ref().unwrap().step, Step::Protocol);
        state.insert("chat");
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.connect.as_ref().unwrap().step, Step::Base);
        state.insert("http://127.0.0.1:11434/v1");
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.connect.as_ref().unwrap().step, Step::Key);
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Action::None
        ));
        assert!(
            state.connect.is_none(),
            "Esc leaves the wizard from every step"
        );
    }

    /// Answers one request on `listener` with `body`, after `check` saw the headers.
    pub(crate) fn serve_once(
        listener: std::net::TcpListener,
        status: &'static str,
        body: String,
        check: impl FnOnce(&str) + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            check(std::str::from_utf8(&request).unwrap());
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        })
    }

    /// A port nothing listens on, for a discovery that must fail.
    pub(crate) fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    pub(crate) fn step_key(
        connect: &mut Connect,
        code: KeyCode,
        modifiers: KeyModifiers,
        selected: &mut usize,
    ) -> Outcome {
        connect.key(KeyEvent::new(code, modifiers), selected)
    }

    #[test]
    pub(crate) fn native_presets_ask_for_a_key_and_list_with_their_own_headers() {
        let runtime = runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = serve_once(
            listener,
            "200 OK",
            r#"{"data":[{"id":"claude-sonnet-4-5"}],"has_more":false}"#.to_owned(),
            |request| {
                assert!(request.starts_with("GET /v1/models HTTP/1.1"), "{request}");
                let lower = request.to_ascii_lowercase();
                assert!(
                    lower.contains("\nx-api-key: sk-ant-fixture\r\n"),
                    "{request}"
                );
                assert!(lower.contains("\nanthropic-version: "), "{request}");
                assert!(!lower.contains("authorization"), "{request}");
                assert!(lower.contains("accept: application/json"), "{request}");
            },
        );
        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "anthropic");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "https://api.anthropic.com/v1");
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, &format!("{origin}/v1/messages"));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Key,
            "a preset with a pinned protocol asks for nothing between the address and the key"
        );
        assert_eq!(connect.base, format!("{origin}/v1/messages"));
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.starts_with("API Key · ") && hint.contains("留空则不发送"),
            "{hint}"
        );
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "an empty key stays"
        );
        assert_eq!(connect.step, Step::Key);
        assert!(connect.job.is_none());
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("此协议需要 API Key")),
            "{:?}",
            connect.notice
        );
        insert(&mut connect, "sk-ant-fixture");
        assert_eq!(connect.prompt().0, "•".repeat("sk-ant-fixture".len()));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        assert!(connect.hint(&[], 1, 0).starts_with("发现模型中 "));
        assert!(matches!(settle(&mut connect), Polled::Ready));
        assert_eq!(rows(&connect)[0].0, "claude-sonnet-4-5");
        assert_eq!(
            connect.pending.as_ref().map(profiles::Pending::api),
            Some(Api::Anthropic)
        );
        handle.join().unwrap();
    }

    #[test]
    pub(crate) fn azure_presets_require_https_then_version_auth_and_a_deployment() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        let mut selected = 0;
        insert(&mut connect, "azure-responses");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "", "the resource address is the user's");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        let notice = connect.notice.clone().unwrap();
        assert!(
            notice.contains("请输入 Base URL") && notice.contains("openai.azure.com"),
            "{notice}"
        );
        insert(&mut connect, "http://res.openai.azure.com");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("Base URL 无效")),
            "a key only travels over HTTPS"
        );
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "https://res.openai.azure.com/");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Version);
        assert_eq!(connect.base, "https://res.openai.azure.com");
        assert!(
            connect
                .hint(&[], 1, 0)
                .contains("留空用默认 2025-03-01-preview")
        );
        insert(&mut connect, "2024/10/01");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Version);
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("API 版本无效"))
        );
        assert_eq!(connect.field.text, "2024/10/01", "the input stays editable");
        ctrl(&mut connect, KeyCode::Char('u'));
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "an empty field keeps the default"
        );
        assert_eq!(connect.step, Step::Auth);
        assert_eq!(
            rows(&connect)
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["api-key", "bearer"]
        );
        let entries = rows(&connect);
        assert!(connect.hint(&entries, 1, 2).starts_with("认证方式 [1-2/2]"));
        assert!(connect.options.api_version.is_none());
        // bearer: the key step takes the token, and it is required.
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Down,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Key);
        assert!(connect.hint(&[], 1, 0).starts_with("API Key · "));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(connect.job.is_none());
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("此协议需要 API Key"))
        );
        insert(&mut connect, "azure-fixture-key");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Model,
            "Azure has no listing: the deployment is typed"
        );
        assert!(connect.manual && connect.job.is_none() && connect.pending.is_some());
        assert_eq!(connect.options.auth, Some(wire::AuthMode::Bearer));
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("部署名") && hint.contains("Esc 取消"),
            "{hint}"
        );
        insert(&mut connect, "dep/loy");
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "a deployment never carries a slash"
        );
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("模型 ID 对此协议无效"))
        );
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
                &mut selected
            ),
            Outcome::Keep
        ));
        insert(&mut connect, "gpt-4o");
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("gpt-4o"));

        // The chat preset defaults to the chat version and the api-key auth.
        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "azure");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        insert(&mut connect, "https://res.openai.azure.com");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Version);
        assert!(connect.hint(&[], 1, 0).contains("留空用默认 2024-10-21"));
        insert(&mut connect, "2025-01-01-preview");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Auth);
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Key, "api-key is the first choice");
        insert(&mut connect, "k");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Model);
        assert_eq!(
            connect.options.api_version.as_deref(),
            Some("2025-01-01-preview")
        );
        assert_eq!(connect.options.auth, Some(wire::AuthMode::ApiKey));
        assert_eq!(
            connect.pending.as_ref().map(profiles::Pending::api),
            Some(Api::Azure)
        );
    }
