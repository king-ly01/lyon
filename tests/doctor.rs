//! `--doctor` and `--runtime-info` against the real binary. The failing grade is driven by
//! the environment alone: a `LYON_SHELL_NETWORK` no policy accepts fails exactly `sandbox`
//! and `permissions` on every host, whatever its backend, desktop, profiles or mode bits.
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const IDS: [&str; 6] = [
    "workspace",
    "sandbox",
    "permissions",
    "audit_storage",
    "model_config",
    "desktop_env",
];
const INVALID_NETWORK: &str = "invalid";
const REFUSAL: &str = "LYON_SHELL_NETWORK must be deny, allow or empty";

/// One offline run from a throwaway workspace and home, with a model that needs no network
/// and whose audit directories do not exist yet.
fn lyon(home: &Path, network: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lyon-rust"));
    command
        .current_dir(home.join("work"))
        .env_clear()
        .env("HOME", home)
        .env("LYON_RUST_STORE", home.join("store/lyon.db"))
        .env("LYON_RUST_BASE_URL", "http://127.0.0.1:1/v1")
        .env("LYON_RUST_MODEL", "test")
        .env("LYON_RUST_API_KEY", "fake");
    if let Some(network) = network {
        command.env("LYON_SHELL_NETWORK", network);
    }
    command.args(args).output().unwrap()
}

fn text(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).unwrap()
}

/// The `(grade, id, summary)` of one `[GRADE] id: summary` line of the text report.
fn check_line(line: &str) -> (&str, &str, &str) {
    let (grade, rest) = line
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .unwrap_or_else(|| panic!("{line:?} is not a check line"));
    let (id, summary) = rest
        .split_once(": ")
        .unwrap_or_else(|| panic!("{line:?} has no summary"));
    assert!(matches!(grade, "PASS" | "WARN" | "FAIL"), "{line}");
    assert!(!summary.is_empty(), "{line}");
    (grade, id, summary)
}

/// The `(grade, id)` of every check in a text report, demanding a `  fix:` line under each
/// check that does not pass and under nothing else.
fn graded(report: &str) -> Vec<(&str, &str)> {
    let lines: Vec<&str> = report.lines().collect();
    let mut seen = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let (grade, id, _) = check_line(lines[index]);
        let fix = lines.get(index + 1).is_some_and(|next| {
            next.starts_with("  fix: ") && next.len() > "  fix: ".len()
        });
        assert_eq!(fix, grade != "PASS", "{report}");
        seen.push((grade, id));
        index += if fix { 2 } else { 1 };
    }
    seen
}

/// The `checks` of a runtime-info document, with the shape both surfaces promise: the six
/// ids in order, the grade spelled as the text spells it, and a `fix` under exactly the
/// checks that do not pass.
fn checks(info: &Value) -> Vec<Value> {
    let checks = info["checks"]
        .as_array()
        .unwrap_or_else(|| panic!("no checks in {info}"))
        .clone();
    assert_eq!(
        checks.iter().map(|check| check["id"].as_str().unwrap()).collect::<Vec<_>>(),
        IDS,
        "{info}"
    );
    for check in &checks {
        let status = check["status"].as_str().unwrap_or_else(|| panic!("{check}"));
        assert!(matches!(status, "PASS" | "WARN" | "FAIL"), "{check}");
        assert!(
            check["summary"].as_str().is_some_and(|summary| !summary.is_empty()),
            "{check}"
        );
        assert_eq!(check.get("fix").is_some(), status != "PASS", "{check}");
    }
    checks
}

fn failing(info: &Value) -> Vec<String> {
    checks(info)
        .iter()
        .filter(|check| check["status"] == "FAIL")
        .map(|check| check["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn doctor_exits_1_after_the_whole_report_once_a_check_fails() {
    let home = std::env::temp_dir().join(format!("lyon-doctor-cli-{}", std::process::id()));
    fs::create_dir_all(home.join("work")).unwrap();

    // Text: all six checks in order, each failure with its fix, the last check still printed,
    // and only then exit 1, with nothing on stderr.
    let output = lyon(&home, Some(INVALID_NETWORK), &["--doctor"]);
    let report = text(&output);
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = graded(report);
    assert_eq!(seen.iter().map(|(_, id)| *id).collect::<Vec<_>>(), IDS, "{report}");
    assert_eq!(
        seen.iter().filter(|(grade, _)| *grade == "FAIL").map(|(_, id)| *id).collect::<Vec<_>>(),
        ["sandbox", "permissions"],
        "{report}"
    );
    for id in ["workspace", "audit_storage", "model_config"] {
        assert_eq!(
            seen.iter().find(|(_, check)| *check == id).unwrap().0,
            "PASS",
            "{report}"
        );
    }
    let sandbox = report.lines().find(|line| line.starts_with("[FAIL] sandbox: ")).unwrap();
    assert!(sandbox.ends_with(REFUSAL), "{report}");

    // JSON: the same report, exit 1 after it.
    let output = lyon(&home, Some(INVALID_NETWORK), &["--doctor", "--output-format", "json"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(output.stderr.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
    let info: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(failing(&info), ["sandbox", "permissions"], "{info}");
    assert!(
        checks(&info)[1]["summary"].as_str().unwrap().ends_with(REFUSAL),
        "{info}"
    );

    // `--runtime-info` reports the same failure and still exits 0, as JSON and as text.
    for args in [
        &["--runtime-info", "--output-format", "json"][..],
        &["--runtime-info"][..],
    ] {
        let output = lyon(&home, Some(INVALID_NETWORK), args);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output));
        assert!(output.stderr.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
        let info: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(failing(&info), ["sandbox", "permissions"], "{info}");
    }

    // A warning is not a failure: with the sandbox off nothing fails, so `--doctor` exits 0.
    let output = lyon(&home, None, &["--doctor", "--sandbox", "off"]);
    let report = text(&output);
    assert_eq!(output.status.code(), Some(0), "{report}");
    assert!(
        report.lines().any(|line| line.starts_with("[WARN] sandbox: ")),
        "{report}"
    );
    assert!(graded(report).iter().all(|(grade, _)| *grade != "FAIL"), "{report}");
    let output = lyon(&home, None, &["--doctor", "--sandbox", "off", "--output-format", "json"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let info: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(failing(&info).is_empty(), "{info}");
    assert_eq!(checks(&info)[1]["status"], "WARN", "{info}");

    fs::remove_dir_all(&home).unwrap();
}
