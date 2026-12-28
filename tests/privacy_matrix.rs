//! Unauthorized secondary transmission matrix against the real binary: unrelated
//! environment secrets and private workspace markers must not reach the configured
//! model endpoint, diagnostics, logs, config, store or spill files.
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::Command,
    thread,
};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const SECRET: &str = "sk-PRIVACY_MATRIX_SECRET_4f3a";
const DOCUMENT: &str = "PRIVATE_DOCUMENT_BODY_MARKER_c1";
const PERSONAL: &str = "PRIVATE_HOME_PATH_MARKER_c1";
const PROMPT: &str = "authorized model prompt";

fn walk(root: &Path, found: &mut Vec<std::path::PathBuf>) {
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else {
                found.push(path);
            }
        }
    }
}

#[test]
fn markers_stay_out_of_unauthorized_http_logs_spills_and_config() {
    let base = std::env::var_os("LYON_TEST_XDG_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("lyon-privacy-matrix-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let home = base.join(PERSONAL);
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(home.join("data/lyon")).unwrap();
    fs::create_dir_all(home.join("state/lyon/logs")).unwrap();
    fs::write(work.join("private.md"), format!("{DOCUMENT}\n")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let mock = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut input = BufReader::new(&socket);
        let mut length = 0usize;
        let mut headers = String::new();
        for line in input.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                length = n.parse().unwrap();
            }
            headers.push_str(&line);
            headers.push('\n');
        }
        let mut bytes = vec![0; length];
        input.read_exact(&mut bytes).unwrap();
        let response = r#"{"choices":[{"index":0,"delta":{"content":"PRIVACY_REPLY"},"finish_reason":"stop"}]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
        write!(socket, "data: {response}\r\n\r\ndata: [DONE]\r\n\r\n").unwrap();
        (headers, String::from_utf8(bytes).unwrap())
    });
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
            .current_dir(&work)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("LYON_LOG_FILE", home.join("state/lyon/logs/lyon.log"))
            .env("LYON_RUST_STORE", home.join("data/lyon/store.db"))
            .env("LYON_RUST_BASE_URL", &base_url)
            .env("LYON_RUST_MODEL", "test-model")
            .env("LYON_RUST_API_KEY", "test-key")
            .env("LYON_RUST_NO_UPDATE_CHECK", "1")
            .env("LYON_SHELL_NETWORK", "deny")
            .env("UNRELATED_PRIVACY_TOKEN", SECRET)
            .env("PRIVATE_DOCUMENT_COPY", DOCUMENT)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "args {args:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    let doctor = run(&["--runtime-info", "--output-format", "json"]);
    let doctor_text = format!(
        "{}{}",
        String::from_utf8_lossy(&doctor.stdout),
        String::from_utf8_lossy(&doctor.stderr)
    );
    assert!(doctor_text.contains("checks"), "{doctor_text}");
    let _: Value = serde_json::from_str(&doctor_text).unwrap();
    assert!(!doctor_text.contains(SECRET));
    assert!(!doctor_text.contains(DOCUMENT));
    assert!(!doctor_text.contains(PERSONAL));
    let chat = run(&["-p", PROMPT]);
    assert!(String::from_utf8_lossy(&chat.stdout).contains("PRIVACY_REPLY"));
    let (headers, body) = mock.join().unwrap();
    assert!(body.contains(PROMPT), "authorized prompt reaches the model: {body}");
    let chat_out = String::from_utf8_lossy(&chat.stdout).into_owned();
    let chat_err = String::from_utf8_lossy(&chat.stderr).into_owned();
    // HTTP body is authorized model input: HOME-derived skill path and root entry names
    // are part of its system context, while unrelated secrets and unread document bodies
    // must never appear. Headers, diagnostics and terminal output carry no personal path.
    for text in [&headers, &doctor_text, &chat_out, &chat_err] {
        assert!(!text.contains(SECRET), "secret escaped: {text}");
        assert!(!text.contains(DOCUMENT), "document body escaped: {text}");
        assert!(!text.contains(PERSONAL), "personal path escaped: {text}");
    }
    assert!(!body.contains(SECRET), "environment secret reached model: {body}");
    assert!(!body.contains(DOCUMENT), "unread document body reached model: {body}");
    let mut files = Vec::new();
    walk(&base, &mut files);
    assert!(!files.is_empty());
    for file in files {
        if file.starts_with(&work) { continue; }
        let bytes = fs::read(&file).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        for marker in [SECRET, DOCUMENT] {
            assert!(!text.contains(marker), "{} leaked into {}", marker, file.display());
        }
        let name = file.to_string_lossy();
        if name.contains("/logs/") || name.contains("/spills/") {
            assert!(!text.contains(PERSONAL), "personal path leaked into {}", file.display());
        }
        #[cfg(unix)]
        {
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            if name.contains("/logs/") {
                assert_eq!(mode & 0o077, 0, "log {} must be private: {mode:o}", file.display());
            }
        }
    }
    let _ = fs::remove_dir_all(&base);
}
