use std::process::Command;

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
