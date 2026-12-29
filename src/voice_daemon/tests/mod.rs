use super::*;

/// An existing daemon log that is a regular file is forced to exactly 0600
/// (0644, 0755 and 0400 alike) through its open descriptor; a planted FIFO or
/// directory at the log path is refused, not written. Runs in a child process
/// with its own `LYON_VOICE_DIR` so the environment is never mutated in-process.
#[cfg(unix)]
#[test]
fn daemon_log_is_regular_file_and_exactly_0600() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if std::env::var_os("LYON_TEST_DAEMON_LOG_CHILD").is_none() {
        let root = std::env::temp_dir().join(format!("lyon-daemon-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "voice_daemon::tests::daemon_log_is_regular_file_and_exactly_0600", "--nocapture"])
            .env("LYON_TEST_DAEMON_LOG_CHILD", "1")
            .env("LYON_VOICE_DIR", &root)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        return;
    }
    let path = daemon_log_path().expect("first open creates the log");
    let mode_of = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode_of(&path), 0o600, "created 0600");
    for planted in [0o644u32, 0o755, 0o400, 0o666, 0o1600] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(planted)).unwrap();
        let again = daemon_log_path().unwrap_or_else(|e| panic!("mode {planted:o}: {e}"));
        assert_eq!(again, path);
        assert_eq!(mode_of(&path), 0o600, "mode {planted:o} is forced back to exactly 0600");
    }
    std::fs::remove_file(&path).unwrap();
    // A FIFO at the log path is refused without hanging (O_NONBLOCK) and never written.
    let mut cmd = std::process::Command::new("mkfifo");
    cmd.arg(&path);
    if cmd.status().map(|s| s.success()).unwrap_or(false) {
        let err = daemon_log_path().expect_err("a FIFO at the log path is refused");
        assert!(err.to_string().contains("普通文件"), "{err}");
        assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_fifo(), "the FIFO is left alone");
        std::fs::remove_file(&path).unwrap();
    }
    // A directory at the log path is refused as well.
    std::fs::create_dir(&path).unwrap();
    let err = daemon_log_path().expect_err("a directory at the log path is refused");
    assert!(err.to_string().contains("普通文件"), "{err}");
    std::fs::remove_dir(&path).unwrap();
}

/// The validated append descriptor is kept: while it is held the log path
/// still names the checked inode, and a path swapped for another file (or a
/// symlink) is detected instead of being written through.
#[cfg(unix)]
#[test]
fn daemon_log_identity_survives_while_held() {
    use std::os::unix::fs::MetadataExt;
    if std::env::var_os("LYON_TEST_DAEMON_LOG_ID_CHILD").is_none() {
        let root = std::env::temp_dir().join(format!("lyon-daemon-log-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "voice_daemon::tests::daemon_log_identity_survives_while_held", "--nocapture"])
            .env("LYON_TEST_DAEMON_LOG_ID_CHILD", "1")
            .env("LYON_VOICE_DIR", &root)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        return;
    }
    let root = std::env::var_os("LYON_VOICE_DIR").map(PathBuf::from).expect("the child runs with its own voice dir");
    let log = daemon_log().expect("first open creates the log");
    assert!(log.verify_same_file().is_ok(), "a fresh log verifies");
    let swapped = root.join("swapped.log");
    std::fs::write(&swapped, b"other").unwrap();
    std::fs::rename(&swapped, &log.path).unwrap();
    let err = log.verify_same_file().expect_err("a swapped log path is refused");
    assert!(err.to_string().contains("已被替换"), "{err}");
    assert_eq!(std::fs::read_to_string(&log.path).unwrap(), "other", "the foreign file is never written");
    std::fs::remove_file(&log.path).unwrap();
    let victim = root.join("victim");
    std::fs::write(&victim, b"victim").unwrap();
    std::os::unix::fs::symlink(&victim, &log.path).unwrap();
    assert!(log.verify_same_file().is_err(), "a symlink at the log path is refused");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim");
    std::fs::remove_file(&log.path).unwrap();
    // The held inode is gone: the stale handle now points at an unlinked file,
    // so it must stop verifying even though the pathname exists again.
    let held_ino = log.file.metadata().unwrap().ino();
    let restored = daemon_log().expect("the path is free again");
    assert!(restored.verify_same_file().is_ok());
    assert_ne!(restored.file.metadata().unwrap().ino(), held_ino, "a new inode was created");
    assert!(log.verify_same_file().is_err(), "the stale handle no longer matches the path");
}

/// The daemon inherits the validated descriptor as its stdout/stderr and never
/// opens the log by pathname: a child writing to those sinks lands in the inode
/// that passed the checks, and a path swapped after the spawn is never written
/// to, so no reopen race remains. Runs in a child process with its own
/// `LYON_VOICE_DIR` so the environment is never mutated in-process.
#[cfg(unix)]
#[test]
fn daemon_writes_to_the_validated_inode_not_the_path() {
    use std::os::unix::fs::MetadataExt;
    if std::env::var_os("LYON_TEST_DAEMON_LOG_SINK_CHILD").is_none() {
        let root = std::env::temp_dir().join(format!("lyon-daemon-log-sink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "voice_daemon::tests::daemon_writes_to_the_validated_inode_not_the_path", "--nocapture"])
            .env("LYON_TEST_DAEMON_LOG_SINK_CHILD", "1")
            .env("LYON_VOICE_DIR", &root)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        return;
    }
    let root = std::env::var_os("LYON_VOICE_DIR").map(PathBuf::from).expect("the child runs with its own voice dir");
    let log = daemon_log().expect("first open creates the log");
    let validated_ino = log.file.metadata().unwrap().ino();
    let (stdout, stderr) = log.sinks().expect("the descriptor is duplicated for the child");
    // The swap happens after the descriptor is secured: a child reopening the
    // path would write here, the inherited descriptor must not.
    let swapped = root.join("swapped.log");
    std::fs::write(&swapped, b"").unwrap();
    std::fs::rename(&swapped, &log.path).unwrap();
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", "printf out; printf err >&2"])
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .status()
        .expect("the child runs");
    assert!(status.success());
    assert_eq!(std::fs::read_to_string(&log.path).unwrap(), "", "the replacement file at the path is never written");
    // The held descriptor still names the validated inode, and it received the
    // child's bytes (its size grew, read through the descriptor, not the path).
    let held = log.file.metadata().unwrap();
    assert_eq!(held.ino(), validated_ino, "the held descriptor still names the validated inode");
    assert!(held.len() >= 6, "the child's stdout and stderr landed in the validated inode: {} bytes", held.len());
    assert!(log.verify_same_file().is_err(), "the swap is still detected for liveness");
    let _ = std::fs::remove_dir_all(&root);
}

/// A log owned by another user is refused by the append descriptor's own
/// check. Only root can create such a file, so the test is a no-op otherwise;
/// it runs in a child process with its own `LYON_VOICE_DIR` as above.
#[cfg(unix)]
#[test]
fn daemon_log_append_refuses_a_foreign_owned_file() {
    let uid = unsafe { libc::getuid() };
    if uid != 0 {
        return;
    }
    if std::env::var_os("LYON_TEST_DAEMON_LOG_FOREIGN_CHILD").is_none() {
        let root = std::env::temp_dir().join(format!("lyon-daemon-log-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "voice_daemon::tests::daemon_log_append_refuses_a_foreign_owned_file", "--nocapture"])
            .env("LYON_TEST_DAEMON_LOG_FOREIGN_CHILD", "1")
            .env("LYON_VOICE_DIR", &root)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        return;
    }
    let log = daemon_log().expect("first open creates the log");
    std::fs::remove_file(&log.path).unwrap();
    // Owned by `nobody` (uid 65534 on Linux, -2 on macOS), 0600, so only the
    // owner check on the append descriptor can tell it apart from ours.
    let foreign_uid: libc::uid_t = 65534;
    let path = std::ffi::CString::new(log.path.as_os_str().as_encoded_bytes()).unwrap();
    std::fs::write(&log.path, b"foreign").unwrap();
    assert_eq!(unsafe { libc::chown(path.as_ptr(), foreign_uid, libc::gid_t::MAX) }, 0);
    let err = daemon_log().err().expect("a foreign-owned log is refused");
    assert!(err.to_string().contains("不属于当前用户"), "{err}");
    assert_eq!(std::fs::read_to_string(&log.path).unwrap(), "foreign", "never written");
    // The same file, chowned back to us, is accepted again.
    assert_eq!(unsafe { libc::chown(path.as_ptr(), uid, libc::gid_t::MAX) }, 0);
    assert!(daemon_log().is_ok(), "our own file is accepted again");
    std::fs::remove_file(&log.path).unwrap();
}

#[test]
fn ws_frame_encoder_handles_small_and_medium_payloads() {
    let mask = [0x11, 0x22, 0x33, 0x44];
    let small = encode_ws_client_frame(0x01, b"Done", mask);
    assert_eq!(small[0], 0x81);
    assert_eq!(small[1], 0x80 | 4);
    assert_eq!(&small[2..6], &mask);
    let unmasked: Vec<u8> = small[6..]
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[i & 3])
        .collect();
    assert_eq!(unmasked, b"Done");

    let med_payload = vec![0xABu8; 300];
    let med = encode_ws_client_frame(0x02, &med_payload, mask);
    assert_eq!(med[0], 0x82);
    assert_eq!(med[1], 0x80 | 126);
    assert_eq!(u16::from_be_bytes([med[2], med[3]]), 300);
    assert_eq!(med.len(), 2 + 2 + 4 + 300);
}

#[test]
fn workspace_term_restorer_fixes_phonetics_casing_and_cjk_spacing() {
    let tmp = std::env::temp_dir().join(format!("lyon-ws-terms-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    let _ = std::fs::write(tmp.join("Cargo.toml"), "");
    let _ = std::fs::write(tmp.join("voice_daemon.rs"), "");

    let out = restore_workspace_terms(
        "帮 我 看 一 下 莱昂 的 cargo.toml 和 github 同步",
        Some(&tmp),
    );
    assert!(out.contains("Lyon"), "got: {out}");
    assert!(out.contains("Cargo.toml"), "got: {out}");
    assert!(out.contains("GitHub"), "got: {out}");
    assert!(
        out.contains("帮我看一下"),
        "CJK spacing should collapse: {out}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn speech_summarizer_strips_markdown_tables_and_code_blocks() {
    let md = "## 检查结果\n\n磁盘剩余 **437 GB**，运行正常。\n```bash\ndf -h\n```\n| col | val |\n|---|---|\n| a | b |\n无需清理，[查看详情](https://example.com)。";
    let spoken = summarize_for_speech(md);
    assert!(!spoken.contains("```"));
    assert!(!spoken.contains("df -h"));
    assert!(!spoken.contains("https://"));
    assert!(spoken.contains("437 GB"), "got: {spoken}");
}

#[test]
fn extract_pcm16_wav_roundtrips_encoded_samples() {
    let samples = vec![0i16, 1000, -1000, 12345, -23456];
    let wav = voice::encode_wav(&samples, 16_000);
    let (decoded, sr) = extract_pcm16_wav(&wav).expect("valid wav");
    assert_eq!(sr, 16_000);
    assert_eq!(decoded, samples);
}

#[test]
fn tri44_parse_reply_rejects_empty_and_strips_tags() {
    assert!(parse_transcribe_reply("", "m").is_err(), "empty reply");
    // A parsed-but-empty `text` must error instead of falling back to plain JSON.
    assert!(parse_transcribe_reply(r#"{"text":"","lang":"zh"}"#, "m").is_err());
    // A pure-tag JSON `text` is likewise not a valid utterance.
    assert!(parse_transcribe_reply(r#"{"text":"<|zh|><|en|>","lang":"zh"}"#, "m").is_err());

    let (text, lang, label) =
        parse_transcribe_reply(r#"{"text":"<|zh|>你好 世界","lang":"zh"}"#, "m").expect("valid json");
    assert_eq!(text, "你好 世界");
    assert_eq!(lang, "zh");
    assert_eq!(label, "daemon:m");

    let (text, lang, label) = parse_transcribe_reply("  hello world  ", "m").expect("plain text");
    assert_eq!(text, "hello world");
    assert_eq!(lang, "");
    assert_eq!(label, "daemon:m");
}

#[test]
fn ws_server_command_omits_unsupported_address_and_uses_sensevoice() {
    let dir = std::env::temp_dir().join(format!(
        "lyon-ws-cmd-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("model.int8.onnx"), b"fake-int8").unwrap();
    std::fs::write(dir.join("tokens.txt"), b"fake-tokens").unwrap();

    let cmd = build_ws_server_command(
        Path::new("/usr/local/bin/sherpa-onnx-offline-websocket-server"),
        Path::new("/nonexistent/lib"),
        18421,
        2,
        &dir,
        "zh",
    )
    .expect("sensevoice command builds");
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        !args.iter().any(|a| a.starts_with("--address")),
        "sherpa-onnx-offline-websocket-server v2.0.4 rejects --address: {args:?}"
    );
    assert!(args.contains(&"--port=18421".to_owned()), "{args:?}");
    assert!(
        args.iter().any(|a| a.starts_with("--sense-voice-model=") && a.ends_with("model.int8.onnx")),
        "{args:?}"
    );
    assert!(
        args.iter().any(|a| a.starts_with("--tokens=") && a.ends_with("tokens.txt")),
        "{args:?}"
    );
    #[cfg(windows)]
    {
        assert_eq!(
            cmd.get_current_dir(),
            Some(dir.as_path()),
            "resident server runs in the model directory"
        );
        assert!(
            args.contains(&"--sense-voice-model=model.int8.onnx".to_owned()),
            "Windows-safe relative model argument: {args:?}"
        );
        assert!(
            args.contains(&"--tokens=tokens.txt".to_owned()),
            "Windows-safe relative tokens argument: {args:?}"
        );
    }
    #[cfg(not(windows))]
    {
        assert_eq!(
            cmd.get_current_dir(),
            None,
            "Unix keeps the caller working directory and passes resolved paths"
        );
        assert!(args.contains(&format!(
            "--sense-voice-model={}",
            dir.join("model.int8.onnx").display()
        )));
        assert!(args.contains(&format!("--tokens={}", dir.join("tokens.txt").display())));
    }
    assert!(args.contains(&"--sense-voice-language=zh".to_owned()), "{args:?}");
    assert!(args.contains(&"--sense-voice-use-itn=true".to_owned()), "{args:?}");
    assert!(
        !args.iter().any(|a| a.contains("whisper")),
        "daemon must never spawn whisper flags: {args:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ws_server_command_keeps_unicode_cwd_native_and_args_ascii() {
    let dir = std::env::temp_dir().join(format!(
        "lyon-ws-cmd-{}-张三 with space",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("model.int8.onnx"), b"fake-int8").unwrap();
    std::fs::write(dir.join("tokens.txt"), b"fake-tokens").unwrap();
    let cmd = build_ws_server_command(
        Path::new("/usr/local/bin/sherpa-onnx-offline-websocket-server"),
        Path::new("/nonexistent/lib"),
        18422,
        3,
        &dir,
        "en",
    )
    .expect("unicode model dir command builds");
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    #[cfg(windows)]
    {
        assert_eq!(cmd.get_current_dir(), Some(dir.as_path()));
        assert!(args.contains(&"--sense-voice-model=model.int8.onnx".to_owned()));
        assert!(args.contains(&"--tokens=tokens.txt".to_owned()));
        assert!(args.iter().all(|arg| arg.is_ascii()), "model/tokens args stay ASCII: {args:?}");
        assert!(!args.iter().any(|arg| arg.contains("张三")));
    }
    #[cfg(not(windows))]
    {
        assert_eq!(cmd.get_current_dir(), None);
        assert!(args.contains(&format!(
            "--sense-voice-model={}",
            dir.join("model.int8.onnx").display()
        )));
        assert!(args.contains(&format!("--tokens={}", dir.join("tokens.txt").display())));
    }
    assert!(args.contains(&"--port=18422".to_owned()));
    assert!(
        args.iter().all(|arg| !arg.starts_with("--address")),
        "v2.0.4 still rejects --address: {args:?}"
    );
    assert!(cmd.get_args().any(|arg| arg.to_string_lossy().ends_with("model.int8.onnx")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn ws_server_command_preserves_unix_symlink_parent_component() {
    let dir = std::env::temp_dir().join(format!("lyon-ws-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let actual = dir.join("actual");
    let selected = dir.join("selected");
    std::fs::create_dir_all(actual.join("deep")).unwrap();
    std::fs::create_dir_all(&selected).unwrap();
    std::fs::write(actual.join("model.int8.onnx"), b"validated").unwrap();
    std::fs::write(actual.join("tokens.txt"), b"validated-tokens").unwrap();
    std::fs::write(selected.join("model.int8.onnx"), b"shadow").unwrap();
    std::fs::write(selected.join("tokens.txt"), b"shadow-tokens").unwrap();
    std::os::unix::fs::symlink(actual.join("deep"), selected.join("link")).unwrap();

    let model_dir = selected.join("link").join("..");
    let cmd = build_ws_server_command(
        Path::new("/usr/local/bin/sherpa-onnx-offline-websocket-server"),
        Path::new("/nonexistent/lib"),
        18423,
        2,
        &model_dir,
        "zh",
    )
    .expect("symlink model directory command builds");
    assert_eq!(cmd.get_current_dir(), None);
    let args: Vec<String> = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let expected_model = format!(
        "--sense-voice-model={}",
        model_dir.join("model.int8.onnx").display()
    );
    let expected_tokens = format!("--tokens={}", model_dir.join("tokens.txt").display());
    assert!(args.contains(&expected_model), "{args:?}");
    assert!(args.contains(&expected_tokens), "{args:?}");
    assert!(
        expected_model.contains("link/.."),
        "path must remain un-collapsed across the symlink: {expected_model}"
    );
    let collapsed = format!(
        "--sense-voice-model={}",
        selected.join("model.int8.onnx").display()
    );
    assert!(
        !args.contains(&collapsed),
        "lexically collapsed shadow model must not be used: {args:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
mod fs_p1_046 {
    use super::super::{ensure_daemon_running, stop_daemon};
    use crate::voice;
    use std::{
        ffi::{OsStr, OsString},
        fs::{self, OpenOptions},
        io::Write,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant},
    };

    const FAKE_DAEMON_TEST: &str =
        "voice_daemon::tests::fs_p1_046::fp1046_fake_daemon_entry";
    const ORPHAN_TEST: &str =
        "voice_daemon::tests::fs_p1_046::fp1046_orphan_daemon_dies_with_parent";
    const ENV_KEYS: &[&str] = &[
        "XDG_DATA_HOME",
        "LYON_TEST_FS_P1_046_SPAWN_LOG",
        "LYON_TEST_FS_P1_046_PID_FILE",
        "LYON_TEST_FS_P1_046_FAIL_ONCE",
        "LYON_TEST_FS_P1_046_DELAY_MS",
        "LYON_TEST_FS_P1_046_DAEMON",
        "LYON_TEST_FS_P1_046_ARGS",
        "LYON_TEST_FS_P1_046_DRIVER",
    ];
    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            stop_daemon();
            let saved = ENV_KEYS
                .iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect();
            let seq = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "lyon-fp1046-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            let xdg = root.join("xdg");
            let voice_root = xdg.join("lyon").join("voice");
            let bin_dir = voice_root.join("runtime").join("bin");
            let model_dir = voice_root.join("models").join("sensevoice-small");
            fs::create_dir_all(&bin_dir).unwrap();
            fs::create_dir_all(&model_dir).unwrap();
            fs::write(model_dir.join("model.int8.onnx"), b"fake-model").unwrap();
            fs::write(model_dir.join("tokens.txt"), b"fake-tokens").unwrap();
            let exe = std::env::current_exe().unwrap();
            let exe = exe.to_string_lossy();
            let script = format!(
                "#!/bin/sh\nLYON_TEST_FS_P1_046_ARGS=\"$*\"\nexport LYON_TEST_FS_P1_046_ARGS\nexport LYON_TEST_FS_P1_046_DAEMON=1\nexec {} --exact {}\n",
                sh_quote(&exe),
                sh_quote(FAKE_DAEMON_TEST)
            );
            let bin = bin_dir.join("sherpa-onnx-offline-websocket-server");
            fs::write(&bin, script).unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
            let spawn_log = root.join("spawns.log");
            let pid_file = root.join("daemon.pid");
            // SAFETY: fs-p1-046 tests run one at a time and restore every variable on drop.
            unsafe {
                std::env::set_var("XDG_DATA_HOME", &xdg);
                std::env::set_var("LYON_TEST_FS_P1_046_SPAWN_LOG", &spawn_log);
                std::env::set_var("LYON_TEST_FS_P1_046_PID_FILE", &pid_file);
                for key in [
                    "LYON_TEST_FS_P1_046_FAIL_ONCE",
                    "LYON_TEST_FS_P1_046_DELAY_MS",
                    "LYON_TEST_FS_P1_046_DAEMON",
                    "LYON_TEST_FS_P1_046_ARGS",
                    "LYON_TEST_FS_P1_046_DRIVER",
                ] {
                    std::env::remove_var(key);
                }
            }
            Self { root, saved }
        }

        fn set_env(&self, key: &'static str, value: impl AsRef<OsStr>) {
            debug_assert!(ENV_KEYS.contains(&key));
            // SAFETY: see Fixture::new.
            unsafe { std::env::set_var(key, value); }
        }

        fn reap_spawned(&self) {
            let Some(exe) = std::env::current_exe().ok() else {
                return;
            };
            let log = fs::read_to_string(self.root.join("spawns.log")).unwrap_or_default();
            for line in log.lines() {
                let Some(pid) = line
                    .split_whitespace()
                    .next()
                    .and_then(|pid| pid.parse::<i32>().ok())
                else {
                    continue;
                };
                if our_daemon_running(pid, &exe) {
                    // SAFETY: pid came from our isolated fake daemon's own spawn log.
                    unsafe { libc::kill(pid, libc::SIGKILL); }
                }
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            stop_daemon();
            self.reap_spawned();
            for (key, value) in self.saved.drain(..) {
                // SAFETY: see Fixture::new.
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn sh_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    fn spawned_pids(fx: &Fixture) -> Vec<i32> {
        fs::read_to_string(fx.root.join("spawns.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_whitespace().next()?.parse::<i32>().ok())
            .collect()
    }

    fn our_daemon_running(pid: i32, exe: &Path) -> bool {
        let Ok(actual) = fs::read_link(format!("/proc/{pid}/exe")) else {
            return false;
        };
        let expected = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        if actual.as_path() != exe && actual.as_path() != expected.as_path() {
            return false;
        }
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        !matches!(rest.trim_start().chars().next(), None | Some('Z' | 'X'))
    }

    fn run_fake_daemon() -> ! {
        let args = std::env::var("LYON_TEST_FS_P1_046_ARGS").unwrap_or_default();
        let port = args
            .split_whitespace()
            .find_map(|arg| arg.strip_prefix("--port="))
            .and_then(|value| value.parse::<u16>().ok())
            .expect("fake daemon --port argument");
        if let Ok(log) = std::env::var("LYON_TEST_FS_P1_046_SPAWN_LOG")
            && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log)
        {
            let line = format!("{} {port}\n", std::process::id());
            let _ = file.write_all(line.as_bytes());
        }
        if let Ok(marker) = std::env::var("LYON_TEST_FS_P1_046_FAIL_ONCE")
            && !Path::new(&marker).exists()
        {
            let _ = fs::write(marker, port.to_string());
            std::process::exit(23);
        }
        if let Ok(pid_file) = std::env::var("LYON_TEST_FS_P1_046_PID_FILE") {
            let _ = fs::write(pid_file, std::process::id().to_string());
        }
        if let Ok(ms) = std::env::var("LYON_TEST_FS_P1_046_DELAY_MS")
            && let Ok(ms) = ms.parse::<u64>()
        {
            std::thread::sleep(Duration::from_millis(ms));
        }
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", port)).expect("bind fake daemon");
        for stream in listener.incoming().flatten() {
            drop(stream);
        }
        unreachable!()
    }

    fn run_driver() -> ! {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("driver runtime");
        let cfg = voice::VoiceConfig::default();
        match runtime.block_on(ensure_daemon_running(&cfg)) {
            Ok(_) => unsafe { libc::_exit(0) },
            Err(error) => {
                eprintln!("driver setup failed: {error}");
                unsafe { libc::_exit(3) }
            }
        }
    }

    #[test]
    fn fp1046_fake_daemon_entry() {
        if std::env::var_os("LYON_TEST_FS_P1_046_DAEMON").is_none() {
            return;
        }
        run_fake_daemon();
    }

    #[test]
    fn fp1046_port_conflict_retries_fresh_port() {
        if crate::run_env_fixture_in_child() { return; }
        let fx = Fixture::new("retry");
        fx.set_env("LYON_TEST_FS_P1_046_FAIL_ONCE", fx.root.join("fail.once"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let cfg = voice::VoiceConfig::default();
        let (port, _) = runtime
            .block_on(ensure_daemon_running(&cfg))
            .expect("second attempt starts the daemon");
        let pids = spawned_pids(&fx);
        assert!(
            pids.len() >= 2,
            "expected a fresh spawn after the early exit, got {pids:?}"
        );
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
            "daemon on port {port} is not listening"
        );
    }

    #[test]
    fn fp1046_concurrent_ensure_shares_one_daemon() {
        if crate::run_env_fixture_in_child() { return; }
        let fx = Fixture::new("concurrent");
        fx.set_env("LYON_TEST_FS_P1_046_DELAY_MS", "180");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let cfg = voice::VoiceConfig::default();
        let (first, second) = runtime.block_on(async {
            tokio::join!(
                ensure_daemon_running(&cfg),
                ensure_daemon_running(&cfg)
            )
        });
        let first = first.expect("first caller gets a daemon");
        let second = second.expect("second caller gets a daemon");
        assert_eq!(first.0, second.0, "both callers share the same daemon port");
        let pids = spawned_pids(&fx);
        assert_eq!(pids.len(), 1, "only one daemon should spawn, got {pids:?}");
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", first.0)).is_ok(),
            "shared daemon on port {} is not listening",
            first.0
        );
    }

    #[test]
    fn fp1046_short_lived_caller_thread_keeps_daemon() {
        if crate::run_env_fixture_in_child() { return; }
        let fx = Fixture::new("caller-thread");
        let port = std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("caller runtime");
            let cfg = voice::VoiceConfig::default();
            runtime
                .block_on(ensure_daemon_running(&cfg))
                .map(|(port, _)| port)
                .expect("daemon ready in short-lived caller")
        })
        .join()
        .expect("caller thread finished");
        std::thread::sleep(Duration::from_millis(150));
        let exe = std::env::current_exe().unwrap();
        let pids = spawned_pids(&fx);
        assert_eq!(pids.len(), 1, "expected one daemon, got {pids:?}");
        assert!(
            our_daemon_running(pids[0], &exe),
            "daemon {} died when its short-lived caller thread exited",
            pids[0]
        );
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
            "daemon on port {port} should still listen after caller thread exit"
        );
    }

    #[test]
    fn fp1046_orphan_daemon_dies_with_parent() {
        if crate::run_env_fixture_in_child() { return; }
        if std::env::var_os("LYON_TEST_FS_P1_046_DRIVER").is_some() {
            run_driver();
        }
        let fx = Fixture::new("orphan");
        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(&exe)
            .args(["--exact", ORPHAN_TEST])
            .env("LYON_TEST_FS_P1_046_DRIVER", "1")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(0), "driver process failed: {status}");
        let pid = fs::read_to_string(fx.root.join("daemon.pid"))
            .expect("fake daemon wrote its pid")
            .trim()
            .parse::<i32>()
            .expect("daemon pid");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut running = our_daemon_running(pid, &exe);
        while running && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            running = our_daemon_running(pid, &exe);
        }
        assert!(!running, "daemon {pid} survived its parent's abnormal exit");
    }
}

/// The spoken text is passed as data on every platform: `--` for `say` and the
/// Linux synthesizers, an environment variable for PowerShell. Nothing a reply
/// can contain is ever interpolated into a statement the tool parses.
#[test]
fn speak_passes_text_as_data_never_as_syntax() {
    let (program, args) = macos_say_command("-v zarvox 不是选项");
    assert_eq!(program, "say");
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(args, ["--".to_owned(), "-v zarvox 不是选项".to_owned()]);

    let script = windows_speak_script();
    assert!(script.contains("$s.Speak($env:LYON_TTS_TEXT)"), "{script}");
    assert!(!script.contains(".Speak('"), "{script}");
    assert!(script.is_ascii(), "PowerShell 5.1 decodes non-ASCII consoles unreliably");

    // Linux: the shared `tts_args_for` is what the daemon spawns.
    for program in ["spd-say", "espeak-ng", "espeak"] {
        let args = crate::voice::tts::tts_args_for(program, "--force 已完成 $(rm -rf /)");
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let text = args.last().unwrap();
        assert_eq!(args[args.len() - 2], "--", "{program}: {args:?}");
        assert!(!text.starts_with('-'), "{program}: {text}");
        assert!(!text.contains("$("), "{program}: {text}");
        assert!(text.contains("已完成"), "{program}: {text}");
        match program {
            "spd-say" => assert_eq!(args[0], "-w"),
            "espeak-ng" | "espeak" => assert_eq!(&args[..2], ["-v", "zh"]),
            _ => unreachable!(),
        }
    }
}
