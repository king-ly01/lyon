use std::process::Command;

#[test]
fn interactive_provider_onboarding() {
    run("tests/connect.py");
}

#[test]
fn profile_and_private_request_context() {
    run("tests/context.py");
}

#[test]
fn stdio_mcp_round_trip() {
    run("tests/mcp.py");
}

#[test]
fn live_approvals_completion_and_scrollback() {
    run("tests/live.py");
}

#[test]
fn live_progress_and_structured_output() {
    run("tests/progress.py");
}

#[test]
fn assistant_cli_and_both_terminal_modes() {
    run("tests/assistant.py");
}

fn run(script: &str) {
    let output = Command::new("python3")
        .args(["-I", script, env!("CARGO_BIN_EXE_lyon-rust")])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
