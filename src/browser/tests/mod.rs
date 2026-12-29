use super::*;

async fn hanging_cdp_ws_url() -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let request = String::from_utf8_lossy(&buf);
        let key = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim().to_owned())
            })
            .unwrap();
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            ws_accept_key(&key)
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut sink = [0u8; 1024];
        while let Ok(n) = stream.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
    });
    format!("ws://{addr}/devtools/page/test")
}

fn idle_child() -> Child {
    let mut cmd;
    #[cfg(windows)]
    {
        cmd = Command::new("cmd");
        cmd.args(["/C", "ping -n 31 127.0.0.1 > NUL"]);
    }
    #[cfg(not(windows))]
    {
        cmd = Command::new("sleep");
        cmd.arg("30");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::platform::own_group(&mut cmd);
    cmd.kill_on_drop(true).spawn().unwrap()
}

#[tokio::test]
async fn cdp_timeout_marks_session_broken() {
    let ws_url = hanging_cdp_ws_url().await;
    let ws = WsClient::connect(&ws_url).await.unwrap();
    let user_data_dir = std::env::temp_dir().join(format!(
        "lyon-browser-timeout-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&user_data_dir).unwrap();
    let mut session = BrowserSession {
        _process: BrowserProcess::new(idle_child(), user_data_dir).unwrap(),
        ws,
        next_id: 1,
        page_enabled: false,
        broken: false,
    };
    let result = session
        .send_cdp_with_timeout(
            "Runtime.evaluate",
            json!({}),
            None,
            Duration::from_millis(150),
        )
        .await;
    assert!(
        result.unwrap_err().to_string().contains("timed out"),
        "expected a CDP timeout"
    );
    assert!(
        session.broken,
        "CDP timeout must mark the session broken"
    );
    drop(session);
}

#[cfg(target_os = "linux")]
fn process_running(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next());
            !matches!(state, Some('Z') | Some('X'))
        }
        Err(_) => false,
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancel_during_launch_cleans_profile_and_process_group() {
    use std::os::unix::fs::PermissionsExt;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (handshake_tx, handshake_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf).await;
        let body = format!(
            r#"[{{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/test"}}]"#
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        drop(stream);
        let (mut ws_stream, _) = listener.accept().await.unwrap();
        let _ = handshake_tx.send(());
        let mut sink = [0u8; 1024];
        while let Ok(n) = ws_stream.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
    });

    let base = std::env::temp_dir().join(format!(
        "lyon-browser-cancel-test-{}-{}",
        std::process::id(),
        PROFILE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let script_path = base.join("fake-chromium");
    let profile_path_file = base.join("profile.path");
    let grandchild_pid_file = base.join("grandchild.pid");
    let child_pid_file = base.join("child.pid");
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\necho $$ > '{}'\nfor arg in \"$@\"; do\n  case \"$arg\" in --user-data-dir=*) printf '%s' \"${{arg#--user-data-dir=}}\" > '{}' ;; esac\ndone\necho 'DevTools listening on ws://127.0.0.1:{}/devtools/browser/test' >&2\nwait\n",
            grandchild_pid_file.display(),
            child_pid_file.display(),
            profile_path_file.display(),
            port,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let handle = tokio::spawn(BrowserSession::launch_with_bin(script_path));
    let deadline = Instant::now() + Duration::from_secs(3);
    let (profile_dir, grandchild_pid) = loop {
        let profile = std::fs::read_to_string(&profile_path_file)
            .ok()
            .map(|s| PathBuf::from(s.trim()));
        let grandchild = std::fs::read_to_string(&grandchild_pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        if let (Some(profile), Some(grandchild)) = (profile, grandchild) {
            break (profile, grandchild);
        }
        assert!(Instant::now() < deadline, "fake Chromium did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    tokio::time::timeout(Duration::from_secs(3), handshake_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(profile_dir.exists());
    assert!(process_running(grandchild_pid));

    handle.abort();
    let _ = handle.await;

    let deadline = Instant::now() + Duration::from_secs(2);
    while (profile_dir.exists() || process_running(grandchild_pid))
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let profile_removed = !profile_dir.exists();
    let grandchild_running = process_running(grandchild_pid);
    if grandchild_running {
        unsafe {
            libc::kill(grandchild_pid, libc::SIGKILL);
        }
    }
    let _ = std::fs::remove_dir_all(&profile_dir);
    let _ = std::fs::remove_dir_all(&base);
    assert!(
        profile_removed,
        "profile directory leaked after cancelling launch"
    );
    assert!(
        !grandchild_running,
        "process group survived cancelling launch"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn drop_kills_process_group_and_removes_profile() {
    use std::os::unix::fs::PermissionsExt;

    let base = std::env::temp_dir().join(format!(
        "lyon-browser-drop-test-{}-{}",
        std::process::id(),
        PROFILE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&base);
    let profile_dir = base.join("profile");
    std::fs::create_dir_all(&profile_dir).unwrap();
    std::fs::write(profile_dir.join("marker"), b"x").unwrap();
    let script_path = base.join("fake-chromium");
    let grandchild_pid_path = base.join("grandchild.pid");
    let child_pid_path = base.join("child.pid");
    std::fs::write(
        &script_path,
        "#!/bin/sh\nsleep 30 &\necho $! > \"$LYON_TEST_GRANDCHILD_PID\"\necho $$ > \"$LYON_TEST_CHILD_PID\"\nwait\n",
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cmd = browser_command(&script_path, &profile_dir);
    cmd.env("LYON_TEST_GRANDCHILD_PID", &grandchild_pid_path)
        .env("LYON_TEST_CHILD_PID", &child_pid_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let child = cmd.spawn().unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let (grandchild_pid, child_pid) = loop {
        let grandchild = std::fs::read_to_string(&grandchild_pid_path)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        let direct = std::fs::read_to_string(&child_pid_path)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        if let (Some(grandchild), Some(direct)) = (grandchild, direct) {
            break (grandchild, direct);
        }
        assert!(
            Instant::now() < deadline,
            "fake Chromium did not write its pid files"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(Some(child_pid), child.id().map(|pid| pid as i32));
    assert!(process_running(grandchild_pid));

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let stream = TcpStream::connect(addr).await.unwrap();
    let session = BrowserSession {
        _process: BrowserProcess::new(child, profile_dir.clone()).unwrap(),
        ws: WsClient {
            stream,
            read_buf: Vec::new(),
        },
        next_id: 1,
        page_enabled: false,
        broken: false,
    };
    drop(session);

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut running = process_running(grandchild_pid);
    while running && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        running = process_running(grandchild_pid);
    }
    let profile_removed = !profile_dir.exists();
    if running {
        unsafe {
            libc::kill(grandchild_pid, libc::SIGKILL);
        }
    }
    let _ = std::fs::remove_dir_all(&base);
    assert!(
        !running,
        "grandchild in the browser process group survived Drop"
    );
    assert!(
        profile_removed,
        "profile directory was not removed on Drop"
    );
}

#[tokio::test]
#[ignore = "requires a launchable Chromium"]
async fn click_requires_a_hit_and_sends_trusted_mouse_events() {
    let browser = super::Browser::new();
    browser.eval(r#"
            document.body.innerHTML = `
                <button id=hidden hidden>hidden</button>
                <div style="opacity:0"><button id=transparent>transparent</button></div>
                <button id=disabled disabled>disabled</button>
                <button id=aria aria-disabled=true>disabled</button>
                <button id=none style="pointer-events:none">none</button>
                <div style="position:relative">
                    <button id=covered>covered</button><div style="position:absolute;inset:0"></div>
                </div>
                <div style="height:200vh"></div>
                <button id=go><span>Go</span></button>`;
            window.eventsSeen = [];
            for (const type of ['mousedown', 'mouseup', 'click']) {
                document.addEventListener(type, e => eventsSeen.push([e.type, e.isTrusted, e.target.tagName]));
            }
        "#).await.unwrap();
    for selector in ["#missing", "#hidden", "#transparent", "#disabled", "#aria", "#none", "#covered", "#go"] {
        let result = browser.click(selector).await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result).unwrap(),
            serde_json::json!({"found": selector == "#go", "selector": selector})
        );
    }
    assert_eq!(
        browser.eval("window.eventsSeen").await.unwrap(),
        r#"[["mousedown",true,"SPAN"],["mouseup",true,"SPAN"],["click",true,"SPAN"]]"#
    );
}

#[test]
fn url_validation_blocks_private_and_non_http_unless_allowed() {
    // Allowed public http/https
    assert!(validate_url_syntax("https://example.com/path", false).is_ok());
    assert!(validate_url_syntax("http://93.184.216.34/", false).is_ok());

    // Blocked schemes
    assert!(validate_url_syntax("file:///etc/passwd", false).is_err());
    assert!(validate_url_syntax("javascript:alert(1)", false).is_err());
    assert!(validate_url_syntax("data:text/html,hi", false).is_err());
    assert!(validate_url_syntax("ftp://example.com", false).is_err());

    // Blocked credentials
    assert!(validate_url_syntax("https://user:pass@example.com/", false).is_err());

    // Blocked loopback & private IPs when allow_localhost == false
    for blocked in [
        "http://127.0.0.1:8080/",
        "http://localhost:3000/",
        "http://sub.localhost/",
        "http://[::1]:8080/",
        "http://10.0.0.1/",
        "http://172.16.0.1/",
        "http://192.168.1.1/",
        "http://169.254.169.254/latest/meta-data/",
        "http://0.0.0.0/",
    ] {
        assert!(
            validate_url_syntax(blocked, false).is_err(),
            "expected {blocked} to be blocked"
        );
    }

    // Allowed when allow_localhost == true
    assert!(validate_url_syntax("http://127.0.0.1:8080/", true).is_ok());
    assert!(validate_url_syntax("http://localhost:3000/", true).is_ok());
    assert!(validate_url_syntax("http://[::1]:8080/", true).is_ok());
    // Still blocks non-http(s) even when allow_localhost == true
    assert!(validate_url_syntax("file:///etc/passwd", true).is_err());
}

#[test]
fn rfc6455_websocket_handshake_and_frame_roundtrip() {
    // Official RFC 6455 §1.3 handshake vector
    assert_eq!(
        ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );

    // Small frame (<126 bytes)
    let mask = [0x37, 0xfa, 0x21, 0x3d];
    let mut buf = encode_ws_frame(0x1, b"Hello, CDP!", mask);
    let frame = decode_ws_frame(&mut buf).unwrap().unwrap();
    assert!(buf.is_empty());
    assert!(frame.fin);
    assert_eq!(frame.opcode, 0x1);
    assert_eq!(frame.payload, b"Hello, CDP!");

    // Medium frame (16-bit length, >= 126 bytes)
    let medium = vec![b'A'; 300];
    let mut buf = encode_ws_frame(0x1, &medium, [1, 2, 3, 4]);
    // Partial buffer returns Ok(None)
    let mut partial = buf[..10].to_vec();
    assert!(decode_ws_frame(&mut partial).unwrap().is_none());
    let frame = decode_ws_frame(&mut buf).unwrap().unwrap();
    assert_eq!(frame.payload, medium);

    // Large frame (64-bit length, > 65535 bytes)
    let large = vec![b'Z'; 70_000];
    let mut buf = encode_ws_frame(0x1, &large, [9, 8, 7, 6]);
    let frame = decode_ws_frame(&mut buf).unwrap().unwrap();
    assert_eq!(frame.payload, large);

    // Base64 roundtrip
    let sample = b"\x89PNG\r\n\x1a\n\x00\x01\x02\xff";
    assert_eq!(base64_decode(&base64_encode(sample)).unwrap(), sample);
}

#[test]
fn binary_discovery_prefers_env_then_playwright_then_path() {
    let base = std::env::temp_dir().join(format!(
        "lyon-browser-discover-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let fake_home = base.join("home");
    let fake_path_dir = base.join("bin");
    let env_bin = base.join("custom-chrome");
    let headless_old = fake_home.join(
        ".cache/ms-playwright/chromium_headless_shell-1200/chrome-headless-shell-linux64/chrome-headless-shell",
    );
    let headless_new = fake_home.join(
        ".cache/ms-playwright/chromium_headless_shell-1259/chrome-headless-shell-linux64/chrome-headless-shell",
    );
    let full_chrome = fake_home.join(
        ".cache/ms-playwright/chromium-1259/chrome-linux64/chrome",
    );
    let path_chrome = fake_path_dir.join("chromium");

    for p in [&env_bin, &headless_old, &headless_new, &full_chrome, &path_chrome] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"#!/bin/sh\n").unwrap();
    }

    // 1. LYON_CHROME_BIN wins
    assert_eq!(
        discover_binary_with_platform(
            false,
            Some(env_bin.clone()),
            Some(fake_home.clone()),
            Some(fake_path_dir.as_os_str().to_owned())
        ),
        Some(env_bin)
    );

    // 2. Latest playwright headless_shell wins over older & full chrome & PATH
    assert_eq!(
        discover_binary_with_platform(
            false,
            None,
            Some(fake_home.clone()),
            Some(fake_path_dir.as_os_str().to_owned())
        ),
        Some(headless_new.clone())
    );

    // 3. Removing headless_shell falls back to playwright full chromium
    std::fs::remove_file(&headless_old).unwrap();
    std::fs::remove_file(&headless_new).unwrap();
    assert_eq!(
        discover_binary_with_platform(
            false,
            None,
            Some(fake_home.clone()),
            Some(fake_path_dir.as_os_str().to_owned())
        ),
        Some(full_chrome.clone())
    );

    // 4. Removing playwright falls back to PATH
    std::fs::remove_file(&full_chrome).unwrap();
    assert_eq!(
        discover_binary_with_platform(
            false,
            None,
            Some(fake_home),
            Some(fake_path_dir.as_os_str().to_owned())
        ),
        Some(path_chrome)
    );

    let _ = std::fs::remove_dir_all(&base);
}

fn touch(path: &std::path::Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"exe").unwrap();
}

#[test]
fn windows_discovery_ranks_revisions_and_skips_bad_candidates() {
    let base = std::env::temp_dir().join(format!(
        "lyon-win-discover-{}-",
        std::process::id()
    ))
    .join("用户 Local App");
    let _ = std::fs::remove_dir_all(&base);
    let local = base.join("LocalAppData");
    let pf = base.join("Program Files");
    let pw = local.join("ms-playwright");
    let old_full = pw.join("chromium-999/chrome-win/chrome.exe");
    let new_full = pw.join("chromium-1000/chrome-win64/chrome.exe");
    touch(&old_full);
    touch(&new_full);
    assert_eq!(
        discover_windows(None, Some(&local), Some(&pf), None, None),
        Some(new_full.clone()),
        "numeric 1000 must beat 999"
    );

    // A non-file newer candidate is skipped.
    std::fs::create_dir_all(pw.join("chromium-2000/chrome-win64/chrome.exe")).unwrap();
    assert_eq!(
        discover_windows(None, Some(&local), Some(&pf), None, None),
        Some(new_full.clone())
    );

    // Legacy and current headless-shell layouts take precedence over full chromium.
    let legacy = pw.join("chromium_headless_shell-50/chrome-win/headless_shell.exe");
    touch(&legacy);
    assert_eq!(
        discover_windows(None, Some(&local), Some(&pf), None, None),
        Some(legacy)
    );
    let current = pw.join(
        "chromium_headless_shell-1000/chrome-headless-shell-win64/chrome-headless-shell.exe",
    );
    touch(&current);
    assert_eq!(
        discover_windows(None, Some(&local), Some(&pf), None, None),
        Some(current)
    );

    // Installed browser beats Playwright; an invalid explicit override beats neither.
    let installed = pf.join("Google/Chrome/Application/chrome.exe");
    touch(&installed);
    assert_eq!(
        discover_windows(None, Some(&local), Some(&pf), None, None),
        Some(installed.clone())
    );
    assert_eq!(
        discover_windows(
            Some(base.join("missing.exe")),
            Some(&local),
            Some(&pf),
            None,
            None
        ),
        None
    );
    assert_eq!(
        discover_windows(
            Some(installed.clone()),
            Some(&local),
            Some(&pf),
            None,
            None
        ),
        Some(installed)
    );

    // PATH-only Edge and missing HOME.
    let path_dir = base.join("path dir");
    let edge = path_dir.join("msedge.exe");
    touch(&edge);
    let path_var = std::env::join_paths([&path_dir]).unwrap();
    assert_eq!(
        discover_windows(None, None, None, None, Some(path_var.clone())),
        Some(edge.clone())
    );
    assert_eq!(
        discover_binary_with_platform(false, None, None, Some(path_var.clone())),
        None,
        "Linux PATH lookup does not treat msedge.exe as a Linux browser"
    );
    assert_eq!(
        discover_binary_with_platform(true, None, None, Some(path_var)),
        Some(edge),
        "Windows PATH lookup accepts msedge.exe"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn profile_removal_retries_and_reports_exhaustion() {
    let base = std::env::temp_dir().join(format!("lyon-profile-remove-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let profile = base.join("profile");
    let unrelated = base.join("unrelated");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&unrelated).unwrap();
    std::fs::write(profile.join("Cookies"), b"x").unwrap();
    std::fs::write(unrelated.join("keep"), b"y").unwrap();
    let mut calls = 0;
    remove_profile_dir_with(&profile, 4, Duration::ZERO, |path| {
        calls += 1;
        if calls < 3 {
            Err(std::io::Error::from_raw_os_error(32))
        } else {
            std::fs::remove_dir_all(path)
        }
    })
    .unwrap();
    assert_eq!(calls, 3);
    assert!(!profile.exists());
    assert!(unrelated.join("keep").exists());

    std::fs::create_dir_all(&profile).unwrap();
    let mut persistent_calls = 0;
    let error = remove_profile_dir_with(&profile, 3, Duration::ZERO, |_| {
        persistent_calls += 1;
        Err(std::io::Error::from_raw_os_error(5))
    })
    .unwrap_err();
    assert_eq!(persistent_calls, 3);
    assert_eq!(error.raw_os_error(), Some(5));
    assert!(profile.exists());
    let _ = std::fs::remove_dir_all(&base);
}
