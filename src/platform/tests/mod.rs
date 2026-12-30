use super::*;
use std::time::{Duration, Instant};
use tokio::io::AsyncBufReadExt;

/// Whether `pid` is gone, waiting up to two seconds for the system to reap it.
fn gone(pid: Pid) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while rustix::process::test_kill_process(pid).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    rustix::process::test_kill_process(pid).is_err()
}

#[test]
fn shell_command_runs_through_the_shell() {
    let output = shell_command("echo hi").output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hi\n");
}

/// A fresh directory below the system temp, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "lyon-platform-{}-{}",
            std::process::id(),
            serial()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// LNX-P2-4: the `%XX` fallback is only ever a name, never a path. A decoded
/// separator, `..`, NUL, or an empty decode is refused before `openat` sees it,
/// so nothing outside the directory is reachable through a spelled component.
/// One directory lock is exclusive: a second holder waits for the first to release it
/// and only then takes it. The order is established by a probe and a condvar handshake,
/// never by sleeping — the contender proves the lock is still held before blocking.
#[test]
fn directory_lock_excludes_a_second_holder_until_release() {
    use std::sync::{Arc, Condvar, Mutex};
    #[derive(Default)]
    struct Probe {
        contended: Option<bool>,
        acquired: bool,
    }

    let scratch = Scratch::new();
    let workspace = scratch.0.join("locked");
    std::fs::create_dir(&workspace).unwrap();
    let held = Dir::open_absolute(&workspace).unwrap().lock().unwrap();
    assert!(
        Dir::open_absolute(&workspace).unwrap().try_lock().unwrap().is_none(),
        "a held lock is not handed to a second opener"
    );

    let state = Arc::new((Mutex::new(Probe::default()), Condvar::new()));
    let waiting = std::thread::spawn({
        let state = state.clone();
        let workspace = workspace.clone();
        move || {
            let dir = Dir::open_absolute(&workspace).unwrap();
            let contended = dir.try_lock().unwrap().is_none();
            let (probe, changed) = &*state;
            *probe.lock().unwrap() = Probe {
                contended: Some(contended),
                acquired: false,
            };
            changed.notify_all();
            let guard = dir.lock().unwrap();
            *probe.lock().unwrap() = Probe {
                contended: Some(contended),
                acquired: true,
            };
            changed.notify_all();
            drop(guard);
        }
    });

    let (probe, changed) = &*state;
    let (reached, reaching) = changed
        .wait_timeout_while(probe.lock().unwrap(), Duration::from_secs(10), |probe| {
            probe.contended.is_none()
        })
        .unwrap();
    assert!(!reaching.timed_out(), "the contender reached the lock");
    assert_eq!(
        reached.contended,
        Some(true),
        "the contender meets the lock while it is held"
    );
    assert!(!reached.acquired, "a held lock cannot be taken");
    drop(reached);

    drop(held);
    let (reacquired, reacquiring) = changed
        .wait_timeout_while(probe.lock().unwrap(), Duration::from_secs(10), |probe| {
            !probe.acquired
        })
        .unwrap();
    assert!(
        !reacquiring.timed_out(),
        "the contender takes the lock once it is released"
    );
    drop(reacquired);
    waiting.join().unwrap();
    assert!(
        Dir::open_absolute(&workspace)
            .unwrap()
            .try_lock()
            .unwrap()
            .is_some(),
        "the guard leaves with the thread"
    );
}

#[test]
fn lnx_p2_4_decoded_component_cannot_escape_the_directory() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let scratch = Scratch::new();
    let outside = scratch.0.join("outside");
    let workspace = scratch.0.join("workspace");
    std::fs::create_dir_all(outside.join("secret")).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
    std::fs::write(outside.join("secret").join("file.txt"), "top secret").unwrap();
    std::fs::write(workspace.join("inside.txt"), "hello").unwrap();
    let dir = Dir::open_absolute(&workspace).unwrap();

    // The codec alone: every one of these decodes to something that is not
    // a single ordinary name.
    for spelled in ["..%2foutside%2fsecret.txt", "..", ".", "a%2fb", "a%00b", "%2e%2e", "%2fetc%2fpasswd"] {
        let decoded = resolve_name(OsStr::new(spelled));
        assert!(
            checked_name(&decoded).is_err(),
            "{spelled:?} decodes to {:?} and must be refused",
            decoded.as_bytes()
        );
    }
    assert!(checked_name(OsStr::new("a%2eb")).is_ok(), "a dot inside a name is still a name");
    assert!(checked_name(&resolve_name(OsStr::new("a%2eb"))).is_ok());
    assert!(checked_name(&resolve_name(OsStr::new("%2e%2efoo"))).is_ok(), "..foo is a name, not a parent");

    // Through the real opens: a slash in the decoded name used to reach the
    // sibling directory, and a literal `..` opened the directory holding the
    // workspace; now both are refused before `openat`, and never as "missing",
    // which would read as a clean empty result to a caller.
    for spelled in ["..%2foutside%2fsecret.txt", "..%2foutside%2fsecret%2ffile.txt", "..", ""] {
        let error = dir
            .open_file(spelled)
            .err()
            .unwrap_or_else(|| panic!("{spelled:?} opened something"));
        assert_eq!(refusal(error.as_ref()), None, "{spelled:?} is refused as a bad name, not a missing file");
        assert!(dir.child(spelled).is_err(), "{spelled:?} must not open as a directory");
        assert!(dir.open_plain(spelled).is_none(), "{spelled:?} must not open plainly");
    }
    // `.` still names the directory itself, which is how `reopen` works.
    assert!(dir.reopen().is_ok());
    assert!(dir.child(".").is_ok());
    // `.` still names the directory itself, which is how `reopen` works.
    assert!(dir.reopen().is_ok());
    // A NUL byte is refused too, where `openat` would have cut the name short.
    assert!(dir.open_file("inside.txt%00.txt").is_err());
    assert!(dir.open_plain("inside.txt%00.txt").is_none());
    let (mut file, _) = dir.open_file("inside.txt").unwrap().unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text).unwrap();
    assert_eq!(text, "hello");
    std::fs::write(workspace.join("a%2eb"), "literal").unwrap();
    assert!(dir.open_file("a%252eb").unwrap().is_some(), "the literal name a%2eb opens as itself");
}

fn no_parent_vars() -> ParentVars {
    ParentVars {
        home: None,
        user: None,
        lang: None,
        path: None,
        tmpdir: None,
    }
}

fn value<'a>(env: &'a [(&'static str, OsString)], name: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.as_os_str())
}

/// Writes an executable file at `path`.
fn executable(path: &Path) {
    std::fs::write(path, "#!/bin/sh\n").unwrap();
    let mut mode = std::fs::metadata(path).unwrap().permissions();
    mode.set_mode(0o755);
    std::fs::set_permissions(path, mode).unwrap();
}

#[test]
fn passwd_line_finds_the_user() {
    let raw = "root:x:0:0:root:/root:/bin/bash\n\
               alice:x:1001:1001:Alice:/home/alice:/bin/sh\n\
               nobody:x:65534:65534::/nonexistent:/bin/sh\n";
    assert_eq!(passwd_line(raw, 1001), Some(("alice", "/home/alice")));
    assert_eq!(passwd_line(raw, 0), Some(("root", "/root")));
    assert_eq!(passwd_line(raw, 7), None);
    assert_eq!(
        passwd_line("root:x:0:0:root::/bin/bash\n", 0),
        None,
        "a line without a home is no home"
    );
}

#[test]
fn child_env_fills_home_user_and_lang_when_the_process_has_none() {
    let passwd = Some((OsString::from("alice"), PathBuf::from("/home/alice")));
    let env = unix_child_env(&no_parent_vars(), passwd.clone(), None);
    assert_eq!(value(&env, "HOME"), Some(OsStr::new("/home/alice")));
    assert_eq!(value(&env, "USER"), Some(OsStr::new("alice")));
    assert_eq!(value(&env, "LANG"), Some(OsStr::new("C.UTF-8")));
    let set = ParentVars {
        home: Some("/kept".into()),
        user: Some("bob".into()),
        lang: Some("zh_CN.UTF-8".into()),
        path: None,
        tmpdir: None,
    };
    let env = unix_child_env(&set, passwd, None);
    assert_eq!(value(&env, "HOME"), Some(OsStr::new("/kept")));
    assert_eq!(value(&env, "USER"), Some(OsStr::new("bob")));
    assert_eq!(value(&env, "LANG"), Some(OsStr::new("zh_CN.UTF-8")));
    let env = unix_child_env(&no_parent_vars(), None, None);
    assert_eq!(value(&env, "HOME"), None, "nothing to fill it from");
    assert_eq!(value(&env, "USER"), None);
}

#[test]
fn child_path_keeps_its_entries_and_appends_existing_directories_once() {
    let scratch = Scratch::new();
    let home = scratch.0.join("home");
    for dir in [
        ".local/bin",
        ".cargo/bin",
        ".volta/bin",
        ".bun/bin",
        ".nvm/versions/node/v18.20.4/bin",
        ".nvm/versions/node/v20.11.1/bin",
        ".nvm/versions/node/v9.0.0/bin",
    ] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    let server = home.join(".vscode-server/cli/servers/Stable-6b955b7/server");
    std::fs::create_dir_all(&server).unwrap();
    executable(&server.join("node"));
    assert_eq!(newest_vscode_node_dir(&home), Some(server.clone()));
    let bin = home.join(".vscode-server-insiders/bin/0f48a73");
    std::fs::create_dir_all(&bin).unwrap();
    executable(&bin.join("node"));
    assert!(
        newest_vscode_node_dir(&home).is_none_or(|dir| dir == server || dir == bin)
    );
    let entries = |existing: Option<&str>, home: Option<&Path>| {
        std::env::split_paths(&extended_path(existing.map(OsStr::new), home))
            .map(|dir| {
                dir.strip_prefix(&scratch.0)
                    .map(|dir| dir.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| dir.display().to_string())
            })
            .collect::<Vec<_>>()
    };
    let local = home.join(".local/bin");
    let got = entries(Some(&format!("/usr/bin:/bin:{}", local.display())), Some(&home));
    assert_eq!(&got[..3], ["/usr/bin", "/bin", "home/.local/bin"]);
    let position = |dir: &str| {
        got.iter()
            .position(|entry| entry == dir)
            .unwrap_or_else(|| panic!("{dir} missing from {got:?}"))
    };
    assert!(position("/usr/bin") < position("/bin"), "the order it had stays");
    assert!(position("home/.cargo/bin") < position("home/.volta/bin"));
    assert!(position("home/.volta/bin") < position("home/.bun/bin"));
    assert!(position("home/.bun/bin") < position("home/.nvm/versions/node/v20.11.1/bin"));
    assert!(
        !got.iter().any(|entry| entry.contains("v18.20.4") || entry.contains("v9.0.0")),
        "only the newest nvm version, by number: {got:?}"
    );
    // A `node` in any entry (the host may have one in `/usr/bin`) means the VS Code
    // server's is not added; otherwise it comes last.
    let host_node = got
        .iter()
        .filter(|entry| !entry.contains("vscode-server"))
        .any(|entry| has_node(&scratch.0.join(entry)));
    assert_eq!(
        got.iter().any(|entry| entry.contains("vscode-server")),
        !host_node,
        "{got:?}"
    );
    if !host_node {
        assert_eq!(got.last().unwrap(), "home/.vscode-server/cli/servers/Stable-6b955b7/server");
    }
    let mut sorted = got.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), got.len(), "no entry twice: {got:?}");
    executable(&home.join(".local/bin/node"));
    let got = entries(Some("/usr/bin:/bin"), Some(&home));
    assert!(
        !got.iter().any(|entry| entry.contains("vscode-server")),
        "a node already in PATH means the VS Code one is not added: {got:?}"
    );
    let got = entries(Some("/custom/bin"), None);
    assert_eq!(got[0], "/custom/bin");
    assert!(got.iter().all(|entry| !entry.starts_with("home/")));
    assert!(got.iter().any(|entry| entry == "/usr/bin"), "{got:?}");
}

#[test]
fn child_tmp_falls_back_to_the_workspace_when_the_system_takes_no_file() {
    let scratch = Scratch::new();
    let file = scratch.0.join("not-a-dir");
    std::fs::write(&file, "x").unwrap();
    assert!(!takes_a_file(&file));
    assert!(takes_a_file(&scratch.0));
    match writable_tmp(Some(file.as_os_str())) {
        Some(tmp) => assert_eq!(tmp, Path::new("/tmp")),
        None => assert!(
            !takes_a_file(Path::new("/tmp")),
            "only when /tmp takes no file either"
        ),
    }
    let workspace = scratch.0.join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let fallback = session_tmp_dir(&workspace, "s1");
    let env = unix_child_env(&no_parent_vars(), None, Some(&fallback));
    assert_eq!(
        value(&env, "TMPDIR"),
        None,
        "a fallback that is not there is not handed out"
    );
    assert_eq!(create_session_tmp(&workspace, "s1").unwrap(), fallback);
    let env = unix_child_env(&no_parent_vars(), None, Some(&fallback));
    assert_eq!(value(&env, "TMPDIR"), Some(fallback.as_os_str()));
    cleanup_session_tmp(&workspace, "s1");
    assert!(!fallback.exists());
    assert!(workspace.exists(), "the workspace itself stays");
    cleanup_session_tmp(&workspace, "s1");
    let with_system_tmp = ParentVars {
        tmpdir: Some(PathBuf::from("/tmp")),
        ..no_parent_vars()
    };
    let env = unix_child_env(&with_system_tmp, None, Some(&fallback));
    assert_eq!(value(&env, "TMPDIR"), Some(OsStr::new("/tmp")));
}

#[test]
fn session_directories_stay_below_the_workspace() {
    assert_eq!(
        session_tmp_dir(Path::new("/w"), "ab-12_x"),
        PathBuf::from("/w/.lyon-tmp/ab-12_x")
    );
    let odd = session_tmp_dir(Path::new("/w"), "../../etc");
    assert_eq!(odd, PathBuf::from("/w/.lyon-tmp/etc"));
    assert!(session_id("").starts_with('p'));
    assert!(session_id(&"x".repeat(100)).len() <= 32);
}

#[cfg(target_os = "linux")]
#[test]
fn session_tmp_reaps_only_proven_expired_empty_orphans() {
    use std::os::unix::fs::DirBuilderExt;
    use std::{
        fs,
        os::unix::{fs::symlink, process::ExitStatusExt},
        time::SystemTime,
    };
    const CHILD: &str = "LYON_TEST_SESSION_TMP_CHILD";
    let setup = |base: &Path, days: u64| {
        let now = SystemTime::now() + Duration::from_secs(days * 86400);
        session_tmp::FIXTURE.set(Some((base.join("config"), now)));
        base.join("ws")
    };
    if let Some(base) = std::env::var_os(CHILD) {
        let ws = setup(Path::new(&base), 0);
        for id in ["expired", "swapped", "link", "busy", "copied", "lost"] {
            create_session_tmp(&ws, id).unwrap();
        }
        kill_process(rustix::process::getpid(), Signal::KILL).unwrap();
        unreachable!();
    }
    // TMPDIR may itself be inside a group-writable workspace.
    let base = std::env::temp_dir().join(temporary_name());
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&base)
        .unwrap();
    let scratch = Scratch(base);
    let ws = setup(&scratch.0, 6);
    fs::create_dir(&ws).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "platform::tests::session_tmp_reaps_only_proven_expired_empty_orphans",
        ])
        .env(CHILD, &scratch.0)
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    let records = fs::read_dir(scratch.0.join("config/session-tmp-v1"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let record = |id: &str| {
        fs::read_dir(&records)
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{id}."))
            })
            .map(|e| e.path())
    };
    let path = |id: &str| session_tmp_dir(&ws, id);
    create_session_tmp(&ws, "live").unwrap();
    assert!(path("expired").exists(), "less than seven days");
    assert!(record("live").is_some());
    fs::rename(path("swapped"), path("saved")).unwrap();
    fs::create_dir(path("swapped")).unwrap();
    fs::set_permissions(path("swapped"), Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir(path("link")).unwrap();
    symlink(path("saved"), path("link")).unwrap();
    fs::write(path("busy").join("user"), "keep").unwrap();
    let copied = record("copied").unwrap();
    fs::rename(&copied, scratch.0.join("original")).unwrap();
    fs::copy(scratch.0.join("original"), &copied).unwrap();
    fs::remove_file(record("lost").unwrap()).unwrap();
    fs::create_dir(path("user")).unwrap();
    fs::write(path("user").join(".lyon-owner"), "fake").unwrap();
    setup(&scratch.0, 8);
    assert!(create_session_tmp(&ws, "user").is_err());
    assert!(!path("expired").exists() && record("expired").is_none());
    for id in ["saved", "swapped", "live", "copied", "lost"] {
        assert!(path(id).is_dir(), "{id}");
    }
    assert!(path("link").is_symlink());
    assert!(path("busy").join("user").is_file());
    assert!(path("user").join(".lyon-owner").is_file());
    let nested = path("live").join("nested");
    fs::create_dir(&nested).unwrap();
    symlink(path("user"), nested.join("link")).unwrap();
    cleanup_session_tmp(&ws, "live");
    assert!(!path("live").exists() && record("live").is_none());
    assert!(path("user").join(".lyon-owner").is_file());
    session_tmp::FIXTURE.set(None);
}

#[test]
fn a_pipeline_fails_when_a_step_fails_and_new_files_are_0644() {
    let scratch = Scratch::new();
    let run = |command: &str| {
        let mut command = shell_command(command);
        command
            .current_dir(&scratch.0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // SAFETY: `umask` only touches this process's file creation mask, restored
        // right after the fork so the child inherits `077` and nothing else does.
        let before = unsafe { libc::umask(0o077) };
        let child = command.spawn().unwrap();
        unsafe { libc::umask(before) };
        child.wait_with_output().unwrap()
    };
    let mode = |name: &str| {
        std::fs::metadata(scratch.0.join(name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    let output = run("false | cat");
    if shell_is_bash() {
        assert_eq!(
            output.status.code(),
            Some(1),
            "pipefail: the failing step fails the pipeline"
        );
        let output = run("false | cat; echo ${PIPESTATUS[0]}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n");
    } else {
        assert_eq!(output.status.code(), Some(0), "/bin/sh keeps the last status");
    }
    let output = run("printf x > plain; mkdir made; umask");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "0022\n");
    assert_eq!(mode("plain"), 0o644, "new files are 0644 under a 077 parent");
    assert_eq!(mode("made"), 0o755, "new directories are 0755");
}

#[test]
fn retry_transient_policy_retries_only_scanner_holds() {
    let mut sleeps = Vec::new();
    let mut attempts = 0;
    retry_transient_with_policy(
        || {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::from_raw_os_error(32))
            } else {
                Ok(7)
            }
        },
        |delay| sleeps.push(delay),
        windows_transient_io,
    )
    .unwrap();
    assert_eq!(attempts, 3);
    assert_eq!(sleeps, [Duration::from_millis(100), Duration::from_millis(200)]);

    for code in [5, 32, 33] {
        let mut attempts = 0;
        let error = retry_transient_with_policy::<(), _, _, _>(
            || {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(code))
            },
            |_| {},
            windows_transient_io,
        )
        .unwrap_err();
        assert_eq!(attempts, 6, "initial try plus five bounded retries");
        assert_eq!(error.raw_os_error(), Some(code));
    }
    for code in [80, 183, 2] {
        let mut attempts = 0;
        let error = retry_transient_with_policy::<(), _, _, _>(
            || {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(code))
            },
            |_| panic!("non-transient error must not sleep"),
            windows_transient_io,
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(!windows_transient_io(&error));
    }
    #[cfg(unix)]
    for code in [5, 32, 33] {
        assert!(!transient_io(&std::io::Error::from_raw_os_error(code)));
        let mut attempts = 0;
        retry_transient_with::<(), _, _>(
            || {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(code))
            },
            |_| panic!("Unix raw codes are not Windows scanner holds"),
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
    }
    // A genuine permission denial keeps the installer's bounded retry on Unix; only the
    // Windows scanner table stays out of it.
    #[cfg(unix)]
    {
        let error = std::io::Error::from_raw_os_error(13);
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(transient_io(&error), "unix access denied stays transient");
        let mut attempts = 0;
        let error = retry_transient_with_policy::<(), _, _, _>(
            || {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(13))
            },
            |_| {},
            transient_io,
        )
        .unwrap_err();
        assert_eq!(attempts, 6, "initial try plus five bounded retries");
        assert_eq!(error.raw_os_error(), Some(13));
    }
}

#[test]
fn destination_collision_is_not_transient() {
    for code in [80, 183] {
        let error = std::io::Error::from_raw_os_error(code);
        assert!(already_exists(&error));
        assert!(!transient_io(&error));
    }
    assert!(already_exists(&std::io::Error::from(
        std::io::ErrorKind::AlreadyExists
    )));
    for code in [5, 32, 33] {
        let error = std::io::Error::from_raw_os_error(code);
        assert!(!already_exists(&error));
        assert!(windows_transient_io(&error));
    }
}

#[test]
fn lock_key_prefers_identity_and_falls_back_case_insensitively() {
    assert_eq!(
        lock_hash(Some((9, 42)), std::path::Path::new("C:/A")),
        (9, 42)
    );
    let upper = std::path::PathBuf::from("/nonexistent/Lyon-Case-Test/Sub");
    let lower = std::path::PathBuf::from("/nonexistent/lyon-case-test/sub");
    assert_eq!(lock_hash(None, &upper), lock_hash(None, &lower));
    assert_eq!(lock_hash(None, &upper), lock_hash(None, &upper));
    assert_ne!(
        lock_hash(None, &upper),
        lock_hash(None, std::path::Path::new("/nonexistent/other"))
    );
    let volume_only = (9, 0);
    let second_path = std::path::Path::new("/nonexistent/second");
    assert_ne!(
        lock_hash(Some(volume_only), &upper),
        lock_hash(Some(volume_only), second_path),
        "distinct directories sharing a volume with zero indices must not merge"
    );
    assert_eq!(
        lock_hash(Some((0, 42)), &upper),
        lock_hash(None, &upper),
        "zero volume falls back to the path hash"
    );
    assert_eq!(lock_hash(Some((9, 42)), &upper), (9, 42));
    assert_eq!(
        identity_query(Ok(volume_only)).unwrap(),
        None,
        "zero index is unusable"
    );
    assert_eq!(identity_query(Ok((9, 42))).unwrap(), Some((9, 42)));
    assert!(identity_query(Err(std::io::Error::from_raw_os_error(1))).is_ok());
    assert_eq!(
        identity_query(Err(std::io::Error::from_raw_os_error(5)))
            .unwrap_err()
            .raw_os_error(),
        Some(5),
        "genuine I/O errors are not hidden by the fallback"
    );
}

#[test]
fn hook_cmd_line_preserves_the_whole_command_as_one_raw_argument() {
    let command = "\"C:\\Program Files\\工具\\hook.exe\" --flag \"a b\" | findstr 中文 > out.txt & echo ^& 100% \\path";
    assert_eq!(
        hook_cmd_line(command),
        format!("/D /S /C \"{command}\"")
    );
    let multiline = "echo first\r\necho second\necho \"quoted\"";
    assert_eq!(
        hook_cmd_line(multiline),
        format!("/D /S /C \"{multiline}\"")
    );
    assert_eq!(hook_cmd_line("echo (x) & echo )"), "/D /S /C \"echo (x) & echo )\"");
}

#[test]
fn cmd_line_keeps_quotes_and_selects_the_utf8_code_page() {
    assert_eq!(
        cmd_line("curl -A \"Mozilla/5.0 (Windows NT 10.0)\" https://example.invalid"),
        "/D /S /C \"chcp 65001 >nul 2>&1 & curl -A \"Mozilla/5.0 (Windows NT 10.0)\" https://example.invalid\""
    );
    assert_eq!(
        cmd_line("dir 中文"),
        "/D /S /C \"chcp 65001 >nul 2>&1 & dir 中文\""
    );
}

#[test]
fn cmd_line_preserves_quoted_paths_and_empty_arguments_verbatim() {
    let expected = |command: &str| format!("/D /S /C \"chcp 65001 >nul 2>&1 & {command}\"");
    for command in [
        r#""C:\Program Files\Lyon\lyon.exe" --version"#,
        r#"helper.exe "" "two words" """#,
        r#""C:\Program Files\Lyon\" --out "D:\Output Folder\""#,
        r#"helper.exe --label "two words" --path "C:\Path With Space\file.txt" --empty "" "raw \"quoted\" pair""#,
    ] {
        assert_eq!(cmd_line(command), expected(command), "{command}");
    }
}

/// A command spanning several lines runs from a script instead: see
/// `win_multiline_and_bare_bash_guard`.
#[test]
fn cmd_line_drops_control_characters_and_blank_lines() {
    assert_eq!(
        cmd_line("echo a\0b\x07\tc\x7f"),
        "/D /S /C \"chcp 65001 >nul 2>&1 & echo ab\tc\""
    );
    assert_eq!(cmd_line("  "), "/D /S /C \"chcp 65001 >nul 2>&1\"");
}

/// Under the former `(...)` wrapper cmd.exe answered `) was unexpected at this time.`
/// to both lines, while plain `cmd /c` ran them; the closing parenthesis below must
/// stay a plain character of the command.
#[test]
fn cmd_line_does_not_wrap_the_command_in_a_block() {
    assert_eq!(
        cmd_line("echo done)"),
        "/D /S /C \"chcp 65001 >nul 2>&1 & echo done)\""
    );
    assert_eq!(
        cmd_line("python -c \"print(\\\")\\\")\""),
        "/D /S /C \"chcp 65001 >nul 2>&1 & python -c \"print(\\\")\\\")\"\""
    );
}

#[test]
fn interactive_shell_names_a_program() {
    let shell = interactive_shell();
    assert!(
        shell.file_name().is_some_and(|name| !name.is_empty()),
        "{}",
        shell.display()
    );
}

#[test]
fn kill_ends_a_stuck_program() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = Pid::from_raw(child.id() as i32).unwrap();
    kill(child.id());
    let status = child.wait().unwrap();
    assert_eq!(status.code(), None, "killed, not run to its end");
    assert!(gone(pid));
}

#[tokio::test]
async fn a_group_ends_the_whole_tree() {
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", "sleep 30 & echo $!; wait"])
        .stdout(std::process::Stdio::piped());
    own_group(&mut command);
    command.kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let mut line = String::new();
    tokio::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .await
        .unwrap();
    let started = Pid::from_raw(line.trim().parse().unwrap()).unwrap();
    Group::of(&child).unwrap().kill();
    let status = child.wait().await.unwrap();
    assert_eq!(status.code(), None, "the shell was killed");
    assert!(gone(started), "the program the shell started survived");
}

#[test]
fn cloud_reparse_classifier_accepts_only_documented_cloud_tags() {
    assert!(cloud_reparse_allowed(0x80, None));
    assert!(cloud_reparse_allowed(0, None));
    for variant in 0..16u32 {
        let tag = IO_REPARSE_TAG_CLOUD | (variant << 12);
        assert!(
            cloud_reparse_allowed(FILE_ATTRIBUTE_REPARSE_POINT | 0x80, Some(Ok(tag))),
            "{tag:#x}"
        );
    }
    let reparse = FILE_ATTRIBUTE_REPARSE_POINT | 0x80;
    assert!(!cloud_reparse_allowed(reparse, Some(Ok(0xA000_000C))), "symlink");
    assert!(!cloud_reparse_allowed(reparse, Some(Ok(0xA000_0003))), "junction");
    assert!(!cloud_reparse_allowed(reparse, Some(Ok(0x8000_0000))), "unknown");
    assert!(!cloud_reparse_allowed(reparse, Some(Ok(0x9000_011A))), "extra bits");
    assert!(!cloud_reparse_allowed(reparse, Some(Ok(0x9000_001B))), "other low bits");
    assert!(!cloud_reparse_allowed(reparse, None));
    assert!(!cloud_reparse_allowed(
        reparse,
        Some(Err(std::io::Error::other("tag query failed")))
    ));
    assert!(expected_directory(true, true));
    assert!(!expected_directory(true, false));
    assert!(expected_directory(false, false));
    assert!(expected_directory(false, true));
}

#[test]
fn homebrew() {
    assert_eq!(bash_major("bash version 5.2.15(1)-release\nCopyright"), Some(5));
    assert_eq!(bash_major("GNU bash, version 3.2.57(1)-release (x86_64-apple-darwin23)"), Some(3));
    assert_eq!(bash_major("bash: no version here"), None);
    assert_eq!(HOMEBREW_PATH_DIRS, ["/opt/homebrew/bin", "/opt/homebrew/sbin"]);
    let preferred: Vec<PathBuf> = HOMEBREW_PATH_DIRS.iter().map(PathBuf::from).collect();
    let parts = path_parts(Some(OsStr::new("/usr/bin:/bin")), None, preferred.clone());
    let ahead: Vec<&Path> = parts.iter().take(4).map(PathBuf::as_path).collect();
    assert_eq!(ahead, [Path::new("/opt/homebrew/bin"), Path::new("/opt/homebrew/sbin"), Path::new("/usr/bin"), Path::new("/bin")]);
    let once = path_parts(Some(OsStr::new("/opt/homebrew/bin:/tools/bin")), None, preferred);
    assert_eq!(once[2], PathBuf::from("/tools/bin"));
    assert_eq!(once.iter().filter(|dir| dir.as_path() == Path::new("/opt/homebrew/bin")).count(), 1, "each directory once");
    assert!(SYSTEM_PATH_DIRS.contains(&"/opt/homebrew/sbin") && !SYSTEM_PATH_DIRS.contains(&"/usr/sbin"));
}
