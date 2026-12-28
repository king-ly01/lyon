use std::process::Command;

#[cfg(unix)]
#[test]
fn attached_terminal_dispatch() {
    let status = Command::new("python3")
        .args(["-B", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/attached_terminal.py"), env!("CARGO_BIN_EXE_lyon-rust")])
        .status().unwrap();
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn sigterm_restores_idle_pty() {
    for case in ["preview", "idle", "live"] {
        let status = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/tty_recovery.py"
            ))
            .arg(case)
            .arg(env!("CARGO_BIN_EXE_lyon-rust"))
            .status()
            .unwrap();
        assert!(status.success(), "{case}");
    }
}

#[test]
fn real_terminal_modes() {
    let output = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/terminal.py"))
        .arg(env!("CARGO_BIN_EXE_lyon-rust"))
        .output()
        .expect("PTY smoke test requires python3 on Linux");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn non_tty_keeps_five_line_splash() {
    for args in [vec![], vec!["inline"], vec!["alternate"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 5);
        assert!(!output.stdout.contains(&0x1b));
    }
}
