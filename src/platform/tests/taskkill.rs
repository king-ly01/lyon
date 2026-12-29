use super::*;

#[test]
fn invocation_uses_absolute_system_taskkill_and_tree_force_flags() {
    #[cfg(windows)]
    let system_dir = std::path::Path::new(r"C:\Windows\System32");
    #[cfg(not(windows))]
    let system_dir = std::path::Path::new("/Windows/System32");
    let invocation = taskkill_invocation(system_dir, 4321).unwrap();
    assert_eq!(invocation.exe, system_dir.join("taskkill.exe"));
    assert_eq!(invocation.args, ["/PID", "4321", "/T", "/F"]);

    let error = taskkill_invocation(system_dir, 0)
        .unwrap_err()
        .to_string();
    assert!(error.contains("pid 0"), "{error}");
    let error = taskkill_invocation(std::path::Path::new("Windows/System32"), 7)
        .unwrap_err()
        .to_string();
    assert!(error.contains("absolute"), "{error}");
    let error = taskkill_invocation(std::path::Path::new(""), 7)
        .unwrap_err()
        .to_string();
    assert!(error.contains("absolute"), "{error}");
}

#[test]
fn invalid_pid_and_resolver_failure_are_fail_closed() {
    let error = build_taskkill_invocation(
        || panic!("resolver must not run for pid 0"),
        0,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("pid 0"), "{error}");

    let error =
        build_taskkill_invocation(|| Err("GetSystemDirectoryW failed: 5".into()), 99)
            .unwrap_err()
            .to_string();
    assert!(error.contains("GetSystemDirectoryW"), "{error}");
}

#[cfg(unix)]
#[test]
fn helper_nonzero_exit_and_timeout_are_reported_as_failures() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let child = Command::new("/bin/sh")
        .args(["-c", "exit 7"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let error = wait_taskkill_child(child, Duration::from_secs(2))
        .unwrap_err()
        .to_string();
    assert!(error.contains("exit status"), "{error}");

    let child = Command::new("/bin/sh")
        .args(["-c", "sleep 5"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let error = wait_taskkill_child(child, Duration::from_millis(200))
        .unwrap_err()
        .to_string();
    assert!(error.contains("timed out"), "{error}");
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "cleanup must share the one deadline, took {:?}",
        started.elapsed()
    );

    let child = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_taskkill_child(child, Duration::from_secs(2)).unwrap();
}

#[test]
fn source_never_invokes_bare_taskkill_from_path() {
    let source = concat!(include_str!("../../platform.rs"), "\n", include_str!("../process.rs"), "\n", include_str!("../roots.rs"));
    let bare = format!("Command::new({}taskkill{})", '"', '"');
    assert!(!source.contains(&bare), "bare taskkill lookup would inherit CWD/PATH");
    assert!(source.contains("get_system_directory_w"));
    assert!(source.contains("\"/T\".into()"));
}
