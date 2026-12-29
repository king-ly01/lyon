use super::*;

mod part2;
#[allow(unused_imports)]
pub(crate) use part2::*;
mod part3;
#[allow(unused_imports)]
pub(crate) use part3::*;
mod part4;
#[allow(unused_imports)]
pub(crate) use part4::*;

pub(crate) const WIDTHS: [usize; 15] = [1,20,40,58,59,60,75,76,80,89,90,119,120,160,240];

pub(crate) fn render(src: &str, width: usize, color: bool, step: usize) -> String {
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
pub(crate) fn pinned_dock_and_live_task_panel_render_cleanly() {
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
pub(crate) fn banner_dock_status_and_model_cursor() {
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
pub(crate) fn stream_copy_and_wrap() {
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
pub(crate) fn eight_columns_and_numeric_alignment() {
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
pub(crate) fn thought_and_partial_tool_identity() {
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

pub(crate) fn terminal53_voice_call(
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

pub(crate) fn terminal53_wait_install(rt: &tokio::runtime::Runtime, install: &VoiceInstall) {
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

pub(crate) fn voice_child_dirs(root: &Path) {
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

pub(crate) fn voice_child_command(test_name: &str, marker: &str, root: &Path, empty_path: bool) -> Result<std::process::Command> {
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

pub(crate) fn voice_isolated_child(test_name: &str, marker: &str) -> Result<bool> {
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

pub(crate) fn voice_wait(timeout: std::time::Duration, mut ready: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if ready() { return true; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    ready()
}

pub(crate) fn voice_staging(root: &Path) -> Vec<std::path::PathBuf> {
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

pub(crate) fn voice_archive(_root: &Path, files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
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

pub(crate) fn voice_runtime_archive_parts() -> (&'static str, &'static str) {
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

pub(crate) fn voice_mirror_archives(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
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
pub(crate) fn voice_refusing_proxy() -> Result<(String, std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>)> {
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
pub(crate) fn voice_child_proxy(command: &mut std::process::Command, proxy: &str) {
    for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "https_proxy", "http_proxy", "all_proxy"] {
        command.env(name, proxy);
    }
    command.env("NO_PROXY", "127.0.0.1,localhost");
    command.env("no_proxy", "127.0.0.1,localhost");
}

pub(crate) fn voice_loopback_mirror(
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

pub(crate) fn terminal53_install_voice_fixture(model_id: &str) -> Result<()> {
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

pub(crate) fn write_voice_profile(name: &str, base_url: &str, model: &str) -> Result<()> {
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
pub(crate) fn tri51_fixture(test: impl FnOnce(&tokio::runtime::Runtime, &Path) -> Result<()>) -> Result<()> {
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

pub(crate) fn tri51_previous() -> crate::voice::VoiceConfig {
    crate::voice::VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), autosend: true, ..Default::default() }
}

pub(crate) fn tri51_complete(rt: &tokio::runtime::Runtime, ok: bool) -> Result<String> {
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

pub(crate) fn tri51_command(rt: &tokio::runtime::Runtime, cmd: &str) -> Result<String> {
    let mut install = VoiceInstall::default();
    let text = terminal53_voice_install_call(cmd, &mut State::default(), rt.handle(), &mut install)?;
    assert!(install.pending().is_none(), "unexpected download: {text}");
    Ok(text)
}

#[test]
pub(crate) fn tri51_first_time_failed_install_says_no_model_selected() -> Result<()> {
    tri51_fixture(|rt, path| {
        let text = tri51_complete(rt, false)?;
        // V3: there is no model menu any more; the single built-in candidate is simply not ready.
        assert!(text.contains("下载失败") && text.contains("未就绪") && !text.contains('✓') && !path.exists(), "{text}");
        Ok(())
    })
}

#[test]
pub(crate) fn tri51_configured_user_failure_keeps_naming_active_model() -> Result<()> {
    tri51_fixture(|rt, _| {
        terminal53_install_voice_fixture("sensevoice-small")?;
        tri51_previous().save()?;
        let text = tri51_complete(rt, false)?;
        assert!(text.contains("已保留原有语音配置：本地(sensevoice-small)") && text.contains("fixture-download-error"), "{text}");
        Ok(())
    })
}

#[test]
pub(crate) fn tri51_use_local_failed_install_keeps_previous_model() -> Result<()> {
    tri51_fixture(|rt, path| {
        tri51_previous().save()?;
        let before = std::fs::read(path)?;
        assert!(tri51_complete(rt, false)?.contains("下载失败"));
        assert_eq!(std::fs::read(path)?, before);
        Ok(())
    })
}

#[cfg(unix)]
pub(crate) fn tri51_block_save(installed_now: bool) -> Result<()> {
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
pub(crate) fn tri51_use_local_ready_model_save_failure_restores_previous_model() -> Result<()> { tri51_block_save(false) }

#[cfg(unix)]
#[test]
pub(crate) fn tri51_use_local_installed_then_save_failure_restores_previous_model() -> Result<()> { tri51_block_save(true) }

#[test]
pub(crate) fn tri51_use_local_successful_install_saves_once() -> Result<()> {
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
pub(crate) fn tri51_use_local_installed_model_switches_without_download() -> Result<()> {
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
pub(crate) fn tri51_use_local_rejects_unknown_model_without_changes() -> Result<()> {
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
pub(crate) fn tri51_voice_model_and_use_entries_produce_same_config() -> Result<()> {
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
pub(crate) fn tri51_voice_model_external_target_unresolvable_is_not_found() -> Result<()> {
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
pub(crate) fn tri51_runtime_key_not_persisted() -> Result<()> {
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
pub(crate) fn terminal53_voice_config_ready_states() {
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
pub(crate) fn terminal53_voice_config_picker_lists_builtins_and_connect_option() {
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
pub(crate) fn terminal53_voice_bare_command_only_opens_config() -> Result<()> {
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
