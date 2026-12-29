use super::*;
const WIDTHS: [usize; 15] = [1,20,40,58,59,60,75,76,80,89,90,119,120,160,240];

fn render(src: &str, width: usize, color: bool, step: usize) -> String {
    let mut md = Markdown::default();
    let mut out = String::new();
    let mut start = 0;
    for (n, (i, _)) in src.char_indices().enumerate() {
        if i > 0 && n % step == 0 {
            out += &md.push(&src[start..i], color, width);
            start = i;
        }
    }
    out += &md.push(&src[start..], color, width);
    out + &md.finish(width)
}

#[test]
fn pinned_dock_and_live_task_panel_render_cleanly() {
    let mut out = Screen::new(Vec::new(), true);
    out.set_mode(Mode::Inline);
    out.pinned_dock = true;
    out.width = 80;
    out.rows = 24;
    let mut state = State {
        live: true,
        idle: "business-gpt-6.3-astra · high · ~ · auto".into(),
        ..State::default()
    };
    state.task_progress(&Update::TasksUpdated {
        tasks: vec![
            serde_json::json!({"status":"completed","text":"步骤一：调研代码"}),
            serde_json::json!({"status":"in_progress","text":"步骤二：修复 Dock"}),
            serde_json::json!({"status":"pending","text":"步骤三：跑全量回归"}),
        ],
        done: 1,
    });
    let panel = state.task_panel_lines(79, 7, true);
    assert_eq!(panel.len(), 4);
    assert!(strip_ansi_line(&panel[0]).contains("任务清单 · 1/3"));
    assert!(strip_ansi_line(&panel[1]).contains("✓ 步骤一：调研代码"));
    assert!(strip_ansi_line(&panel[2]).contains("▸ 步骤二：修复 Dock"));
    assert!(strip_ansi_line(&panel[3]).contains("○ 步骤三：跑全量回归"));

    // Short terminal (max_rows=3) with 4 steps where step 3 is in_progress MUST keep
    // the active `▸` step visible instead of truncating from the bottom.
    state.task_progress(&Update::TasksUpdated {
        tasks: vec![
            serde_json::json!({"status":"completed","text":"步骤一"}),
            serde_json::json!({"status":"completed","text":"步骤二"}),
            serde_json::json!({"status":"in_progress","text":"步骤三：当前执行"}),
            serde_json::json!({"status":"pending","text":"步骤四"}),
        ],
        done: 2,
    });
    let short_panel = state.task_panel_lines(79, 3, true);
    assert!(short_panel.len() <= 3, "exceeded max_rows=3: {short_panel:?}");
    assert!(
        short_panel.iter().any(|l| strip_ansi_line(l).contains("▸ 步骤三：当前执行")),
        "short terminal truncated active step: {short_panel:?}"
    );

    // AGY-style ephemeral clear: finishing a turn at 2/4 MUST unconditionally clear
    // the floating checklist so stale rows never hang above the prompt.
    let mut peer = SessionPeer::None;
    peer.finish_turn(&mut state, Vec::new());
    assert!(state.task_steps.is_empty() && state.checklist.is_empty() && !state.turn_active);

    // Re-populate for DECSTBM frame assertion below.
    state.task_progress(&Update::TasksUpdated {
        tasks: vec![
            serde_json::json!({"status":"completed","text":"步骤一：调研代码"}),
            serde_json::json!({"status":"in_progress","text":"步骤二：修复 Dock"}),
            serde_json::json!({"status":"pending","text":"步骤三：跑全量回归"}),
        ],
        done: 1,
    });

    draw_input_at(&mut out, &mut state, 80, 24).unwrap();
    let raw = String::from_utf8(out.writer).unwrap();
    assert!(raw.contains("\x1b[?2026h") && raw.contains("\x1b[?2026l"), "missing DEC 2026 sync");
    // 4 task panel rows + 3 footer rows = 7 dock rows -> scroll region 1..17
    assert!(raw.contains("\x1b[1;17r"), "missing primary-screen DECSTBM: {raw:?}");
    // Status bar locked strictly to physical bottom row 24 (1-indexed)
    assert!(raw.contains("\x1b[24;1H"), "status bar not pinned to row 24: {raw:?}");
    assert!(strip_ansi_line(&raw).contains("任务清单 · 1/3"));
    assert_eq!(state.menu_rows, 4);
}

#[test]
fn banner_dock_status_and_model_cursor() {
    let mut state = State::default();
    state.task_progress(&Update::TasksUpdated {
        tasks: vec![serde_json::json!({"status":"in_progress","text":"检查 👩‍💻"})], done: 0,
    });
    let choice = || crate::profiles::ModelChoice { key: "p/中文".into(), profile: "p".into(), model: "中文".into(), ..Default::default() };
    assert_eq!(profile_picker(vec![choice(), choice()], None, None).items.len(), 1);
    for w in WIDTHS {
        for color in [true, false] {
            for sigil in [true, false] {
                let b = crate::render::banner(w, sigil, false, color, &"/目录🙂".repeat(40), "模型", "plan");
                for line in b.lines() { assert!(strip_ansi_line(line).width() <= w, "{w} {line}"); }
            }
            for row in [state.input_divider(w, color), State::default().input_divider(w, color), status_line("中文🙂", "就绪", w)] {
                assert!(strip_ansi_line(&row).width() <= w, "{row}");
            }
            for (label, selected) in [("中文🙂", true), ("abc", false)] {
                let (row, cells) = format_profile_row(label, "meta", selected, 10, color, Theme::Default, w);
                let row = strip_ansi_line(&row);
                assert_eq!(row.width(), cells);
                assert!(cells <= w);
                if w >= 20 {
                    assert_eq!(row.starts_with("› "), selected);
                    assert_eq!(row.split_once("meta").unwrap().0.width(), 14);
                }
            }
        }
    }
}

#[test]
fn stream_copy_and_wrap() {
    let shell = "printf '%s' \\\n  'copied'";
    let alerts = ["NOTE", "TIP", "IMPORTANT", "WARNING", "CAUTION"];
    let mut src = format!("# 标题\n---\n> quoted\n>\n```sh\n{shell}\n```\n- **粗体含 `code`**\nabcdefgh\tZ  \n[链接](https://example.com/m)\n");
    for a in alerts { src += &format!("> [!{a}] 注意\n"); }
    src += "| 名称 | 值 |\n| --- | ---: |\n| `a|b|c` | 123 |\n| 甲🙂 | 4 |\n";
    for w in WIDTHS {
        for color in [false, true] {
            let whole = render(&src, w, color, usize::MAX);
            for step in [1, 3, 11, 29] { assert_eq!(render(&src, w, color, step), whole); }
            let plain = strip_ansi_line(&whole);
            assert!(!plain.contains(['│', '`', '*', '\t', '\x1b']));
            for part in [shell, "abcdefgh  Z", "链接", "a|b|c", "甲🙂"] {
                assert_eq!(plain.matches(part).count(), 1, "{w} {plain}");
            }
            let joined: String = plain.split_whitespace().collect();
            assert_eq!(joined.matches("粗体含code").count(), 1);
            for a in alerts { assert_eq!(plain.matches(a).count(), 1); }
            assert_eq!(whole.matches("\x1b]8;").count(), if color { 2 } else { 0 });
            for line in whole.lines() {
                let text = strip_ansi_line(line);
                assert!(!text.ends_with(' '), "{text:?}");
                let (rows, starts) = line_rows(line, w);
                assert_eq!(rows, line_row_count(&text, w));
                for (i, &start) in starts.iter().enumerate() {
                    let row = strip_ansi_line(&line[start..starts.get(i+1).copied().unwrap_or(line.len())]);
                    assert!(row.width() <= w || (w == 1 && row.graphemes(true).count() == 1), "{w} {row}");
                }
            }
        }
    }
    #[cfg(unix)]
    assert_eq!(std::process::Command::new("sh").args(["-c",shell]).output().unwrap().stdout, b"copied");
}

#[test]
fn eight_columns_and_numeric_alignment() {
    let table = "|A|B|C|D|E|F|G|USD|\n|---|---|---|---|---|---|---|---:|\n|中文|🙂|c|d|e|f|`a|b|c`|123|\n|a|b|c|d|e|f|g|4|\n";
    for w in WIDTHS {
        let text = render(table, w, false, 1);
        if w <= 20 { assert!(text.contains("G: a|b|c") && text.contains("USD: 123"), "{text}"); }
        if w >= 76 {
            let rows: Vec<_> = text.lines().skip(2).map(|r| r.width()).collect();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0], rows[1]);
            assert!(rows[0] < w);
        }
    }
}

#[test]
fn thought_and_partial_tool_identity() {
    let mut out = Screen::new(Vec::new(), true);
    out.expanded = true;
    out.width = 100;
    out.collapse_tools = true;
    let mut reply = Reply::default();
    let mut status = String::new();
    for part in ["**A**", "**B**"] { reply.update(&mut out, Update::Thinking(part.into()), &mut status).unwrap(); }
    reply.finish(&mut out).unwrap();
    for id in ["a", "b"] {
        reply.update(&mut out, Update::ToolStart {call_id: Some(id.into()), name:"shell".into(), title:format!("tool-{id}")}, &mut status).unwrap();
    }
    for id in ["unknown", "b", "a"] {
        reply.update(&mut out, Update::ToolEnd {call_id:Some(id.into()), name:"shell".into(), summary:format!("done-{id}"), status:crate::progress::ToolStatus::Partial, ok:false, elapsed:Default::default(), preview:vec![]}, &mut status).unwrap();
    }
    assert!(reply.active_tools.is_empty());
    reply.finish(&mut out).unwrap();
    let text = || out.lines.iter().cloned().collect::<String>();
    assert!(strip_ansi_line(&text()).contains("Bash(tool-b)"));
    assert!(strip_ansi_line(&text()).contains("A\nB"));
    assert!(text().contains(&crate::render::paint("!", 8, true)));
    toggle_verbose(&mut out).unwrap();
    let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
    assert!(text.find("tool-b").unwrap() < text.find("tool-a").unwrap());
}

fn terminal53_voice_call(
    argument: &str,
    color: bool,
    state: &mut State,
    handle: &tokio::runtime::Handle,
) -> Result<(String, bool, bool)> {
    let mut out = Screen::new(Vec::new(), color);
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        state,
        Path::new("."),
        handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        argument,
        color,
    )?;
    let output = String::from_utf8(out.writer.clone()).unwrap_or_default();
    Ok((output, rec.is_some(), install.task.is_some()))
}

fn terminal53_wait_install(rt: &tokio::runtime::Runtime, install: &VoiceInstall) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if install.task.as_ref().is_none_or(tokio::task::JoinHandle::is_finished) {
            return;
        }
        rt.block_on(async { tokio::task::yield_now().await });
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("background voice install task did not finish");
}

fn voice_child_dirs(root: &Path) {
    for dir in [
        root.join("config/lyon-rust"),
        root.join("appdata/lyon-rust"),
        root.join("data"),
        root.join("cache"),
        root.join("state"),
        root.join("home"),
        root.join("localappdata"),
        root.join("tmp"),
        root.join("emptybin"),
    ] {
        let _ = std::fs::create_dir_all(dir);
    }
}

fn voice_child_command(test_name: &str, marker: &str, root: &Path, empty_path: bool) -> Result<std::process::Command> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .arg(test_name)
        .env(marker, root)
        .env("HOME", root.join("home"))
        .env("USERPROFILE", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("APPDATA", root.join("appdata"))
        .env("LOCALAPPDATA", root.join("localappdata"))
        .env("TMPDIR", root.join("tmp"))
        .env("TEMP", root.join("tmp"))
        .env("TMP", root.join("tmp"))
        .env_remove("LYON_VOICE_URL")
        .env_remove("LYON_VOICE_KEY")
        .env_remove("LYON_VOICE_MODEL")
        .env_remove("LYON_VOICE_LANG")
        .env_remove("LYON_VOICE_BACKEND")
        .env_remove("LYON_VOICE_MIRROR")
        .env_remove("LYON_VOICE_SKIP_GITEE")
        .env_remove("LYON_VOICE_FIXTURE_DIGESTS")
        .env_remove("LYON_TEST_VOICE_MISSING_KEY");
    if empty_path {
        command.env("PATH", root.join("emptybin"));
    }
    Ok(command)
}

fn voice_isolated_child(test_name: &str, marker: &str) -> Result<bool> {
    if std::env::var_os(marker).is_some() {
        return Ok(false);
    }
    let root = std::env::temp_dir().join(format!("lyon-{test_name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    voice_child_dirs(&root);
    let status = voice_child_command(test_name, marker, &root, true)?.status()?;
    let _ = std::fs::remove_dir_all(&root);
    assert!(status.success(), "{test_name} child exited with {status}");
    Ok(true)
}

fn voice_wait(timeout: std::time::Duration, mut ready: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if ready() { return true; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    ready()
}

fn voice_staging(root: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for dir in [root.join("runtime"), root.join("models")] {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(".lyon-voice-staging-") {
                    found.push(entry.path());
                }
            }
        }
    }
    found
}

fn voice_archive(_root: &Path, files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    // In-process fixture: no external tar (or Git Bash tar) on PATH is needed.
    let encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (name, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, name, *bytes)?;
    }
    let encoder = builder.into_inner()?;
    Ok(encoder.finish()?)
}

fn voice_runtime_archive_parts() -> (&'static str, &'static str) {
    if cfg!(windows) {
        (
            "sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts.tar.bz2",
            "sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts",
        )
    } else if cfg!(target_os = "macos") {
        (
            "sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts.tar.bz2",
            "sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts",
        )
    } else if cfg!(target_arch = "aarch64") {
        (
            "sherpa-onnx-v2.0.4-linux-aarch64-shared-no-tts.tar.bz2",
            "sherpa-onnx-v2.0.4-linux-aarch64-shared-no-tts",
        )
    } else {
        (
            "sherpa-onnx-v2.0.4-linux-x64-shared-no-tts.tar.bz2",
            "sherpa-onnx-v2.0.4-linux-x64-shared-no-tts",
        )
    }
}

fn voice_mirror_archives(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let (runtime_archive, runtime_dir) = voice_runtime_archive_parts();
    let exe = if cfg!(windows) { "sherpa-onnx-offline.exe" } else { "sherpa-onnx-offline" };
    let mut runtime_files: Vec<(String, Vec<u8>)> = vec![(
        format!("{runtime_dir}/bin/{exe}"),
        b"fixture-runtime-exe".to_vec(),
    )];
    if cfg!(windows) {
        for name in ["onnxruntime.dll", "onnxruntime_providers_shared.dll"] {
            runtime_files.push((format!("{runtime_dir}/bin/{name}"), b"fixture-bin-dll".to_vec()));
            runtime_files.push((format!("{runtime_dir}/lib/{name}"), b"fixture-lib-dll".to_vec()));
        }
        for name in ["sherpa-onnx-c-api.dll", "sherpa-onnx-cxx-api.dll"] {
            runtime_files.push((format!("{runtime_dir}/lib/{name}"), b"fixture-api-dll".to_vec()));
        }
    } else if cfg!(target_os = "macos") {
        runtime_files.push((
            format!("{runtime_dir}/lib/libonnxruntime.1.17.1.dylib"),
            b"fixture-ort".to_vec(),
        ));
        runtime_files.push((
            format!("{runtime_dir}/lib/libsherpa-onnx-c-api.dylib"),
            b"fixture-api".to_vec(),
        ));
    } else {
        runtime_files.push((
            format!("{runtime_dir}/lib/libonnxruntime.so.1.17.1"),
            b"fixture-ort".to_vec(),
        ));
        runtime_files.push((
            format!("{runtime_dir}/lib/libsherpa-onnx-c-api.so"),
            b"fixture-api".to_vec(),
        ));
    }
    let refs: Vec<(&str, &[u8])> = runtime_files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    let runtime = voice_archive(root, &refs)?;

    let spec = crate::voice::find_native_spec("sensevoice-small").unwrap();
    let model_dir = spec.extracted_dir;
    let model_files: Vec<(String, Vec<u8>)> = vec![
        (format!("{model_dir}/model.int8.onnx"), b"fixture-model".to_vec()),
        (format!("{model_dir}/tokens.txt"), b"fixture-tokens".to_vec()),
    ];
    let refs: Vec<(&str, &[u8])> = model_files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    let model = voice_archive(root, &refs)?;
    let archives = vec![
        (runtime_archive.to_owned(), runtime),
        (spec.archive_name.to_owned(), model),
    ];
    // The test binary pins these fixture archives by their real digest (see
    // `pinned_digest`); production keeps the released digest.
    let digests = root.join("fixture-digests");
    std::fs::create_dir_all(&digests)?;
    for (name, body) in &archives {
        std::fs::write(digests.join(format!("{name}.sha256")), format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(body)))?;
    }
    Ok(archives)
}

/// A loopback HTTP proxy that closes every connection, for children whose
/// provisioning must fail without waiting on the real GitHub sources: the
/// child's `HTTPS_PROXY` points here, so each GitHub attempt is refused at
/// once instead of burning the connect timeout, while `NO_PROXY` keeps the
/// test's own loopback servers direct.
fn voice_refusing_proxy() -> Result<(String, std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>)> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => drop(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    Ok((format!("http://{address}"), stop, handle))
}

/// Points the child's HTTP stack at `proxy` while keeping loopback direct.
fn voice_child_proxy(command: &mut std::process::Command, proxy: &str) {
    for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "https_proxy", "http_proxy", "all_proxy"] {
        command.env(name, proxy);
    }
    command.env("NO_PROXY", "127.0.0.1,localhost");
    command.env("no_proxy", "127.0.0.1,localhost");
}

fn voice_loopback_mirror(
    root: &Path,
    hold_mid_transfer: bool,
) -> Result<(String, std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>)> {
    use std::io::{Read, Write};
    let archives = std::sync::Arc::new(voice_mirror_archives(root)?);
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                    let mut buffer = [0u8; 4096];
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]);
                    let path = request
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .trim_start_matches('/');
                    if let Some((_, body)) = archives.iter().find(|(name, _)| name == path) {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.flush();
                        if hold_mid_transfer && body.len() > 1 {
                            let _ = stream.write_all(&body[..1]);
                            let _ = stream.flush();
                            let started = std::time::Instant::now();
                            while !stop_thread.load(std::sync::atomic::Ordering::SeqCst)
                                && started.elapsed() < std::time::Duration::from_secs(15)
                            {
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                        } else {
                            let _ = stream.write_all(body);
                        }
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Ok((format!("http://{address}"), stop, handle))
}


fn terminal53_install_voice_fixture(model_id: &str) -> Result<()> {
    // Mirror the released archive layout (acceptance/win-runtime59.txt):
    // a top-level directory holding bin/sherpa-onnx-offline(.exe) plus the
    // shared runtime dependencies in bin/ and lib/.
    let voice_dir = crate::voice::voice_data_dir();
    let runtime_root = if cfg!(windows) {
        voice_dir.join("runtime/sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts")
    } else {
        voice_dir.join("runtime/sherpa-onnx-v2.0.4-fixture")
    };
    let runtime_bin = runtime_root.join("bin");
    let runtime_lib = runtime_root.join("lib");
    std::fs::create_dir_all(&runtime_bin)?;
    std::fs::create_dir_all(&runtime_lib)?;
    let exe = if cfg!(windows) { "sherpa-onnx-offline.exe" } else { "sherpa-onnx-offline" };
    std::fs::write(runtime_bin.join(exe), b"fixture-runtime-exe")?;
    if cfg!(windows) {
        std::fs::write(runtime_bin.join("onnxruntime.dll"), b"fixture-runtime-lib")?;
        std::fs::write(runtime_lib.join("onnxruntime.dll"), b"fixture-runtime-lib")?;
        std::fs::write(runtime_lib.join("sherpa-onnx-c-api.dll"), b"fixture-runtime-lib")?;
        std::fs::write(runtime_lib.join("sherpa-onnx-cxx-api.dll"), b"fixture-runtime-lib")?;
    } else if cfg!(target_os = "macos") {
        std::fs::write(runtime_lib.join("libonnxruntime.dylib"), b"fixture-runtime-lib")?;
        std::fs::write(runtime_lib.join("libsherpa-onnx-c-api.dylib"), b"fixture-runtime-lib")?;
    } else {
        std::fs::write(runtime_lib.join("libonnxruntime.so"), b"fixture-runtime-lib")?;
        std::fs::write(runtime_lib.join("libsherpa-onnx-c-api.so"), b"fixture-runtime-lib")?;
    }
    let spec = crate::voice::find_native_spec(model_id).expect("known native model");
    let dir = voice_dir.join("models").join(spec.id);
    std::fs::create_dir_all(&dir)?;
    if spec.kind == "sensevoice" {
        std::fs::write(dir.join("model.int8.onnx"), b"fixture-model")?;
        std::fs::write(dir.join("tokens.txt"), b"fixture-tokens")?;
    } else {
        std::fs::write(dir.join("encoder.onnx"), b"fixture-encoder")?;
        std::fs::write(dir.join("decoder.onnx"), b"fixture-decoder")?;
        std::fs::write(dir.join("tokens.txt"), b"fixture-tokens")?;
    }
    assert!(
        voice_native_ready(model_id),
        "fixture for {model_id} must be genuinely ready with runtime and dependency files"
    );
    Ok(())
}

fn write_voice_profile(name: &str, base_url: &str, model: &str) -> Result<()> {
    let path = crate::profiles::config_path()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    let body = serde_json::json!({
        "default": name,
        "profiles": { name: {"base_url": base_url, "model": model} }
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&body)?)?;
    assert!(
        crate::profiles::resolve_spec(name, None).is_ok(),
        "saved external profile fixture must resolve"
    );
    Ok(())
}

// Run the real picker, async install completion and atomic save in a private home.
fn tri51_fixture(test: impl FnOnce(&tokio::runtime::Runtime, &Path) -> Result<()>) -> Result<()> {
    let thread = std::thread::current();
    let name = thread.name().expect("named test");
    let marker = "LYON_TEST_TRI51";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-{}-{}", name.rsplit("::").next().unwrap(), std::process::id()));
        std::fs::create_dir(&root)?;
        voice_child_dirs(&root);
        let mut cmd = voice_child_command(name, marker, &root, true)?;
        if name.ends_with("runtime_key_not_persisted") {
            cmd.env("LYON_VOICE_KEY", "runtime-fixture").env("LYON_VOICE_URL", "https://runtime.invalid");
        }
        let result = cmd.args(["--exact", "--color=never"]).output();
        std::fs::remove_dir_all(&root)?;
        let result = result?;
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success() && output.contains("test result: ok. 1 passed;"), "{output}{}", String::from_utf8_lossy(&result.stderr));
        return Ok(());
    }
    let config = crate::voice::config_path().unwrap();
    std::fs::create_dir_all(config.parent().unwrap())?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    test(&rt, &config)
}

fn tri51_previous() -> crate::voice::VoiceConfig {
    crate::voice::VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), autosend: true, ..Default::default() }
}

fn tri51_complete(rt: &tokio::runtime::Runtime, ok: bool) -> Result<String> {
    let dir = crate::voice::voice_data_dir();
    let mut install = VoiceInstall::default();
    let result = if ok { Ok((dir.clone(), dir.clone(), dir)) } else { Err("fixture-download-error".into()) };
    install.start_test(rt.handle(), crate::voice::BUILTIN_MODEL_ID, result);
    terminal53_wait_install(rt, &install);
    let mut out = Screen::new(Vec::new(), true);
    assert!(poll_voice_install(&mut out, &mut install, rt.handle())?);
    let path = crate::voice::config_path().unwrap();
    let before = std::fs::metadata(&path).ok().map(|m| m.modified().unwrap());
    assert!(!poll_voice_install(&mut out, &mut install, rt.handle())?);
    assert_eq!(before, std::fs::metadata(&path).ok().map(|m| m.modified().unwrap()));
    Ok(String::from_utf8(out.writer)?)
}

fn tri51_command(rt: &tokio::runtime::Runtime, cmd: &str) -> Result<String> {
    let mut install = VoiceInstall::default();
    let text = terminal53_voice_install_call(cmd, &mut State::default(), rt.handle(), &mut install)?;
    assert!(install.pending().is_none(), "unexpected download: {text}");
    Ok(text)
}

#[test]
fn tri51_first_time_failed_install_says_no_model_selected() -> Result<()> {
    tri51_fixture(|rt, path| {
        let text = tri51_complete(rt, false)?;
        // V3: there is no model menu any more; the single built-in candidate is simply not ready.
        assert!(text.contains("下载失败") && text.contains("未就绪") && !text.contains('✓') && !path.exists(), "{text}");
        Ok(())
    })
}

#[test]
fn tri51_configured_user_failure_keeps_naming_active_model() -> Result<()> {
    tri51_fixture(|rt, _| {
        terminal53_install_voice_fixture("sensevoice-small")?;
        tri51_previous().save()?;
        let text = tri51_complete(rt, false)?;
        assert!(text.contains("已保留原有语音配置：本地(sensevoice-small)") && text.contains("fixture-download-error"), "{text}");
        Ok(())
    })
}

#[test]
fn tri51_use_local_failed_install_keeps_previous_model() -> Result<()> {
    tri51_fixture(|rt, path| {
        tri51_previous().save()?;
        let before = std::fs::read(path)?;
        assert!(tri51_complete(rt, false)?.contains("下载失败"));
        assert_eq!(std::fs::read(path)?, before);
        Ok(())
    })
}

#[cfg(unix)]
fn tri51_block_save(installed_now: bool) -> Result<()> {
    tri51_fixture(|rt, path| {
        tri51_previous().save()?;
        let before = std::fs::read(path)?;
        let link = path.with_extension("hardlink");
        std::fs::hard_link(path, &link)?;
        terminal53_install_voice_fixture("sensevoice-small")?;
        let text = if installed_now { tri51_complete(rt, true)? } else { tri51_command(rt, "use-local sensevoice-small")? };
        if installed_now {
            // The completed install is the one V3 path that saves; a refused save keeps the previous config.
            assert!(text.contains("保存") && text.contains("sensevoice-small") && !text.contains('✓'), "{text}");
        } else {
            // A ready built-in model needs no save at all: a hardlinked config stays untouched.
            assert!(text.contains("已就绪") && !text.contains("保存"), "{text}");
        }
        assert_eq!(std::fs::read(path)?, before);
        assert_eq!(std::fs::read(link)?, before);
        assert_eq!(crate::voice::VoiceConfig::load(), tri51_previous());
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn tri51_use_local_ready_model_save_failure_restores_previous_model() -> Result<()> { tri51_block_save(false) }

#[cfg(unix)]
#[test]
fn tri51_use_local_installed_then_save_failure_restores_previous_model() -> Result<()> { tri51_block_save(true) }

#[test]
fn tri51_use_local_successful_install_saves_once() -> Result<()> {
    tri51_fixture(|rt, _| {
        tri51_previous().save()?;
        let text = tri51_complete(rt, true)?;
        assert_eq!(text.matches('✓').count(), 1, "{text}");
        let saved = crate::voice::VoiceConfig::load();
        assert!(saved.autosend && saved.native_model == crate::voice::BUILTIN_MODEL_ID);
        Ok(())
    })
}

#[test]
fn tri51_use_local_installed_model_switches_without_download() -> Result<()> {
    tri51_fixture(|rt, _| {
        terminal53_install_voice_fixture("sensevoice-small")?;
        crate::voice::VoiceConfig { source: "external".into(), external_profile: "old".into(),
            backend: "external".into(), ..tri51_previous() }.save()?;
        let text = tri51_command(rt, "use-local sensevoice-small")?;
        assert!(text.contains("已就绪") && !text.contains("下载"), "V3: the one built-in model is already installed: {text}");
        let saved = crate::voice::VoiceConfig::load();
        assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", crate::voice::BUILTIN_MODEL_ID));
        assert!(saved.autosend && saved.external_profile.is_empty() && saved.backend == "local");
        Ok(())
    })
}

#[test]
fn tri51_use_local_rejects_unknown_model_without_changes() -> Result<()> {
    tri51_fixture(|rt, path| {
        tri51_previous().save()?;
        let before = std::fs::read(path)?;
        // V3: `use-local <id>` ignores the id and starts ensuring the one built-in model;
        // nothing is selected or saved while it is not ready.
        let mut install = VoiceInstall::default();
        let text = terminal53_voice_install_call("use-local nonexistent", &mut State::default(), rt.handle(), &mut install)?;
        assert!(text.contains("正在后台下载") && text.contains("sensevoice-small") && !text.contains("nonexistent"), "{text}");
        assert!(install.pending() == Some(crate::voice::BUILTIN_MODEL_ID), "the built-in model is the only download target");
        install.cancel();
        assert_eq!(std::fs::read(path)?, before);
        Ok(())
    })
}

#[test]
fn tri51_voice_model_and_use_entries_produce_same_config() -> Result<()> {
    tri51_fixture(|rt, path| {
        terminal53_install_voice_fixture("sensevoice-small")?;
        write_voice_profile("work", "http://127.0.0.1:9/v1", "test-transcribe")?;
        // V3: `/voice model`, `/voice setup`, `/voice install` and `/voice use-local`
        // all lead to the one built-in model; an external profile is never selected.
        let mut first: Option<Vec<u8>> = None;
        for command in ["model sensevoice-small", "model", "setup", "install", "use-local sensevoice-small", "use-local whisper-base"] {
            crate::voice::VoiceConfig { source: "external".into(), external_profile: "work".into(),
                model: "test-transcribe".into(), ..tri51_previous() }.save()?;
            let text = tri51_command(rt, command)?;
            assert!(text.contains("已就绪") && !text.contains("test-transcribe"), "{command}: {text}");
            let saved = crate::voice::VoiceConfig::load();
            assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"), "{command}");
            assert!(saved.external_profile.is_empty() && saved.base_url.is_empty() && saved.autosend, "{command}: external profile must not be selected");                let on_disk = std::fs::read(path)?;
            match &first { None => first = Some(on_disk), Some(expected) => assert_eq!(&on_disk, expected, "{command}") }
        }
        Ok(())
    })
}

#[test]
fn tri51_voice_model_external_target_unresolvable_is_not_found() -> Result<()> {
    tri51_fixture(|rt, path| {
        terminal53_install_voice_fixture("sensevoice-small")?;
        tri51_previous().save()?;
        let before = std::fs::read(path)?;
        // V3: there is no external STT; `use-external` is an unknown subcommand and changes nothing.
        assert!(tri51_command(rt, "use-external missing-profile")?.contains("未知子命令"));
        assert_eq!(std::fs::read(path)?, before);
        // `model <unknown id>` no longer resolves a profile: it ensures the built-in model instead.
        let text = tri51_command(rt, "model missing-profile")?;
        assert!(text.contains("已就绪") && !text.contains("未找到"), "{text}");
        assert_eq!(crate::voice::VoiceConfig::load().native_model, "sensevoice-small");
        Ok(())
    })
}

#[test]
fn tri51_runtime_key_not_persisted() -> Result<()> {
    tri51_fixture(|_, path| {
        // V3: `LYON_VOICE_KEY` / `LYON_VOICE_URL` are legacy switches that no longer
        // route audio anywhere; a runtime credential must still never reach voice.json.
        let mut cfg = crate::voice::VoiceConfig::load();
        assert!(!cfg.external_configured() && cfg.external_profile.is_empty(), "V3 never configures an external route");
        cfg.api_key = "runtime-fixture".into();
        cfg.base_url = "https://runtime.invalid".into();
        cfg.autosend = true;
        cfg.save()?;
        let data = std::fs::read_to_string(path)?;
        assert!(!data.contains("runtime-fixture") && !data.contains("runtime.invalid"), "{data}");
        let saved = crate::voice::VoiceConfig::load();
        assert!(saved.autosend && saved.native_model == crate::voice::BUILTIN_MODEL_ID);
        Ok(())
    })
}

#[test]
fn terminal53_voice_config_ready_states() {
    use crate::voice::VoiceConfig;
    let ready = |id: &str| id == "sensevoice-small";
    // V3: one built-in model, no initial choice, no external route. Readiness is
    // purely "are the sherpa assets of sensevoice-small installed".
    assert!(voice_config_ready_with(&VoiceConfig::default(), ready), "the default config is the built-in model");
    assert!(!voice_config_ready_with(&VoiceConfig::default(), |_| false), "missing runtime/model is not ready");
    let local = VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), ..Default::default() };
    assert!(voice_config_ready_with(&local, ready));
    assert!(!voice_config_ready_with(&local, |_| false), "local without runtime/model is not ready");
    // A legacy whisper id or external profile can never be ready on its own: the
    // production loader rewrites both to the built-in model, and no external
    // resolver is consulted even for a raw external config.
    for legacy in [
        VoiceConfig { source: "local".into(), native_model: "whisper-base".into(), ..Default::default() },
        VoiceConfig { source: "external".into(), external_profile: "work".into(), model: "gpt-4o-transcribe".into(), ..Default::default() },
        VoiceConfig { source: "external".into(), ..Default::default() },
        VoiceConfig { base_url: "http://127.0.0.1:1".into(), ..Default::default() },
    ] {
        let mut normalized = legacy.clone();
        assert!(normalized.normalize_legacy(), "legacy config is rewritten");
        assert!(!voice_config_ready_resolving(&normalized, |_| false, |_| true), "no external route can make V3 ready: {:?}", legacy.source);
        assert!(voice_config_ready_resolving(&normalized, ready, |_| false), "the normalized config is ready through the built-in model");
    }
    let fr_sense = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "fr".into(),
        ..Default::default()
    };
    let effective = crate::voice::preferred_native_model_id(&fr_sense);
    assert_eq!(effective, "sensevoice-small", "V3: fr no longer falls back to Whisper");
    assert!(
        voice_config_ready_resolving(&fr_sense, ready, |_| false),
        "fr is ready through the built-in model"
    );
}

#[test]
fn terminal53_voice_config_picker_lists_builtins_and_connect_option() {
    use crate::voice::VoiceConfig;
    let cfg = VoiceConfig { source: "external".into(), external_profile: "work".into(), ..Default::default() };
    let picker = voice_config_picker(&cfg, Some(crate::voice::BUILTIN_MODEL_ID));
    assert_eq!(picker.kind, Pick::Setting("/voice", "语音模型配置"));
    assert_eq!(picker.items.len(), 1, "V3: exactly one entry, the built-in model");
    let item = &picker.items[0];
    assert_eq!(item.key, format!("setup {}", crate::voice::BUILTIN_MODEL_ID));
    assert!(item.label.contains("sensevoice-small") && item.label.contains("后台下载中"), "{:?}", item.label);
    assert!(item.note.contains("MiB"), "{:?}", item.note);
    assert!(!picker.items.iter().any(|c| c.key.contains("use-external") || c.key.contains("use-local")), "V3 has no model menu");
    let mut out = Screen::new(Vec::new(), false);
    let mut state = State::default();
    show_voice_config(&mut out, &mut state, &cfg, Some(crate::voice::BUILTIN_MODEL_ID), false).unwrap();
    let text = String::from_utf8(out.writer.clone()).unwrap();
    for needle in ["sensevoice-small", "内置离线语音模型（固定一个，无需选择）", "后台正在下载内置语音模型", "语音源固定为内置本地模型"] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    for gone in ["whisper-base", "whisper-turbo", "use-external", "use-local", "外部语音模型（来自 /connect）"] {
        assert!(!text.contains(gone), "{gone} must be gone: {text}");
    }
}

#[test]
fn terminal53_voice_bare_command_only_opens_config() -> Result<()> {
    if voice_isolated_child("terminal53_voice_bare_command_only_opens_config", "LYON_TEST_TERMINAL53_CFG")? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let ready_local = VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), ..Default::default() };
    assert!(voice_config_ready(&ready_local), "the nonempty fixture with runtime dependencies makes local ready");
    assert!(voice_config_ready(&VoiceConfig::default()), "V3: a fresh config resolves to the installed built-in model");
    let external = VoiceConfig {
        source: "external".into(),
        external_profile: "work".into(),
        model: "gpt-4o-transcribe".into(),
        ..Default::default()
    };
    // V3: an external profile is never a voice route; the loader rewrites it to the built-in model.
    let mut normalized = external.clone();
    assert!(normalized.normalize_legacy() && !normalized.external_configured(), "external config is rewritten");
    let cases: [(&str, Option<VoiceConfig>); 3] = [
        ("first", None),
        ("local", Some(ready_local.clone())),
        ("external", Some(external)),
    ];
    for (name, cfg) in cases {
        match &cfg {
            Some(cfg) => cfg.save()?,
            None => {
                let _ = std::fs::remove_file(&config);
            }
        }
        // V3 rewrites legacy external routes on load; start from the normalized file.
        let _ = VoiceConfig::load();
        let before = std::fs::read(&config).ok();
        // When SenseVoice-Small is already installed, bare `/voice` goes directly to recording
        // (no picker opened, no download triggered); `/voice config` and `/voice status` display config.
        let mut state = State { live: true, ..Default::default() };
        let (_, recording, downloading) = terminal53_voice_call("", true, &mut state, &handle)?;
        assert!(!recording && !downloading, "{name}: bare /voice neither records nor downloads without a capture backend");
        assert!(state.picker.is_none(), "{name}: ready bare /voice starts capture directly instead of opening picker");
        assert_eq!(std::fs::read(&config).ok(), before, "{name}: config untouched");

        let mut cfg_view = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("config", false, &mut cfg_view, &handle)?;
        assert!(!recording && !downloading && cfg_view.picker.is_none(), "{name}");
        assert!(text.contains("sensevoice-small") && text.contains("语音配置"), "{name}: {text}");
        assert!(!text.contains("use-external") && !text.contains("外部语音模型（来自 /connect）"), "{name}: {text}");
        let mut snapshot = State { snapshot: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("", true, &mut snapshot, &handle)?;
        assert!(!recording && !downloading && snapshot.picker.is_none(), "{name}: snapshot");
        assert!(text.contains("只读"), "{name}: {text}");
        assert_eq!(std::fs::read(&config).ok(), before, "{name}: snapshot config untouched");

        // V3: the built-in model is installed, so capture is attempted (no capture backend
        // in the test child) instead of opening configuration.
        let mut state = State { live: true, ..Default::default() };
        let (_, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
        assert!(!recording && !downloading, "{name}: record neither records nor downloads without a capture backend");
        assert!(state.picker.is_none(), "{name}: record does not prompt configuration while the built-in model is installed");
        assert_eq!(std::fs::read(&config).ok(), before, "{name}: record leaves config untouched");
    }

    // A removed built-in model is the only unready state in V3: bare `/voice` opens the
    // picker showing the download state and `record` is gated on configuration.
    std::fs::remove_dir_all(crate::voice::native_model_dir(crate::voice::BUILTIN_MODEL_ID).expect("fixture model dir"))?;
    assert!(!voice_config_ready(&ready_local), "removed built-in model is not ready");
    ready_local.save()?;
    let before = std::fs::read(&config).ok();
    let mut state = State { live: true, ..Default::default() };
    let (_, recording, downloading) = terminal53_voice_call("", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "failed: bare /voice neither records nor downloads");
    let picker = state.picker.as_ref().expect("failed: bare /voice opens the config picker");
    assert_eq!(picker.items.len(), 1);
    assert!(picker.items[0].label.contains("未安装"), "{:?}", picker.items[0].label);
    assert_eq!(std::fs::read(&config).ok(), before, "failed: config untouched");
    let mut state = State { live: true, ..Default::default() };
    let (_, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "failed: record does not start or download when unready");
    assert!(state.picker.is_some(), "failed: record prompts configuration when unready");
    assert_eq!(std::fs::read(&config).ok(), before, "failed: record leaves config untouched");

    // Reinstalling the built-in model makes `/voice model` and capture ready again.
    terminal53_install_voice_fixture("sensevoice-small")?;
    assert!(voice_config_ready(&ready_local), "reinstalled built-in model is ready");
    let mut help = State::default();
    let (text, recording, downloading) = terminal53_voice_call("help", false, &mut help, &handle)?;
    assert!(!recording && !downloading);
    assert!(text.contains("Alt+V / F8") && text.contains("/voice live"), "{text}");
    let mut model = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("model", true, &mut model, &handle)?;
    assert!(!recording && !downloading, "/voice model neither records nor downloads");
    assert!(model.picker.is_none() && text.contains("已就绪"), "V3: /voice model ensures the built-in model and reports status: {text}");

    // A stale external profile is no longer a blocker: the loader normalizes it to the
    // built-in model, which is installed here, so capture is attempted without a picker.
    let _ = std::fs::remove_file(crate::profiles::config_path()?);
    let stale_external = VoiceConfig {
        source: "external".into(),
        external_profile: "work".into(),
        model: "gpt-4o-transcribe".into(),
        ..Default::default()
    };
    stale_external.save()?;
    let mut stale = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut stale, &handle)?;
    assert!(!downloading && stale.picker.is_none(), "stale external route no longer opens configuration: {text}");
    assert!(!text.contains("开始语音录音"), "{text}");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"), "stale external config is rewritten to the built-in model");
    let _ = recording;
    // Alt+V and F8 route to the record path; a genuinely ready local fixture passes readiness.
    let f8 = KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE);
    let alt_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
    let plain_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE);
    assert!(voice_record_shortcut(&f8) && voice_record_shortcut(&alt_v));
    assert!(!voice_record_shortcut(&plain_v));
    let ready_local = VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), ..Default::default() };
    assert!(voice_config_ready(&ready_local), "the ready fixture must pass the capture readiness check");
    ready_local.save()?;
    let mut ready = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut ready, &handle)?;
    assert!(!downloading && ready.picker.is_none(), "ready config routes the shortcut to capture instead of configuration: {text}");
    assert!(!text.contains("尚未配置语音模型") && !text.contains("语音配置："), "{text}");
    let _ = recording;
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_bare_command_during_transcription_opens_picker_and_keeps_job() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_bare_command_during_transcription_opens_picker_and_keeps_job",
        "LYON_TEST_TERMINAL53_PENDING25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    // V3: the only picker entry is the built-in model; install it so the selection
    // reports ready instead of starting a network download in the test child.
    terminal53_install_voice_fixture("sensevoice-small")?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        ..Default::default()
    };
    old.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let waiting = gate.clone();
    let mut stt: Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>> = Some(handle.spawn(async move {
        waiting.notified().await;
        Ok(crate::voice::TranscriptionResult {
            text: "late".into(),
            raw_text: "late".into(),
            detected_language: "en".into(),
            backend_used: "test".into(),
            audio_ms: 0,
            stt_ms: 0,
            polished: false,
            notice: None,
        })
    }));
    assert!(!stt.as_ref().unwrap().is_finished(), "transcription is active");
    let mut rec = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    let mut state = State { live: true, ..Default::default() };
    let mut out = Screen::new(Vec::new(), true);
    handle_voice_local(
        &mut out,
        &mut state,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "",
        true,
    )?;
    let picker = state
        .picker
        .as_ref()
        .expect("bare /voice opens the picker during active transcription");
    assert_eq!(picker.kind, Pick::Setting("/voice", "语音模型配置"));
    assert!(
        stt.is_some() && !stt.as_ref().unwrap().is_finished(),
        "opening the picker must not interrupt the active transcription"
    );

    // Snapshot restriction stays first: no picker and no interruption.
    let mut snapshot = State { snapshot: true, ..Default::default() };
    let mut out = Screen::new(Vec::new(), true);
    handle_voice_local(
        &mut out,
        &mut snapshot,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "",
        true,
    )?;
    assert!(snapshot.picker.is_none(), "snapshot view stays read-only");
    assert!(String::from_utf8_lossy(&out.writer).contains("只读"));
    assert!(
        stt.is_some() && !stt.as_ref().unwrap().is_finished(),
        "snapshot command must not interrupt the active transcription"
    );

    // Selecting the built-in model from the open picker still works while transcription is running.
    let (command, text) = terminal53_dispatch_voice_picker(
        &mut state,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert!(text.contains("已就绪") && text.contains("sensevoice-small"), "V3: the single entry reports the built-in model ready: {text}");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));
    assert!(saved.external_profile.is_empty(), "no external profile is selected");
    assert!(
        stt.is_some() && !stt.as_ref().unwrap().is_finished(),
        "choosing a new voice config must not interrupt the active transcription"
    );
    assert_eq!(state.draft, "", "picker selection with no draft leaves it empty");
    assert_eq!(state.history.last().map(String::as_str), Some("/voice setup sensevoice-small"));
    if let Some(task) = stt.take() {
        task.abort();
    }
    drop(gate);
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_install_rolls_back_and_ignores_stale_completion() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_install_rolls_back_and_ignores_stale_completion",
        "LYON_TEST_TERMINAL53_INSTALL",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let fake = std::path::PathBuf::from("/tmp/lyon-terminal53-fake-model");

    // Failure preserves the previous usable configuration.
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "ja".into(),
        autosend: true,
        ..Default::default()
    };
    old.save()?;
    let before = std::fs::read(&config)?;
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Err("模拟全部源失败".into()));
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    assert_eq!(std::fs::read(&config)?, before, "failure keeps the old config file");
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(text.contains("下载失败") && text.contains("已保留原有语音配置") && text.contains("输入 /voice"), "{text}");

    // Failure with no old config saves no failed choice: no voice.json is written.
    let _ = std::fs::remove_file(&config);
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Err("模拟失败".into()));
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    assert!(!config.exists() || !voice_config_ready(&VoiceConfig::load()), "no failed selection is saved");
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(text.contains("下载失败") && (text.contains("已保留原有语音配置") || text.contains("尚未配置语音模型")), "{text}");
    let mut state = State { live: true, ..Default::default() };
    let (_, recording, downloading) = terminal53_voice_call("", true, &mut state, &handle)?;
    assert!(state.picker.is_some() && !recording && !downloading, "returns to selection");

    // Success commits only after install, preserving settings edited while waiting.
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "zh".into(),
        ..Default::default()
    };
    old.save()?;
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
    let mut edited = VoiceConfig::load();
    edited.language = "en".into();
    edited.autosend = true;
    edited.save()?;
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let saved = VoiceConfig::load();
    assert_eq!(
        (saved.source.as_str(), saved.native_model.as_str(), saved.language.as_str(), saved.autosend),
        ("local", "sensevoice-small", "en", true),
        "the selection commits after install without clobbering other edits"
    );
    assert!(String::from_utf8(out.writer.clone()).unwrap().contains("已就绪"));

    // A stale completion cannot overwrite a newer selection: only the newest task's
    // generation publishes.
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    let old_dir = std::path::PathBuf::from("/tmp/lyon-voice-stale-fixture");
    install.start_test(&handle, "sensevoice-small", Ok((old_dir.clone(), old_dir.clone(), old_dir)));
    terminal53_wait_install(&rt, &install);
    install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(text.contains("/tmp/lyon-terminal53-fake-model") && !text.contains("lyon-voice-stale-fixture"), "old task never overwrites the new one: {text}");
    assert_eq!(VoiceConfig::load().native_model, "sensevoice-small");

    // A cancelled task (Esc) discards even a finished old result.
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
    terminal53_wait_install(&rt, &install);
    install.cancel();
    let before = std::fs::read(&config)?;
    let mut out = Screen::new(Vec::new(), true);
    assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
    assert_eq!(std::fs::read(&config)?, before, "cancelled task does not save");
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_local_selection_matches_preferred_model() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_local_selection_matches_preferred_model",
        "LYON_TEST_VOICE_PREFERRED25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    assert!(voice_native_ready("sensevoice-small"));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "fr".into(),
        ..Default::default()
    };
    cfg.save()?;
    let effective = crate::voice::preferred_native_model_id(&cfg).to_owned();
    assert_eq!(effective, "sensevoice-small", "V3: fr uses the built-in model, no Whisper fallback");
    assert!(voice_config_ready(&cfg), "the effective preferred model fixture is ready");

    // Selecting under fr commits nothing new but reports the effective (built-in) model.
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("use-local sensevoice-small", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "a ready effective model must not start a download: {text}");
    assert!(
        text.contains(&format!("[{effective}]")) && text.contains("已就绪"),
        "local selection reports the effective preferred model: {text}"
    );
    let saved = VoiceConfig::load();
    assert_eq!(saved.native_model, effective, "saved local selection matches effective preferred model");
    assert_eq!(saved.language, "fr");
    assert!(voice_config_ready(&saved));

    // Install success while language is fr must also publish the effective preferred model.
    let fake = std::path::PathBuf::from("/tmp/lyon-voice-pref-fixture");
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let saved = VoiceConfig::load();
    assert_eq!(saved.native_model, effective, "install success normalizes to effective preferred model");
    assert!(voice_config_ready(&saved));
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        text.contains(&format!("[{effective}]")) && text.contains("已就绪"),
        "install success reports the effective preferred model: {text}"
    );

    // V3 has a single built-in model, so there is no non-effective model to mismatch; a
    // completion naming the built-in model always publishes it.
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_install_switches_to_saved_external_profile() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_install_switches_to_saved_external_profile",
        "LYON_TEST_VOICE_ROLLBACK25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "fr".into(),
        ..Default::default()
    };
    old.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let fake = std::path::PathBuf::from("/tmp/lyon-voice-rollback-fixture");
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut install = VoiceInstall::default();
    install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
    assert_eq!(install.pending(), Some("sensevoice-small"), "controlled local install is in flight");
    assert!(!install.task.as_ref().unwrap().is_finished());

    // V3: `use-external` is an unknown subcommand. It neither cancels the in-flight
    // built-in install nor changes the saved configuration.
    let mut out = Screen::new(Vec::new(), true);
    let mut state = State { live: true, ..Default::default() };
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    handle_voice_local(
        &mut out,
        &mut state,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "use-external work",
        true,
    )?;
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(text.contains("未知子命令") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"), "an unknown subcommand leaves the in-flight install alone");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"), "config untouched");
    assert!(saved.external_profile.is_empty() && saved.base_url.is_empty());

    // The still-valid local task publishes normally after release. `notify_one` stores a
    // permit when the worker has not yet parked the task on `notified()`, so the release
    // cannot be lost to scheduling order the way `notify_waiters` (no stored permit) can.
    gate.notify_one();
    terminal53_wait_install(&rt, &install);
    let mut out = Screen::new(Vec::new(), true);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"), "completed install publishes the built-in model");
    let before = std::fs::read(&config)?;

    // A stale completion carrying the old generation must not overwrite the saved config.
    let stale_generation = install.generation.wrapping_sub(1);
    let fake_task = fake.clone();
    install.target = Some("sensevoice-small".into());
    install.task = Some(handle.spawn(async move {
        (stale_generation, "sensevoice-small".into(), Ok((fake_task.clone(), fake_task.clone(), fake_task)))
    }));
    terminal53_wait_install(&rt, &install);
    let mut out = Screen::new(Vec::new(), true);
    assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
    assert_eq!(std::fs::read(&config)?, before, "stale completion leaves config untouched");
    rt.shutdown_background();
    Ok(())
}

fn terminal53_voice_install_call(
    argument: &str,
    state: &mut State,
    handle: &tokio::runtime::Handle,
    install: &mut VoiceInstall,
) -> Result<String> {
    terminal53_voice_install_call_active(argument, state, handle, install, None)
}

fn terminal53_voice_install_call_active(
    argument: &str,
    state: &mut State,
    handle: &tokio::runtime::Handle,
    install: &mut VoiceInstall,
    active_model: Option<crate::model::Model>,
) -> Result<String> {
    let mut out = Screen::new(Vec::new(), true);
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    handle_voice_local(
        &mut out,
        state,
        Path::new("."),
        handle,
        active_model,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        install,
        false,
        argument,
        true,
    )?;
    Ok(String::from_utf8(out.writer.clone()).unwrap_or_default())
}

fn terminal53_dispatch_voice_picker(
    state: &mut State,
    picker_key: &str,
    handle: &tokio::runtime::Handle,
    active_model: Option<crate::model::Model>,
    root: &Path,
) -> Result<(String, String)> {
    let picker = state.picker.as_ref().expect("voice picker is open");
    assert!(picker.query.is_empty(), "picker query is empty for direct selection");
    let choice = picker
        .items
        .iter()
        .position(|item| item.key == picker_key)
        .unwrap_or_else(|| panic!("picker choice {picker_key} is available"));
    state.selected = choice;
    let Action::Preview(command) = state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) else {
        panic!("selecting a voice choice previews its command");
    };
    let argument = match state.resolve(&command) {
        Resolved::Builtin(Command::Local("/voice"), argument) => argument.to_owned(),
        _ => panic!("picker command {command} resolves through /voice"),
    };
    let mut out = Screen::new(Vec::new(), true);
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        state,
        root,
        handle,
        active_model,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        &argument,
        true,
    )?;
    Ok((command, String::from_utf8(out.writer.clone()).unwrap_or_default()))
}

#[test]
fn terminal53_voice_production_transfer_switches_to_saved_external() -> Result<()> {
    let marker = "LYON_TEST_VOICE_PRODUCTION25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-voice-production-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let (mirror, stop, server) = voice_loopback_mirror(&root, true)?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_production_transfer_switches_to_saved_external",
                marker,
                &root,
                false,
            )?;
            command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1").env("LYON_VOICE_FIXTURE_DIGESTS", root.join("fixture-digests"));
            command.status()?
        };
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "production downloader child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "auto".into(),
        ..Default::default()
    };
    old.save()?;
    assert!(!voice_native_ready("sensevoice-small"), "no preinstalled runtime or model");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    let text = terminal53_voice_install_call("use-local sensevoice-small", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载本地原生语音小模型"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"), "production downloader started via /voice");
    let voice_dir = crate::voice::voice_data_dir();
    assert!(
        voice_wait(std::time::Duration::from_secs(10), || {
            voice_staging(&voice_dir).iter().any(|dir| {
                std::fs::metadata(dir.join("download.tar.bz2")).is_ok_and(|meta| meta.len() > 0)
            })
        }),
        "loopback production download did not start transferring: {:?}",
        voice_staging(&voice_dir)
    );
    // V3: `use-external` is an unknown subcommand; it must neither cancel the real
    // downloader nor touch the configuration while the transfer is in flight.
    let before = std::fs::read(&config)?;
    let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"), "unknown subcommand leaves the production install running");
    assert_eq!(std::fs::read(&config)?, before, "config untouched");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));
    assert!(saved.external_profile.is_empty() && saved.model == crate::voice::BUILTIN_MODEL_ID);

    // The user aborts the download with Esc; nothing is published and no staging is left.
    install.cancel();
    assert!(
        voice_wait(std::time::Duration::from_secs(5), || voice_staging(&voice_dir).is_empty()),
        "aborted production download left staging behind: {:?}",
        voice_staging(&voice_dir)
    );
    assert!(!voice_native_ready("sensevoice-small"), "aborted transfer must not publish a local model");
    let mut out = Screen::new(Vec::new(), true);
    assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert_eq!(std::fs::read(&config)?, before, "cancelled install cannot overwrite the config");
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_production_install_completes_then_switches_external() -> Result<()> {
    let marker = "LYON_TEST_VOICE_PRODUCTION_DONE25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-voice-production-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_production_install_completes_then_switches_external",
                marker,
                &root,
                false,
            )?;
            command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1").env("LYON_VOICE_FIXTURE_DIGESTS", root.join("fixture-digests"));
            command.status()?
        };
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "production downloader child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "auto".into(),
        ..Default::default()
    };
    old.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    let text = terminal53_voice_install_call("use-local sensevoice-small", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载本地原生语音小模型"), "{text}");
    assert!(
        voice_wait(std::time::Duration::from_secs(20), || {
            install.task.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
        }),
        "production loopback download/unpack did not finish"
    );
    let voice_dir = crate::voice::voice_data_dir();
    assert!(voice_staging(&voice_dir).is_empty(), "successful install leaves no staging: {:?}", voice_staging(&voice_dir));
    assert!(voice_native_ready("sensevoice-small"), "production archive published the real runtime and model files");
    assert_eq!(VoiceConfig::load().source, "local", "finished task has not been polled yet");
    // V3: `use-external` is an unknown subcommand; the completed built-in install is
    // published normally afterwards.
    let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"), "the completed install is still pending publication");
    let mut out = Screen::new(Vec::new(), true);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let saved = VoiceConfig::load();
    assert_eq!(
        (saved.source.as_str(), saved.native_model.as_str(), saved.external_profile.as_str()),
        ("local", "sensevoice-small", ""),
        "the completed local install publishes the built-in model"
    );
    assert!(voice_config_ready(&saved));
    let before = std::fs::read(&config)?;
    assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
    assert_eq!(std::fs::read(&config)?, before, "a second poll cannot rewrite the config");
    assert!(voice_staging(&voice_dir).is_empty());
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_external_route_validation() -> Result<()> {
    if voice_isolated_child("terminal53_voice_external_route_validation", "LYON_TEST_VOICE_ROUTE25")? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let write_profiles = |profiles: serde_json::Value, default: &str| -> Result<()> {
        let body = serde_json::json!({"default": default, "profiles": profiles});
        std::fs::write(&config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&body)?)?;
        Ok(())
    };
    let work = serde_json::json!({"base_url": "http://127.0.0.1:9/v1", "model": "gpt-4o-transcribe"});
    let fallback = serde_json::json!({"base_url": "http://127.0.0.1:8/v1", "model": "fallback-model"});
    write_profiles(serde_json::json!({"work": work.clone(), "fallback": fallback.clone()}), "fallback")?;
    // V3: an external voice route is metadata only (legacy configs are normalized to
    // the built-in model on load), but stale/malformed saved routes still fail closed.
    let external = VoiceConfig {
        source: "external".into(),
        external_profile: "work".into(),
        model: "gpt-4o-transcribe".into(),
        ..Default::default()
    };
    assert!(crate::voice::voice_external_route_ready(&external));
    assert!(voice_config_ready(&external));

    // Removing the saved work profile while another default exists must not fall back to it.
    write_profiles(serde_json::json!({"fallback": fallback}), "fallback")?;
    assert!(!crate::voice::voice_external_route_ready(&external), "deleted saved work is not ready while default fallback exists");
    assert!(!voice_config_ready(&external));
    external.save()?;
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let text = terminal53_voice_install_call("record", &mut state, &handle, &mut install)?;
    assert!(state.picker.is_some(), "uninstalled built-in model must open configuration before capture: {text}");
    assert!(!text.contains("开始语音录音"), "{text}");
    // The legacy external route was normalized on load: the saved config is the
    // built-in local model and the stale profile is never consulted.
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));
    assert!(saved.external_profile.is_empty() && saved.base_url.is_empty() && saved.api_key.is_empty());
    assert!(!voice_config_ready(&saved), "no fixture installed: capture stays blocked");

    // A malformed saved profile URL is rejected.
    let malformed = serde_json::json!({"base_url": "not a url", "model": "gpt-4o-transcribe"});
    write_profiles(serde_json::json!({"work": malformed}), "work")?;
    assert!(!crate::voice::voice_external_route_ready(&external), "malformed saved profile URL is not ready");
    assert!(!voice_config_ready(&external));
    // A malformed explicit endpoint override is rejected too.
    let bad_url = VoiceConfig { base_url: "not a url".into(), source: "external".into(), ..Default::default() };
    assert!(!crate::voice::voice_external_route_ready(&bad_url), "malformed direct endpoint URL is not ready");
    assert!(!voice_config_ready(&bad_url));
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_external_preflight_preserves_config_and_pending() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_external_preflight_preserves_config_and_pending",
        "LYON_TEST_VOICE_PREFLIGHT25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let profiles = config.with_file_name("profiles.json");
    let write_profiles = |profiles_value: serde_json::Value| -> Result<()> {
        let body = serde_json::json!({
            "default": "chat",
            "last_profile": "chat",
            "profiles": profiles_value
        });
        std::fs::write(&profiles, serde_json::to_vec_pretty(&body)?)?;
        Ok(())
    };
    let chat = serde_json::json!({"base_url": "http://127.0.0.1:1/v1", "model": "chat-model"});
    // `work` is deleted while a chat default exists; no fallback is ever consulted.
    write_profiles(serde_json::json!({"chat": chat.clone()}))?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "auto".into(),
        autosend: true,
        ..Default::default()
    };
    old.save()?;
    let before = std::fs::read(&config)?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let fake = std::path::PathBuf::from("/tmp/lyon-voice-preflight-fixture");
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut install = VoiceInstall::default();
    install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
    assert_eq!(install.pending(), Some("sensevoice-small"));
    assert!(!install.task.as_ref().unwrap().is_finished());

    // V3: `use-external` is an unknown subcommand. It preserves voice.json and the
    // pending built-in install; no external route is resolved or saved.
    let mut state = State { live: true, ..Default::default() };
    let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("已选用") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "unknown use-external preserves voice.json");
    assert_eq!(install.pending(), Some("sensevoice-small"), "unknown use-external preserves the pending install");
    assert!(!install.task.as_ref().unwrap().is_finished(), "pending install was not cancelled");

    // `/voice model <anything>` only ensures the built-in model; it never adopts a saved
    // external profile and never writes voice.json.
    let text = terminal53_voice_install_call("model work", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载") && text.contains("sensevoice-small") && !text.contains("已选用") && !text.contains("/connect"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "`/voice model work` preserves voice.json");
    assert_eq!(install.pending(), Some("sensevoice-small"), "`/voice model work` targets only the built-in model");
    install.cancel();

    // A legacy credential-backed profile stays visible to metadata display but fails
    // the strict preflight when its env var is unset.
    let credential = serde_json::json!({
        "base_url": "http://127.0.0.1:2/v1",
        "model": "gpt-4o-transcribe",
        "key_env": "LYON_TEST_VOICE_MISSING_KEY"
    });
    write_profiles(serde_json::json!({"chat": chat, "cred": credential}))?;
    let cred = VoiceConfig {
        source: "external".into(),
        external_profile: "cred".into(),
        model: "gpt-4o-transcribe".into(),
        ..Default::default()
    };
    assert!(voice_config_ready(&cred), "metadata-only display still sees the saved profile");
    assert!(!crate::voice::voice_external_route_available(&cred), "missing credential fails strict preflight");
    assert!(!voice_capture_ready(&cred, None), "missing credential blocks capture/rearm");
    let text = terminal53_voice_install_call("use-external cred", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("已选用") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "unknown use-external cred preserves voice.json");
    assert!(install.pending().is_none(), "nothing is pending after the cancelled ensure; an unknown subcommand starts nothing");
    let text = terminal53_voice_install_call("model cred", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载") && text.contains("sensevoice-small") && !text.contains("已选用"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "`/voice model cred` preserves voice.json");
    assert_eq!(install.pending(), Some("sensevoice-small"));
    install.cancel();

    // A legacy external config on disk is normalized to the built-in model on load, and
    // capture/live open configuration while that model is absent.
    cred.save()?;
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "capture is blocked while the built-in model is absent: {text}");
    assert!(state.picker.is_some(), "missing built-in model opens configuration before capture: {text}");
    assert!(!text.contains("开始语音录音"), "{text}");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"), "legacy external config normalized on load");
    assert!(saved.external_profile.is_empty() && saved.base_url.is_empty() && saved.api_key.is_empty());
    let normalized = std::fs::read(&config)?;
    let mut live_state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("live on", true, &mut live_state, &handle)?;
    assert!(!recording && !downloading, "continuous voice does not start without the built-in model: {text}");
    assert!(live_state.picker.is_some(), "missing built-in model opens configuration for live mode: {text}");
    assert_eq!(std::fs::read(&config)?, normalized);
    assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)));
    assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT)));
    assert!(!voice_capture_ready_with(&cred, |_| false, |_| false, false));
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_strict_resolution_ignores_chat_default() -> Result<()> {
    let marker = "LYON_TEST_VOICE_STRICT25";
    if voice_isolated_child("terminal53_voice_strict_resolution_ignores_chat_default", marker)? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let key_path = root.join("work-key");
    std::fs::write(&key_path, b"sk-work-fixture\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let profiles = serde_json::json!({
        "default": "chat",
        "last_profile": "chat",
        "last_model": "work/gpt-4o-transcribe",
        "profiles": {
            "chat": {
                "base_url": "http://127.0.0.1:1/v1",
                "model": "gpt-4o-transcribe",
                "key_env": "LYON_TEST_VOICE_MISSING_KEY"
            },
            "work": {
                "base_url": "http://127.0.0.1:2/v1",
                "model": "gpt-4o-transcribe",
                "key_file": key_path.to_string_lossy()
            }
        }
    });
    std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "auto".into(),
        ..Default::default()
    };
    old.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let fake = std::path::PathBuf::from("/tmp/lyon-voice-strict-fixture");
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut install = VoiceInstall::default();
    install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
    // The legacy strict resolver (metadata only in V3) still refuses to reinterpret a
    // stale route through the chat default or the last saved profile/model.
    assert!(crate::voice::voice_resolve_external_route("@work/gpt-4o-transcribe").is_ok(), "explicit qualifier resolves from the saved profile");
    assert!(crate::voice::voice_resolve_external_route("chat").is_err(), "missing chat credential fails closed");
    // V3: `use-external` is an unknown subcommand; it saves nothing and leaves the
    // pending built-in install alone.
    let mut state = State { live: true, ..Default::default() };
    let before = std::fs::read(&config)?;
    let text = terminal53_voice_install_call("use-external work/gpt-4o-transcribe", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("已选用") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "unknown use-external preserves voice.json");
    assert_eq!(install.pending(), Some("sensevoice-small"), "unknown subcommand leaves the pending local install");
    assert!(!install.task.as_ref().unwrap().is_finished(), "pending install was not cancelled");
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_explicit_local_backend_ignores_stale_external() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_explicit_local_backend_ignores_stale_external",
        "LYON_TEST_VOICE_LOCALMODE25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let profiles = serde_json::json!({
        "default": "chat",
        "profiles": {
            "chat": {"base_url": "http://127.0.0.1:1/v1", "model": "chat-model"},
            "work": {
                "base_url": "http://127.0.0.1:2/v1",
                "model": "gpt-4o-transcribe",
                "key_env": "LYON_TEST_VOICE_MISSING_KEY"
            }
        }
    });
    std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    let cfg = VoiceConfig {
        source: "external".into(),
        external_profile: "work".into(),
        model: "gpt-4o-transcribe".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
        backend: "local".into(),
        language: "auto".into(),
        ..Default::default()
    };
    cfg.save()?;
    // Legacy external routes are metadata only; the stale credential is never consulted
    // by the capture preflight once the built-in model is installed.
    assert!(voice_config_ready(&cfg), "metadata display still sees the external profile");
    assert!(!crate::voice::voice_external_route_available(&cfg), "stale external credential is unavailable");
    assert!(
        voice_capture_ready_with(&cfg, |_| true, |_| false, false),
        "explicit local backend ignores stale external credentials when local assets are ready"
    );
    assert!(voice_capture_ready(&cfg, None));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "capture does not start with no capture backend: {text}");
    assert!(state.picker.is_none(), "explicit local ready config must not open configuration: {text}");
    assert!(!text.contains("语音配置：") && !text.contains("尚未配置语音模型"), "{text}");
    assert!(!text.contains("无法从 /connect"), "{text}");
    let normalized = VoiceConfig::load();
    assert_eq!((normalized.source.as_str(), normalized.native_model.as_str()), ("local", "sensevoice-small"), "legacy external config normalized to the built-in model");
    assert!(normalized.external_profile.is_empty() && normalized.base_url.is_empty() && normalized.api_key.is_empty());
    let before = std::fs::read(&config)?;
    let mut live_state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("live on", true, &mut live_state, &handle)?;
    assert!(!recording && !downloading, "live mode does not prompt a stale external route: {text}");
    assert!(live_state.picker.is_none(), "explicit local ready config re-arms past the external preflight: {text}");
    assert!(!text.contains("语音配置：") && !text.contains("无法从 /connect"), "{text}");
    assert_eq!(std::fs::read(&config)?, before);
    assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)));
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_preferred_respects_explicit_turbo_for_fr() -> Result<()> {
    if voice_isolated_child("terminal53_voice_preferred_respects_explicit_turbo_for_fr", "LYON_TEST_VOICE_TURBO25")? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    assert!(voice_native_ready("sensevoice-small"));
    // A legacy whisper id is normalized to the only built-in model, for every language.
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "whisper-turbo".into(),
        language: "fr".into(),
        ..Default::default()
    };
    assert_eq!(
        crate::voice::preferred_native_model_id(&cfg),
        "sensevoice-small",
        "V3: legacy whisper ids resolve to the built-in model even for fr"
    );
    assert!(voice_config_ready(&cfg), "the normalized built-in model is ready");
    cfg.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "no capture device in tests: {text}");
    assert!(state.picker.is_none(), "ready built-in model does not prompt configuration: {text}");
    assert!(!text.contains("语音配置："), "{text}");
    // Loading the saved legacy id normalizes it on disk.
    let saved = VoiceConfig::load();
    assert_eq!(saved.native_model, "sensevoice-small");
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_at_qualified_route_resolves_and_stays_ready() -> Result<()> {
    let marker = "LYON_TEST_VOICE_AT25";
    if voice_isolated_child("terminal53_voice_at_qualified_route_resolves_and_stays_ready", marker)? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let key_path = root.join("work-key");
    std::fs::write(&key_path, b"sk-work-fixture\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let profiles = serde_json::json!({
        "default": "other",
        "profiles": {
            "other": {"base_url": "http://127.0.0.1:1/v1", "model": "work/gpt-4o"},
            "work": {
                "base_url": "http://127.0.0.1:2/v1",
                "model": "gpt-4o",
                "key_file": key_path.to_string_lossy()
            }
        }
    });
    std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    // The legacy `@profile/model` resolver is metadata only in V3; it still resolves
    // strictly from the saved profile rather than the default or last entries.
    let resolved = crate::voice::voice_resolve_external_route("@work/gpt-4o").expect("explicit qualifier resolves");
    assert_eq!(resolved.name, "gpt-4o");
    let cfg = VoiceConfig {
        source: "external".into(),
        external_profile: "@work/gpt-4o".into(),
        model: "gpt-4o".into(),
        ..Default::default()
    };
    assert!(crate::voice::voice_external_route_ready(&cfg), "saved @profile/model route is ready");
    assert!(crate::voice::voice_external_route_available(&cfg), "saved @profile/model route is available");
    assert!(voice_config_ready(&cfg));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    // V3: neither `use-external @work/gpt-4o` nor `/voice model @work/gpt-4o` selects an
    // external route; nothing is saved and the stale saved route is never adopted.
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        ..Default::default()
    };
    old.save()?;
    let before = std::fs::read(&config)?;
    let text = terminal53_voice_install_call("use-external @work/gpt-4o", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("已选用"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "use-external saves nothing");
    // `/voice model <anything>` only ensures the built-in model; the stale saved route is never adopted.
    let text = terminal53_voice_install_call("model @work/gpt-4o", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载") && text.contains("sensevoice-small") && !text.contains("已选用") && !text.contains("gpt-4o"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"));
    install.cancel();
    assert_eq!(std::fs::read(&config)?, before, "`/voice model @work/gpt-4o` saves nothing");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str(), saved.external_profile.as_str()), ("local", "sensevoice-small", ""));
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_capture_follows_local_http_and_multimodal_routes() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_capture_follows_local_http_and_multimodal_routes",
        "LYON_TEST_VOICE_ROUTES25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let profiles = serde_json::json!({
        "default": "chat",
        "profiles": {
            "chat": {"base_url": "http://127.0.0.1:1/v1", "model": "chat-model"},
            "work": {
                "base_url": "http://127.0.0.1:2/v1",
                "model": "gpt-4o-transcribe",
                "key_env": "LYON_TEST_VOICE_MISSING_KEY"
            }
        }
    });
    std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    assert!(!voice_native_ready("sensevoice-small"), "no sherpa assets are installed");

    // Legacy local HTTP STT and whisper-cli routes no longer exist: a saved
    // config naming them parses but is never capture-ready, and microphone audio
    // is never sent to any HTTP endpoint, even a loopback one.
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stt_listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let stt_addr = stt_listener.local_addr()?;
    let hits_srv = hits.clone();
    let stt_app = axum::Router::new().route(
        "/v1/audio/transcriptions",
        axum::routing::post(move || {
            let hits = hits_srv.clone();
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({"text": "LOOPBACK-HTTP-STT", "language": "en"})),
                )
            }
        }),
    );
    let stt_server = rt.spawn(async move {
        let _ = axum::serve(stt_listener, stt_app).await;
    });
    for engine in ["http", " HTTP ", "whisper-cli", "auto"] {
        let legacy = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
            backend: "local".into(),
            local_engine: engine.into(),
            local_http_url: format!("http://{stt_addr}/v1/audio/transcriptions"),
            local_model_path: "/nonexistent/model.bin".into(),
            language: "en".into(),
            ..Default::default()
        };
        assert!(!crate::voice::voice_external_route_available(&legacy));
        assert!(
            !crate::voice::voice_local_capture_ready(&legacy),
            "legacy engine {engine:?} is never capture-ready without the native runtime"
        );
        assert!(!voice_capture_ready(&legacy, None), "capture readiness ignores legacy routes ({engine})");
        assert!(!voice_capture_ready_with(&legacy, |_| true, |_| false, false), "{engine}");
        legacy.save()?;
        let mut state = State { live: true, ..Default::default() };
        let mut install = VoiceInstall::default();
        let text = terminal53_voice_install_call("record", &mut state, &handle, &mut install)?;
        assert!(state.picker.is_some(), "migrated legacy config opens built-in setup picker when unready: {text}");
        // Feeding PCM through the public API must fail (no native assets) without
        // touching the loopback HTTP endpoint.
        let sr = 16_000usize;
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            samples.push(((voice + 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin()) * 32767.0) as i16);
        }
        let outcome = rt.block_on(crate::voice::transcribe_pcm(samples, &legacy, None, None));
        assert!(outcome.is_err(), "legacy engine {engine:?} cannot transcribe");
        assert!(
            !outcome.unwrap_err().to_string().contains("LOOPBACK-HTTP-STT"),
            "audio must never reach the configured HTTP endpoint"
        );
    }
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "no request ever reached the legacy HTTP endpoint");
    stt_server.abort();

    // Multimodal backend follows the active chat model, not external voice keys or sherpa.
    let mut mm_cfg = VoiceConfig {
        source: "external".into(),
        external_profile: "work".into(),
        model: "gpt-4o-transcribe".into(),
        api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
        backend: "multimodal".into(),
        language: "auto".into(),
        ..Default::default()
    };
    let model = crate::model::Model::new("http://127.0.0.1:1/v1", Some("sk-test".into()), "gpt-4o-audio")?;
    assert!(!voice_capture_ready(&mm_cfg, None), "multimodal capture needs an active chat model");
    assert!(voice_capture_ready(&mm_cfg, Some(&model)), "multimodal capture uses the active chat model");
    assert!(voice_capture_ready_with(&mm_cfg, |_| false, |_| false, true));
    let empty_mm = VoiceConfig {
        source: String::new(),
        base_url: String::new(),
        backend: "multimodal".into(),
        ..Default::default()
    };
    assert!(!voice_capture_ready(&empty_mm, None));
    assert!(
        voice_capture_ready(&empty_mm, Some(&model)),
        "explicit multimodal follows actual route before setup gate"
    );
    mm_cfg.save()?;
    // V3: only the built-in model survives a load; the legacy multimodal/external route is
    // normalized away, so capture opens configuration while the built-in model is absent.
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    let text = terminal53_voice_install_call_active("record", &mut state, &handle, &mut install, Some(model))?;
    assert!(state.picker.is_some(), "missing built-in model opens configuration even with an active chat model: {text}");
    assert!(!text.contains("开始语音录音"), "{text}");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.backend.as_str(), saved.native_model.as_str()), ("local", "local", "sensevoice-small"));
    assert!(saved.external_profile.is_empty() && saved.api_key.is_empty());
    assert!(!voice_capture_ready(&saved, None), "no local route: the normalized config is not capture-ready");
    mm_cfg.backend = "auto".into();
    assert!(!voice_capture_ready(&mm_cfg, None), "auto backend with stale external route and no local assets is not ready");
    rt.shutdown_background();
    Ok(())
}

#[test]
fn fs_p1_050_trust_revoke_refreshes_catalog_and_agent() -> Result<()> {
    let marker = "LYON_TEST_TRUST50";
    if voice_isolated_child("fs_p1_050_trust_revoke_refreshes_catalog_and_agent", marker)? {
        return Ok(());
    }
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let workspace = root.join("workspace");
    let config_root = crate::platform::config_root()?;
    let global_commands = config_root.join("commands");
    let global_agents = config_root.join("agents");
    let project_commands = workspace.join(".lyon/commands");
    let project_agents = workspace.join(".lyon/agents");
    for dir in [&global_commands, &global_agents, &project_commands, &project_agents] {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        global_commands.join("shared.md"),
        "---\ndescription: global command\n---\nGLOBAL-CMD $ARGUMENTS\n",
    )?;
    std::fs::write(
        project_commands.join("shared.md"),
        "---\ndescription: project command\n---\nPROJECT-CMD $ARGUMENTS\n",
    )?;
    std::fs::write(
        global_agents.join("writer.md"),
        "---\ndescription: global agent\n---\nGLOBAL-PROMPT\n",
    )?;
    std::fs::write(
        project_agents.join("writer.md"),
        "---\ndescription: project agent\n---\nPROJECT-PROMPT\n",
    )?;
    std::fs::write(
        config_root.join("trusted.json"),
        serde_json::to_vec(&vec![workspace.canonicalize()?])?,
    )?;
    let tools = crate::tools::Tools::new(&workspace, false, false)?;
    let mut state = State {
        live: true,
        tools: Some(tools.clone()),
        catalog: Catalog::load(&workspace, Some(&tools)),
        ..Default::default()
    };
    let (_rt, mut chat) =
        crate::commands::fixture_chat(&workspace, &workspace.join("sessions.db"), "http://127.0.0.1:1")?;
    let project_dir = tools.open_dir(".lyon/agents")?;
    let agents = crate::agents::load(crate::agents::global_dir().ok().as_deref(), Some(&project_dir))?;
    let active = agents.into_iter().find(|agent| agent.name == "writer").expect("project writer");
    assert_eq!(active.prompt, "PROJECT-PROMPT");
    chat.settings.agent = Some(active.clone());
    chat.engine = chat.engine.clone().with_agent(Some(active));
    let prompt = |state: &State, text: &str| match state.resolve(text) {
        Resolved::Custom(command, argument) => command.prompt(argument),
        Resolved::Skill(..) | Resolved::Builtin(..) | Resolved::Unknown(..) => {
            panic!("{text} did not resolve to a custom command")
        }
    };
    assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
    assert_eq!(chat.engine.agent().expect("project agent active").prompt, "PROJECT-PROMPT");

    // Revoking trust must immediately refresh the cached command catalog and
    // re-read the selected agent (the global same-name definition now wins).
    let mut out = Screen::new(Vec::new(), true);
    handle_trust_command(&mut out, &mut chat, &mut state, "revoke", false)?;
    let text = String::from_utf8(out.writer).unwrap();
    assert!(text.contains("未信任工作区"), "{text}");
    assert_eq!(
        prompt(&state, "/shared 任务"),
        "GLOBAL-CMD 任务",
        "trust revoke invalidates the cached same-name project command immediately"
    );
    assert_eq!(
        chat.engine.agent().expect("global same-name agent selected").prompt,
        "GLOBAL-PROMPT",
        "trust revoke refreshes the selected agent"
    );
    assert_eq!(chat.settings.agent.as_ref().expect("settings agent refreshed").prompt, "GLOBAL-PROMPT");

    // Allowing trust again refreshes both back to the project definitions.
    let mut out = Screen::new(Vec::new(), true);
    handle_trust_command(&mut out, &mut chat, &mut state, "allow", false)?;
    let text = String::from_utf8(out.writer).unwrap();
    assert!(text.contains("已信任工作区"), "{text}");
    assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
    assert_eq!(chat.engine.agent().expect("project agent active again").prompt, "PROJECT-PROMPT");

    // A failed revoke (corrupt trust file) still tightens state; refresh must
    // invalidate the cached project command and agent despite returning Err.
    std::fs::write(config_root.join("trusted.json"), "not json")?;
    let mut out = Screen::new(Vec::new(), true);
    assert!(handle_trust_command(&mut out, &mut chat, &mut state, "revoke", false).is_err());
    assert_eq!(prompt(&state, "/shared 任务"), "GLOBAL-CMD 任务");
    assert_eq!(chat.engine.agent().expect("global agent after failed revoke").prompt, "GLOBAL-PROMPT");
    Ok(())
}

#[test]
fn fs_p1_050_permissions_panel_trust_grant_refreshes_next_model_request() -> Result<()> {
    let marker = "LYON_TEST_TRUST_PANEL50";
    if voice_isolated_child(
        "fs_p1_050_permissions_panel_trust_grant_refreshes_next_model_request",
        marker,
    )? {
        return Ok(());
    }
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let workspace = root.join("workspace");
    let config_root = crate::platform::config_root()?;
    let global_agents = config_root.join("agents");
    let project_agents = workspace.join(".lyon/agents");
    let global_commands = config_root.join("commands");
    let project_commands = workspace.join(".lyon/commands");
    for dir in [&global_agents, &project_agents, &global_commands, &project_commands] {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        global_agents.join("shared.md"),
        "---\ndescription: global agent\nmodel: global-agent-model\n---\nGLOBAL-INSTRUCTION\n",
    )?;
    std::fs::write(
        project_agents.join("shared.md"),
        "---\ndescription: project agent\nmodel: project-agent-model\n---\nPROJECT-ACTIVE\n",
    )?;
    std::fs::write(
        global_commands.join("shared.md"),
        "---\ndescription: global command\n---\nGLOBAL-CMD $ARGUMENTS\n",
    )?;
    std::fs::write(
        project_commands.join("shared.md"),
        "---\ndescription: project command\n---\nPROJECT-CMD $ARGUMENTS\n",
    )?;
    std::fs::write(config_root.join("trusted.json"), "[]")?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let seen_thread = seen.clone();
    let stopped = stop.clone();
    let server = std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                    let mut bytes = Vec::new();
                    let mut end = None;
                    while end.is_none() {
                        let mut buf = [0u8; 1024];
                        match socket.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                bytes.extend_from_slice(&buf[..n]);
                                if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                                    end = Some(pos + 4);
                                }
                            }
                        }
                    }
                    let Some(end) = end else { continue };
                    let header = String::from_utf8_lossy(&bytes[..end]).to_string();
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while bytes.len() < end + length {
                        let mut buf = [0u8; 1024];
                        match socket.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => bytes.extend_from_slice(&buf[..n]),
                        }
                    }
                    if bytes.len() >= end + length
                        && let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes[end..end + length])
                    {
                        seen_thread.lock().unwrap().push(body);
                    }
                    let body = serde_json::json!({
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
                    })
                    .to_string();
                    let _ = write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    let profiles = serde_json::json!({
        "default": "global-agent-model",
        "profiles": {
            "global-agent-model": {"base_url": format!("http://{addr}/v1"), "model": "global-agent-model"},
            "project-agent-model": {"base_url": format!("http://{addr}/v1"), "model": "project-agent-model"}
        }
    });
    std::fs::write(config_root.join("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    let tools = crate::tools::Tools::new(&workspace, false, false)?;
    let (_rt, mut chat) =
        crate::commands::fixture_chat(&workspace, &workspace.join("db"), &format!("http://{addr}/v1"))?;
    let mut state = State {
        live: true,
        tools: Some(tools.clone()),
        catalog: Catalog::load(&workspace, Some(&tools)),
        ..Default::default()
    };
    let prompt = |state: &State, text: &str| match state.resolve(text) {
        Resolved::Custom(command, argument) => command.prompt(argument),
        _ => panic!("{text} did not resolve to a custom command"),
    };
    assert_eq!(prompt(&state, "/shared 任务"), "GLOBAL-CMD 任务");
    crate::commands::execute(&mut chat, "/agents", "shared", false)?;
    assert_eq!(
        chat.settings.agent.as_ref().expect("global same-name agent selected").prompt,
        "GLOBAL-INSTRUCTION"
    );
    let id = chat.runtime.block_on(chat.store.create("trust-panel"))?;
    chat.id = Some(id.clone());
    // Prewarm the old model/prompt request path before the trust grant.
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(64);
    chat.runtime.block_on(chat.engine.turn(&id, "before grant", tx))?;
    let first = seen.lock().unwrap().last().cloned().expect("prewarm request happened");
    assert_eq!(first["model"], "global-agent-model", "prewarm uses the cached global agent model");
    assert!(
        first.pointer("/messages/0/content").and_then(|v| v.as_str()).is_some_and(|s| s.contains("GLOBAL-INSTRUCTION")),
        "prewarm uses the global agent prompt: {first}"
    );

    // Save Project permissions through the actual permissions panel: that grants
    // trust, returns Action::Permissions, and must refresh catalog and agent.
    state.permissions = Some(PermissionPanel::open(&chat));
    state.permissions.as_mut().unwrap().edit = Some(Scope::Project);
    state.selected = 1;
    let action = state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let Action::Permissions(permissions, notice, session) = action else {
        panic!("permissions panel project save returns Action::Permissions");
    };
    assert!(crate::permissions::trusted(&workspace)?);
    let mut out = Screen::new(Vec::new(), true);
    apply_permissions_action(&mut out, &mut chat, &mut state, permissions, &notice, session)?;
    assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
    assert_eq!(
        chat.settings.agent.as_ref().expect("project same-name agent refreshed").prompt,
        "PROJECT-ACTIVE",
        "cached global same-name agent is replaced by the trusted project definition"
    );
    assert_eq!(chat.engine.agent().expect("engine agent refreshed").prompt, "PROJECT-ACTIVE");
    assert_eq!(chat.engine.model().name, "project-agent-model", "engine model follows the refreshed agent");

    // The next real model request carries the refreshed project model and prompt,
    // not the cached global model/prompt from the prewarm request.
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(64);
    chat.runtime.block_on(chat.engine.turn(&id, "after grant", tx))?;
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "one prewarm and one post-grant request");
    let next = requests.last().expect("model request happened");
    assert_eq!(next["model"], "project-agent-model", "next request uses the refreshed project agent model");
    assert_ne!(next["model"], first["model"], "post-grant model differs from the prewarmed cached model");
    let system = next
        .pointer("/messages/0/content")
        .and_then(|value| value.as_str())
        .expect("system message present");
    assert!(system.contains("PROJECT-ACTIVE"), "next request uses project agent: {system}");
    assert!(!system.contains("GLOBAL-INSTRUCTION"), "cached global agent leaked into next request: {system}");
    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
    Ok(())
}
#[test]
fn terminal53_voice_auto_prefers_ready_native_then_http_without_mirror() -> Result<()> {
    let marker = "LYON_TEST_VOICE_AUTO25";
    if std::env::var_os(marker).is_none() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let root = std::env::temp_dir().join(format!("lyon-voice-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let log_path = root.join("mirror.log");
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mirror_url = format!("http://{}", listener.local_addr()?);
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let log_thread = log_path.clone();
        let server = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 1024];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let line = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_owned();
                        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&log_thread) {
                            let _ = writeln!(file, "{line}");
                        }
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_auto_prefers_ready_native_then_http_without_mirror",
                marker,
                &root,
                true,
            )?;
            command
                .env("LYON_VOICE_MIRROR", &mirror_url)
                .env("LYON_VOICE_SKIP_GITEE", "1")
                .status()?
        };
        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
        let mirror_requests = std::fs::read_to_string(&log_path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "auto child exited with {status}");
        assert!(mirror_requests.trim().is_empty(), "auto recording touched mirror: {mirror_requests:?}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let mirror_log = root.join("mirror.log");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let http_hits = Arc::new(AtomicUsize::new(0));
    async fn stt_handler(
        hits: axum::extract::State<Arc<AtomicUsize>>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        hits.0.fetch_add(1, Ordering::SeqCst);
        (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({"text": "AUTO-HTTP-OK", "language": "en"})),
        )
    }
    let stt_app = axum::Router::new()
        .route("/v1/audio/transcriptions", axum::routing::post(stt_handler))
        .with_state(http_hits.clone());
    let stt_server = rt.spawn(async move {
        let _ = axum::serve(listener, stt_app).await;
    });
    let sr = 16_000usize;
    let speech = || {
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
            samples.push(((voice + rumble) * 32767.0) as i16);
        }
        samples.extend(std::iter::repeat_n(0i16, sr));
        samples
    };
    let cfg = VoiceConfig {
        source: String::new(),
        base_url: String::new(),
        backend: "local".into(),
        local_engine: "auto".into(),
        // A stale legacy HTTP endpoint is ignored: never a readiness source and
        // never a recipient of audio, even once native assets are ready.
        local_http_url: format!("http://{addr}/v1/audio/transcriptions"),
        language: "en".into(),
        ..Default::default()
    };
    assert!(
        !voice_capture_ready(&cfg, None),
        "auto with only a legacy local HTTP URL and no native assets is not ready"
    );
    assert!(!crate::voice::voice_local_capture_ready(&cfg));
    let first = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None));
    assert!(first.is_err(), "no native assets: nothing to transcribe with");
    assert_eq!(http_hits.load(Ordering::SeqCst), 0, "legacy HTTP endpoint never receives audio");
    assert!(
        std::fs::read_to_string(&mirror_log).unwrap_or_default().trim().is_empty(),
        "no mirror request either: {:?}",
        std::fs::read_to_string(&mirror_log)
    );

    // Ready native assets are the only engine; the stale HTTP endpoint stays untouched.
    // The fixture runtime is a POSIX shell script, so this half only runs on Unix.
    #[cfg(unix)]
    {
        terminal53_install_voice_fixture("sensevoice-small")?;
        let voice_dir = crate::voice::voice_data_dir();
        let runtime_root = voice_dir.join("runtime/sherpa-onnx-v2.0.4-fixture");
        let exe = runtime_root.join("bin/sherpa-onnx-offline");
        std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' '{\"text\":\"AUTO-NATIVE-OK\",\"lang\":\"en\"}'\n")?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        }
        assert!(voice_native_ready("sensevoice-small"));
        assert!(voice_capture_ready(&cfg, None), "native assets make auto ready despite the stale URL");
        let second = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None))?;
        assert_eq!(second.text, "AUTO-NATIVE-OK", "the built-in model is the only engine");
        assert_eq!(second.backend_used, "native:sensevoice-small");
        assert_eq!(http_hits.load(Ordering::SeqCst), 0, "native success never touches the stale HTTP endpoint");
        let file_wav = crate::voice::encode_wav(&speech(), sr as u32);
        let from_file = rt.block_on(crate::voice::transcribe_audio_bytes(
            &file_wav,
            "speech.wav",
            "audio/wav",
            1000,
            &cfg,
            None,
            None,
        ))?;
        assert_eq!(from_file.text, "AUTO-NATIVE-OK", "ready native wins for explicit audio files in auto");
        assert_eq!(from_file.backend_used, "native:sensevoice-small");
        assert_eq!(http_hits.load(Ordering::SeqCst), 0, "native file success never touches HTTP");
        assert_eq!(std::fs::read_to_string(&mirror_log).unwrap_or_default().trim(), "");
    }
    stt_server.abort();
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_audio_path_requires_explicit_setup_like_microphone() -> Result<()> {
    let marker = "LYON_TEST_VOICE_AUDIO_NO_PROVISION25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-voice-audio-provision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_audio_path_requires_explicit_setup_like_microphone",
                marker,
                &root,
                false,
            )?;
            command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1").env("LYON_VOICE_FIXTURE_DIGESTS", root.join("fixture-digests"));
            command.status()?
        };
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "audio provisioning child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        backend: "local".into(),
        local_engine: "auto".into(),
        language: "en".into(),
        ..Default::default()
    };
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    cfg.save()?;
    assert!(!voice_native_ready("sensevoice-small"), "no native assets are installed");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let sr = 16_000usize;
    let speech = || {
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
            samples.push(((voice + rumble) * 32767.0) as i16);
        }
        samples.extend(std::iter::repeat_n(0i16, sr));
        samples
    };

    // Microphone capture in auto stays download-free when native assets are missing.
    let mic = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None));
    assert!(mic.is_err(), "auto microphone capture without a ready local route fails");
    assert!(!voice_native_ready("sensevoice-small"), "microphone path downloaded native assets");
    assert!(crate::voice::sherpa_bin_path().is_none(), "microphone path downloaded the runtime");
    let saved = std::fs::read(&config)?;

    // Explicit /voice <audio-path> requires /voice setup too: no implicit provisioning.
    std::fs::write(root.join("speech.wav"), crate::voice::encode_wav(&speech(), sr as u32))?;
    let mut out = Screen::new(Vec::new(), true);
    let mut state = State { live: true, ..Default::default() };
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        &mut state,
        root.as_path(),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "speech.wav",
        true,
    )?;
    let task = stt.expect("explicit /voice <audio-path> starts a transcription task");
    let message = match rt.block_on(task) {
        Ok(Err(error)) => error.to_string(),
        Ok(Ok(_)) => panic!("missing model must fail without provisioning"),
        Err(error) => panic!("transcription task failed: {error}"),
    };
    assert!(message.contains("setup"), "error points at explicit setup: {message}");
    assert!(!voice_native_ready("sensevoice-small"), "audio path must not provision the model");
    assert!(crate::voice::sherpa_bin_path().is_none(), "audio path must not provision the runtime");
    let after: VoiceConfig = serde_json::from_slice(&std::fs::read(&config)?)?;
    let before_cfg: VoiceConfig = serde_json::from_slice(&saved)?;
    assert_eq!(after.source, before_cfg.source);
    assert_eq!(after.native_model, before_cfg.native_model);
    assert_eq!(after.local_engine, "native", "legacy auto normalizes to native without provisioning");
    let voice_dir = crate::voice::voice_data_dir();
    assert!(
        voice_staging(&voice_dir).is_empty(),
        "audio path leaves no staging: {:?}",
        voice_staging(&voice_dir)
    );
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_audio_path_never_uses_legacy_http_endpoint() -> Result<()> {
    let marker = "LYON_TEST_VOICE_AUDIO_HTTP25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-terminal53_voice_audio_http25-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        // No mirror serves the archives, and the GitHub sources behind it are
        // refused by a loopback proxy so provisioning fails at once, not after
        // the connect timeout on a network that may never answer.
        let (proxy, stop, server) = voice_refusing_proxy()?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_audio_path_never_uses_legacy_http_endpoint",
                marker,
                &root,
                true,
            )?;
            voice_child_proxy(&mut command, &proxy);
            command.status()?
        };
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "audio http child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let http_hits = Arc::new(AtomicUsize::new(0));
    async fn stt_handler(
        hits: axum::extract::State<Arc<AtomicUsize>>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        hits.0.fetch_add(1, Ordering::SeqCst);
        (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({"text": "AUDIO-HTTP-OK", "language": "en"})),
        )
    }
    let app = axum::Router::new()
        .route("/v1/audio/transcriptions", axum::routing::post(stt_handler))
        .with_state(http_hits.clone());
    let server = rt.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    // A saved config still carrying the legacy endpoint: it must be ignored.
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        backend: "local".into(),
        local_engine: "auto".into(),
        local_http_url: format!("http://{addr}/v1/audio/transcriptions"),
        language: "en".into(),
        ..Default::default()
    };
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    cfg.save()?;
    let saved = std::fs::read(&config)?;
    assert!(!voice_native_ready("sensevoice-small"), "no native assets are installed");
    let sr = 16_000usize;
    let mut samples = vec![0i16; sr];
    for i in 0..sr {
        let t = i as f32 / sr as f32;
        let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
        let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
        samples.push(((voice + rumble) * 32767.0) as i16);
    }
    samples.extend(std::iter::repeat_n(0i16, sr));
    std::fs::write(root.join("speech.wav"), crate::voice::encode_wav(&samples, sr as u32))?;
    let mut out = Screen::new(Vec::new(), true);
    let mut state = State { live: true, ..Default::default() };
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        &mut state,
        root.as_path(),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "speech.wav",
        true,
    )?;
    let task = stt.expect("explicit /voice <audio-path> starts a transcription task");
    // No mirror serves the archives and every GitHub source is refused by the
    // parent's loopback proxy, so provisioning fails at once: the transcription
    // fails instead of silently falling back to the legacy HTTP endpoint.
    let _ = rt.block_on(task);
    assert_eq!(http_hits.load(Ordering::SeqCst), 0, "legacy HTTP endpoint never receives audio");
    assert!(!voice_native_ready("sensevoice-small"), "nothing was provisioned");
    assert!(crate::voice::sherpa_bin_path().is_none());
    assert!(voice_staging(&crate::voice::voice_data_dir()).is_empty());
    let after: VoiceConfig = serde_json::from_slice(&std::fs::read(&config)?)?;
    let _ = saved;
    assert!(after.local_http_url.is_empty(), "legacy HTTP URL is cleared on migration");
    assert_eq!(after.local_engine, "native", "legacy engine is migrated to native");
    server.abort();
    rt.shutdown_background();
    Ok(())
}

#[cfg(unix)]
#[test]
fn terminal53_voice_microphone_never_provisions_when_native_assets_vanish() -> Result<()> {
    let marker = "LYON_TEST_VOICE_VANISH25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-voice-vanish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_microphone_never_provisions_when_native_assets_vanish",
                marker,
                &root,
                false,
            )?;
            command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1").env("LYON_VOICE_FIXTURE_DIGESTS", root.join("fixture-digests"));
            command.status()?
        };
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "asset-vanish child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        backend: "local".into(),
        local_engine: "auto".into(),
        language: "en".into(),
        ..Default::default()
    };
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    cfg.save()?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    let voice_dir = crate::voice::voice_data_dir();
    let runtime_dir = voice_dir.join("runtime/sherpa-onnx-v2.0.4-fixture");
    let ws = runtime_dir.join("bin/sherpa-onnx-offline-websocket-server");
    let script = format!(
        "#!/bin/sh\nrm -rf '{}' '{}'\nexit 1\n",
        voice_dir.join("runtime").display(),
        voice_dir.join("models").display()
    );
    std::fs::write(&ws, script)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o755))?;
    }
    assert!(voice_native_ready("sensevoice-small"), "native assets exist before capture starts");
    assert!(crate::voice_daemon::sherpa_ws_server_path().is_some());
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let sr = 16_000usize;
    let mut samples = vec![0i16; sr];
    for i in 0..sr {
        let t = i as f32 / sr as f32;
        let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
        let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
        samples.push(((voice + rumble) * 32767.0) as i16);
    }
    samples.extend(std::iter::repeat_n(0i16, sr));
    let result = rt.block_on(crate::voice::transcribe_pcm(samples, &cfg, None, None));
    assert!(result.is_err(), "capture fails once native assets vanish mid-call");
    assert!(
        !voice_native_ready("sensevoice-small"),
        "microphone path must not re-download native assets after they vanish"
    );
    assert!(crate::voice::sherpa_bin_path().is_none(), "runtime was not re-provisioned");
    assert!(crate::voice::native_model_dir("sensevoice-small").is_none(), "model was not re-provisioned");
    assert!(voice_staging(&voice_dir).is_empty(), "no staging left after vanished assets");
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_whisper_cli_requires_executable() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_whisper_cli_requires_executable",
        "LYON_TEST_VOICE_WHISPER25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let root = std::path::PathBuf::from(std::env::var_os("LYON_TEST_VOICE_WHISPER25").expect("isolated root"));
    let model = root.join("ggml-model.bin");
    std::fs::write(&model, b"model")?;
    // A spy executable on PATH: the legacy route must never launch it.
    let bin_dir = root.join("spybin");
    std::fs::create_dir_all(&bin_dir)?;
    let spy = root.join("whisper-cli-was-run");
    let exe = bin_dir.join(if cfg!(windows) { "whisper-cli.exe" } else { "whisper-cli" });
    std::fs::write(&exe, format!("#!/bin/sh\ntouch '{}'\n", spy.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
    }
    let cfg = VoiceConfig {
        source: "local".into(),
        base_url: String::new(),
        backend: "local".into(),
        local_engine: " Whisper-CLI ".into(),
        local_model_path: model.to_string_lossy().into_owned(),
        ..Default::default()
    };
    assert!(
        !crate::voice::voice_local_capture_ready(&cfg),
        "a whisper-cli config is never capture-ready, even with the model file and the executable"
    );
    assert!(!voice_capture_ready(&cfg, None), "capture preflight ignores whisper-cli");
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    cfg.save()?;
    let before = std::fs::read(&config)?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "legacy whisper-cli does not start capture: {text}");
    assert!(state.picker.is_some(), "unready config prompts configuration: {text}");
    // F6: loading the stale config migrates the legacy engine and model path away
    // (a config still naming them used to be locked out of recording forever even
    // with the native assets installed); the file reflects the migration.
    let after: VoiceConfig = serde_json::from_slice(&std::fs::read(&config)?)?;
    assert_ne!(std::fs::read(&config)?, before, "the legacy fields are migrated on load");
    assert_eq!(after.local_engine, "native", "the legacy engine becomes native");
    assert!(after.local_model_path.is_empty(), "the whisper.cpp model path is dropped");
    assert_eq!(after.source, "local", "the rest of the config is untouched");
    let sr = 16_000usize;
    let outcome = rt.block_on(crate::voice::transcribe_pcm(vec![1000i16; sr], &cfg, None, None));
    assert!(outcome.is_err(), "no native assets: nothing to transcribe with");
    assert!(!spy.exists(), "whisper-cli must never be spawned");
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_completion_fills_draft_not_picker_query() -> Result<()> {
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let result = TranscriptionResult {
        text: "dictated words".into(),
        raw_text: "dictated words".into(),
        detected_language: "en".into(),
        backend_used: "test".into(),
        audio_ms: 1200,
        stt_ms: 42,
        polished: false,
        notice: None,
    };

    // Live completion with autosend off while the voice picker is open.
    let mut state = State {
        live: true,
        draft: "existing".into(),
        cursor: "existing".len(),
        selected: 2,
        ..Default::default()
    };
    let mut picker = voice_config_picker(&VoiceConfig::default(), None);
    picker.query = "whisper".into();
    state.picker = Some(picker);
    let snapshot = |state: &State| {
        let picker = state.picker.as_ref().expect("picker present");
        (picker.kind.clone(), picker.query.clone(), picker.items.clone(), picker.subtitle.clone())
    };
    let before = snapshot(&state);
    apply_live_voice_transcription(&mut state, &result, "✓ 语音识别");
    assert_eq!(state.draft, "existing dictated words", "live completion appends to the draft");
    assert_eq!(state.cursor, state.draft.len());
    assert_eq!(state.selected, 2, "picker selection survives completion");
    assert_eq!(snapshot(&state), before, "picker and its query stay unchanged");
    assert!(
        state.ephemeral_hint.as_ref().is_some_and(|(hint, _)| hint.contains("按 Enter 发送")),
        "live completion still sets its hint"
    );

    // Preview completion with autosend off while the voice picker is open.
    let mut preview = State { live: true, ..Default::default() };
    let mut picker = voice_config_picker(&VoiceConfig::default(), None);
    picker.query = "local".into();
    preview.picker = Some(picker);
    preview.selected = 1;
    let preview_before = snapshot(&preview);
    apply_preview_voice_transcription(&mut preview, &result);
    assert_eq!(preview.draft, "dictated words", "preview completion fills the draft");
    assert_eq!(preview.selected, 1);
    assert_eq!(snapshot(&preview), preview_before, "preview picker and its query stay unchanged");
    assert!(
        preview.ephemeral_hint.as_ref().is_some_and(|(hint, _)| hint.contains("已填入输入框")),
        "preview completion still sets its hint"
    );
    Ok(())
}

#[test]
fn terminal_voice_capture_keys_precedence_and_cancelled_stt_no_dispatch() -> Result<()> {
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let waiting = gate.clone();
    let mut stt: Option<tokio::task::JoinHandle<Result<TranscriptionResult>>> = Some(handle.spawn(async move {
        waiting.notified().await;
        Ok(TranscriptionResult {
            text: "cancelled-late".into(),
            raw_text: "cancelled-late".into(),
            detected_language: "en".into(),
            backend_used: "test".into(),
            audio_ms: 0,
            stt_ms: 0,
            polished: false,
            notice: None,
        })
    }));
    let f8 = KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE);
    let alt_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    // Active capture/STT consumes repeated recording shortcuts (Press, Repeat and
    // Release) before any dialog or editor dispatch.
    for key in [
        f8.clone(),
        KeyEvent::new_with_kind(KeyCode::F(8), KeyModifiers::NONE, KeyEventKind::Repeat),
        alt_v.clone(),
        KeyEvent::new_with_kind(KeyCode::Char('v'), KeyModifiers::ALT, KeyEventKind::Repeat),
        KeyEvent::new_with_kind(KeyCode::F(8), KeyModifiers::NONE, KeyEventKind::Release),
    ] {
        assert!(voice_record_shortcut(&key));
    }
    let mut state = State { live: true, draft: "kept draft".into(), cursor: 4, ..Default::default() };
    // Without a modal, Enter finishes capture and Esc cancels capture/STT.
    assert!(!voice_key_yields_to_dialog(&state, &enter));
    assert!(!voice_key_yields_to_dialog(&state, &esc));
    // An approval, question or update prompt owns Enter/Esc first.
    let (reply, _rx) = tokio::sync::oneshot::channel();
    let approval = State {
        approval: Some(crate::engine::Approval {
            rule: None,
            once_only: false,
            sandbox_choice: crate::engine::SandboxChoice::None,
            name: "shell".into(),
            summary: "test".into(),
            reply: crate::engine::ApprovalReply::new(reply),
        }),
        ..Default::default()
    };
    assert!(voice_key_yields_to_dialog(&approval, &enter));
    assert!(voice_key_yields_to_dialog(&approval, &esc));
    // A picker is dismissed by Esc before STT cancellation and leaves STT pending.
    let mut picker = voice_config_picker(&VoiceConfig::default(), None);
    picker.query = "model".into();
    state.picker = Some(picker);
    state.selected = 1;
    assert!(!voice_esc_cancels(&state, true, &esc));
    assert!(matches!(state.key(esc.clone()), Action::None));
    assert!(state.picker.is_none());
    assert!(stt.is_some() && !stt.as_ref().unwrap().is_finished());
    // Without a dialog, Esc aborts STT; the taken handle cannot dispatch a transcript.
    assert!(voice_esc_cancels(&state, true, &esc));
    let task = stt.take().unwrap();
    task.abort();
    assert!(rt.block_on(task).unwrap_err().is_cancelled());
    assert!(stt.is_none(), "cancelled STT has no handle left for completion dispatch");
    assert_eq!(state.draft, "kept draft");
    Ok(())
}

#[test]
fn terminal53_voice_escape_dismisses_picker_before_canceling_stt() -> Result<()> {
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let waiting = gate.clone();
    let mut stt: Option<tokio::task::JoinHandle<Result<TranscriptionResult>>> = Some(handle.spawn(async move {
        waiting.notified().await;
        Ok(TranscriptionResult {
            text: "late".into(),
            raw_text: "late".into(),
            detected_language: "en".into(),
            backend_used: "test".into(),
            audio_ms: 0,
            stt_ms: 0,
            polished: false,
            notice: None,
        })
    }));
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let mut state = State { live: true, ..Default::default() };
    let mut picker = voice_config_picker(&VoiceConfig::default(), None);
    picker.query = "model".into();
    state.picker = Some(picker);
    state.selected = 1;
    assert!(
        !voice_esc_cancels(&state, true, &esc),
        "Esc with the voice picker open dismisses the picker first"
    );
    let action = state.key(esc);
    assert!(matches!(action, Action::None));
    assert!(state.picker.is_none(), "voice picker dismissed");
    assert!(
        stt.is_some() && !stt.as_ref().unwrap().is_finished(),
        "pending transcription survives picker dismissal"
    );

    // Without a picker, Esc keeps its normal cancel behavior.
    assert!(voice_esc_cancels(&state, true, &esc));
    if voice_esc_cancels(&state, true, &esc)
        && let Some(task) = stt.take()
    {
        task.abort();
    }
    assert!(stt.is_none(), "Esc without a picker cancels pending transcription");
    assert!(!voice_esc_cancels(&State::default(), false, &esc), "idle Esc is unchanged");

    // Normal autosend conditions are preserved.
    let autosend = VoiceConfig { autosend: true, ..Default::default() };
    assert!(voice_completion_autosends(&autosend, false, false, false, false));
    assert!(!voice_completion_autosends(&autosend, false, true, false, false), "busy blocks autosend");
    assert!(!voice_completion_autosends(&autosend, false, false, true, false), "attached peer blocks autosend");
    assert!(voice_completion_autosends(&VoiceConfig::default(), true, false, false, false), "live mode autosends");
    assert!(!voice_completion_autosends(&VoiceConfig::default(), false, false, false, false), "autosend off inserts");
    // A transcript with unrecognized clauses is incomplete: it is inserted
    // for confirmation and never sent on its own, in autosend or live mode.
    assert!(!voice_completion_autosends(&autosend, false, false, false, true), "an incomplete transcript never autosends");
    assert!(!voice_completion_autosends(&VoiceConfig::default(), true, false, false, true), "an incomplete transcript never autosends in live mode either");
    // Nor does it fire a desktop reflex (it is not what was said).
    let reflex = VoiceConfig { reflex_enabled: true, ..Default::default() };
    assert!(voice_reflex_allowed(&reflex, false, false), "a complete transcript may fire a reflex");
    assert!(voice_reflex_allowed(&VoiceConfig::default(), true, false), "live mode may fire a reflex");
    assert!(!voice_reflex_allowed(&reflex, false, true), "an incomplete transcript fires no reflex");
    assert!(!voice_reflex_allowed(&VoiceConfig::default(), true, true), "nor in live mode");
    assert!(!voice_reflex_allowed(&VoiceConfig { reflex_enabled: false, ..Default::default() }, false, false), "reflex off and not live fires nothing");
    drop(gate);
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_picker_selection_preserves_draft_cursor_history_after_completion() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_picker_selection_preserves_draft_cursor_history_after_completion",
        "LYON_TEST_VOICE_SELECT_DONE25",
    )? {
        return Ok(());
    }
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let result = |text: &str| TranscriptionResult {
        text: text.into(),
        raw_text: text.into(),
        detected_language: "en".into(),
        backend_used: "test".into(),
        audio_ms: 100,
        stt_ms: 10,
        polished: false,
        notice: None,
    };

    // Live completion: transcript is already in the draft while the picker is open.
    let mut live = State { live: true, history: vec!["older".into()], ..Default::default() };
    live.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
    apply_live_voice_transcription(&mut live, &result("live transcript"), "✓ badge");
    assert_eq!(live.draft, "live transcript");
    live.cursor = 5;
    let (command, _) = terminal53_dispatch_voice_picker(
        &mut live,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert_eq!(live.draft, "live transcript", "live selection keeps the completed draft");
    assert_eq!(live.cursor, 5, "live selection keeps the draft cursor");
    assert_eq!(
        live.history,
        vec!["older".to_owned(), "/voice setup sensevoice-small".to_owned()],
        "history keeps old entries and records the chosen command"
    );
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));

    // Preview completion: selection takes the same actual key + command path.
    let mut preview = State {
        draft: "preview base".into(),
        cursor: "preview base".len(),
        history: vec!["preview-old".into()],
        ..Default::default()
    };
    preview.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
    apply_preview_voice_transcription(&mut preview, &result("dictation"));
    assert_eq!(preview.draft, "preview base dictation");
    preview.cursor = 4;
    let (command, _) = terminal53_dispatch_voice_picker(
        &mut preview,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert_eq!(preview.draft, "preview base dictation", "preview selection keeps the completed draft");
    assert_eq!(preview.cursor, 4, "preview selection keeps the draft cursor");
    assert_eq!(
        preview.history,
        vec!["preview-old".to_owned(), "/voice setup sensevoice-small".to_owned()],
        "preview history keeps old entries and records the chosen command"
    );
    let saved = VoiceConfig::load();
    assert_eq!(
        (saved.source.as_str(), saved.native_model.as_str(), saved.external_profile.as_str()),
        ("local", "sensevoice-small", "")
    );
    rt.shutdown_background();
    Ok(())
}

#[test]
fn terminal53_voice_picker_selection_preserves_draft_cursor_history_after_cancellation() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_picker_selection_preserves_draft_cursor_history_after_cancellation",
        "LYON_TEST_VOICE_SELECT_CANCEL25",
    )? {
        return Ok(());
    }
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let pending = |handle: &tokio::runtime::Handle| {
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let waiting = gate.clone();
        let task: tokio::task::JoinHandle<Result<TranscriptionResult>> = handle.spawn(async move {
            waiting.notified().await;
            Ok(TranscriptionResult {
                text: "late".into(),
                raw_text: "late".into(),
                detected_language: "en".into(),
                backend_used: "test".into(),
                audio_ms: 0,
                stt_ms: 0,
                polished: false,
                notice: None,
            })
        });
        (gate, task)
    };

    // Live cancellation: Esc dismisses the picker first, next Esc cancels the STT job.
    let (gate, task) = pending(&handle);
    let mut stt = Some(task);
    let mut live = State {
        live: true,
        draft: "kept live draft".into(),
        cursor: 4,
        history: vec!["before-cancel".into()],
        ..Default::default()
    };
    live.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
    assert!(!voice_esc_cancels(&live, true, &esc));
    assert!(matches!(live.key(esc), Action::None));
    assert!(live.picker.is_none());
    assert!(stt.is_some() && !stt.as_ref().unwrap().is_finished());
    assert!(voice_esc_cancels(&live, true, &esc));
    if let Some(task) = stt.take() {
        task.abort();
    }
    assert!(stt.is_none());
    let mut out = Screen::new(Vec::new(), true);
    let mut rec = None;
    let mut live_mode = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        &mut live,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live_mode,
        &mut tick,
        &mut install,
        false,
        "config",
        true,
    )?;
    assert!(live.picker.is_some(), "/voice config reopens the picker after cancellation");
    let (command, _) = terminal53_dispatch_voice_picker(
        &mut live,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert_eq!(live.draft, "kept live draft");
    assert_eq!(live.cursor, 4);
    assert_eq!(
        live.history,
        vec!["before-cancel".to_owned(), "/voice setup sensevoice-small".to_owned()]
    );

    // Preview cancellation: Esc cancels pending STT, then the reopened picker selection.
    let (gate2, task2) = pending(&handle);
    let mut stt = Some(task2);
    let mut preview = State {
        draft: "kept preview draft".into(),
        cursor: 5,
        history: vec!["preview-before".into()],
        ..Default::default()
    };
    assert!(voice_esc_cancels(&preview, true, &esc));
    if voice_esc_cancels(&preview, true, &esc)
        && let Some(task) = stt.take()
    {
        task.abort();
    }
    assert!(stt.is_none());
    let mut out = Screen::new(Vec::new(), true);
    let mut rec = None;
    let mut live_mode = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        &mut preview,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live_mode,
        &mut tick,
        &mut install,
        false,
        "config",
        true,
    )?;
    assert!(preview.picker.is_some());
    let (command, _) = terminal53_dispatch_voice_picker(
        &mut preview,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert_eq!(preview.draft, "kept preview draft");
    assert_eq!(preview.cursor, 5);
    assert_eq!(
        preview.history,
        vec!["preview-before".to_owned(), "/voice setup sensevoice-small".to_owned()]
    );
    let saved = VoiceConfig::load();
    assert!(saved.external_profile.is_empty() && saved.native_model == "sensevoice-small", "V3 keeps the built-in model");
    drop(gate);
    drop(gate2);
    rt.shutdown_background();
    Ok(())
}

#[test]
fn steering_keys_queue_promotion_commands_reply_and_voice_live() {
    // 1. Alt+Enter and Ctrl+Enter map to Action::QueueFollowUp; Shift+Enter inserts newline.
    let mut s = State {
        draft: "next independent task".into(),
        cursor: "next independent task".len(),
        ..Default::default()
    };
    let alt_action = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert!(matches!(alt_action, Action::QueueFollowUp(ref t) if t == "next independent task"));
    assert!(s.draft.is_empty());

    s.draft = "ctrl followup".into();
    s.cursor = s.draft.len();
    let ctrl_action = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(matches!(ctrl_action, Action::QueueFollowUp(ref t) if t == "ctrl followup"));
    assert!(s.draft.is_empty());

    s.draft = "line1".into();
    s.cursor = s.draft.len();
    let shift_action = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    assert!(matches!(shift_action, Action::None));
    assert_eq!(s.draft, "line1\n");

    // 2. Slash command registration & /q menu order preservation.
    assert_eq!(parse("/steer fix lint", COMMANDS), Some((Command::Steer, "fix lint")));
    assert_eq!(parse("/steer mode all", COMMANDS), Some((Command::Steer, "mode all")));
    assert_eq!(parse("/later run bench", COMMANDS), Some((Command::FollowUp, "run bench")));
    assert_eq!(parse("/followup run bench", COMMANDS), Some((Command::FollowUp, "run bench")));
    let mut q_state = State {
        draft: "/q".into(),
        cursor: 2,
        ..Default::default()
    };
    assert_eq!(q_state.entries().iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["/q", "/quit", "/queue"]);

    // 3. /queue steer [n] promotion removes only the promoted item and preserves others.
    let mut queue = std::collections::VecDeque::from([
        Job::Compact { id: "s1".into() },
        Job::Turn { id: "s1".into(), prompt: "second item".into() },
        Job::Plan { id: "s1".into(), prompt: "third plan".into() },
    ]);
    // Compact cannot be promoted and stays in queue.
    assert!(promote_queued_to_steer(&mut queue, 1, |_| Ok(())).is_err());
    assert_eq!(queue.len(), 3);
    // Out of range fails safely.
    assert!(promote_queued_to_steer(&mut queue, 9, |_| Ok(())).is_err());
    // Failed steer callback leaves queue untouched.
    assert!(promote_queued_to_steer(&mut queue, 2, |_| Err("full".into())).is_err());
    assert_eq!(queue.len(), 3);
    // Successful promotion removes item #2 and passes exact prompt.
    let mut delivered = String::new();
    let (idx, promoted) = promote_queued_to_steer(&mut queue, 2, |p| {
        delivered = p;
        Ok(())
    })
    .unwrap();
    assert_eq!(idx, 2);
    assert_eq!(promoted, "second item");
    assert_eq!(delivered, "second item");
    assert_eq!(queue.len(), 2);

    // 4. Reply::update renders Event::Steered cleanly.
    let mut out = Screen::new(Vec::<u8>::new(), false);
    let mut reply = Reply::default();
    let mut status = String::new();
    reply
        .update(
            &mut out,
            Update::Steered {
                turn_id: "sess-ui".into(),
                checkpoint: "cp2_tool_wave_skip".into(),
                delivered: Vec::new(),
                queue_depth_after: 0,
                text: "switch to sqlite".into(),
                mode: "one-at-a-time".into(),
                skipped_tools: 2,
            },
            &mut status,
        )
        .unwrap();
    let rendered = String::from_utf8(out.writer).unwrap();
    assert!(rendered.contains("switch to sqlite"), "rendered: {rendered}");
    assert!(rendered.contains('2'), "should include skipped tool count: {rendered}");

    // 5. Voice Live mid-turn steering + TTS echo guard.
    let now = crate::log::now_ms();
    crate::voice_daemon::set_last_tts_stop_ms_for_test(now);
    assert!(crate::voice_daemon::ms_since_tts_stop().is_some());
    // Ultra-short echo within guard window is filtered.
    assert!(is_voice_echo_artifact("嗯。", Some(120)));
    assert!(!voice_live_should_steer(true, true, false, false, "好的", Some(100)));
    // Substantive command steers immediately when capture did not overlap TTS playback.
    assert!(voice_live_should_steer(true, true, false, false, "先别跑全量测试改跑单元测试", Some(80)));
    // Overlapping reply TTS capture (>=4 chars!) is unconditionally rejected for both reflex and busy steering.
    assert!(!voice_live_should_steer(true, true, false, true, "先别跑全量测试改跑单元测试", Some(2000)));
    assert!(!voice_reflex_allowed_for_capture(&crate::voice::VoiceConfig::default(), true, false, true));
    assert!(voice_reflex_allowed_for_capture(&crate::voice::VoiceConfig::default(), true, false, false));
    // After guard window, even short explicit commands steer.
    assert!(voice_live_should_steer(true, true, false, false, "改用B", Some(600)));
    // Incomplete transcript never auto-steers.
    assert!(!voice_live_should_steer(true, true, true, false, "先别跑全量测试改跑单元测试", None));
    // Idle turn does not use mid-turn steer path.
    assert!(!voice_live_should_steer(true, false, false, false, "开始新任务吧", None));

    // 6. Blocker 4 & 5: Continuous mid-turn voice rearm + idle TTS/echo guard.
    assert!(voice_live_can_rearm(true, false, false, false, false, None));
    assert!(voice_live_can_rearm(true, false, false, false, false, Some(VOICE_ECHO_GUARD_MS)));
    assert!(!voice_live_can_rearm(true, false, false, false, true, None));
    assert!(!voice_live_can_rearm(true, false, false, false, false, Some(VOICE_ECHO_GUARD_MS - 1)));
    assert!(!voice_live_can_rearm(true, true, false, false, false, None));
    assert!(!voice_live_can_rearm(true, false, true, false, false, None));
    assert!(!voice_live_can_rearm(true, false, false, true, false, None));
    assert!(!voice_live_can_rearm(false, false, false, false, false, None));

    // Idle autosend must enforce TTS/echo guard AND overlapping-TTS epoch invalidation.
    let live_cfg = crate::voice::VoiceConfig::default();
    assert!(
        !voice_idle_should_autosend(&live_cfg, true, false, false, false, "这是一个很长的播报回声测试", true, false, Some(0)),
        "active TTS in voice_live must never auto-send idle utterance"
    );
    assert!(
        !voice_idle_should_autosend(&live_cfg, true, false, false, false, "好的", false, false, Some(150)),
        "post-TTS short echo tail must never auto-send idle utterance"
    );
    // Overlapping TTS epoch invalidation: even if STT finishes >450ms after TTS ended, a
    // recording that overlapped reply TTS playback MUST NOT auto-send.
    assert!(voice_capture_overlapped_tts(1, 2));
    assert!(!voice_capture_overlapped_tts(2, 2));
    assert!(
        !voice_idle_should_autosend(&live_cfg, true, false, false, false, "刚才回复里读出来的完整长句子", false, true, Some(2000)),
        "capture overlapping reply TTS must be invalidated even after the 450ms post-TTS window"
    );
    assert!(
        voice_idle_should_autosend(&live_cfg, true, false, false, false, "帮我检查一下今天的提交", false, false, Some(600)),
        "genuine idle speech after echo window auto-sends cleanly"
    );

    // 8. R3 CP3 overflow preservation: previously accepted leftover steers are NEVER dropped
    //    or overwritten even when the outer follow-up queue already holds 8 items.
    let mut full_queue: std::collections::VecDeque<Job> = (1..=8)
        .map(|i| Job::Turn {
            id: "sess-full".into(),
            prompt: format!("followup-{i}"),
        })
        .collect();
    let ch = crate::engine::SteeringChannel::new(crate::engine::DeliveryMode::OneAtATime);
    ch.push_steer("accepted-steer-1", crate::engine::SteeringSource::Terminal).unwrap();
    ch.push_steer("accepted-steer-2", crate::engine::SteeringSource::Broker).unwrap();
    let leftovers = ch.close_and_drain_remaining();
    let preserved = preserve_accepted_steers(&mut full_queue, "sess-full", leftovers);
    assert_eq!(preserved, vec!["accepted-steer-1", "accepted-steer-2"]);
    assert_eq!(full_queue.len(), 10, "all 8 existing follow-ups + 2 accepted steers must be preserved");
    assert_eq!(full_queue[0].steerable_prompt().as_deref(), Some("accepted-steer-1"));
    assert_eq!(full_queue[1].steerable_prompt().as_deref(), Some("accepted-steer-2"));
    assert_eq!(full_queue[2].steerable_prompt().as_deref(), Some("followup-1"));
    assert_eq!(full_queue[9].steerable_prompt().as_deref(), Some("followup-8"));

    // 7. Blocker 3: submit_steer returns SteerOutcome::Closed when turn channel is closed.
    let mut peer = SessionPeer::None;
    let mut closed_state = State::default();
    let mut closed_out = Screen::new(Vec::<u8>::new(), false);
    let outcome = submit_steer(
        &mut closed_out,
        &mut closed_state,
        None,
        &mut peer,
        "fallback prompt".into(),
        crate::engine::SteeringSource::Terminal,
        true,
    )
    .unwrap();
    assert_eq!(outcome, SteerOutcome::Closed);
    assert!(closed_state.draft.is_empty(), "Closed fallback must not emit failure or mutate draft");

    crate::voice_daemon::set_last_tts_stop_ms_for_test(0);
}

