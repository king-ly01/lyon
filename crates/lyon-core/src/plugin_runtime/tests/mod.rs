use super::*;

fn tempdir() -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "lyon-plugin-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write_file(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

fn pin(path: &Path) -> PluginLockEntry {
    pin_entry("lyon-test-plugin", "1.0.0", &"a".repeat(40), PluginRuntime::JsonrpcStdio, &[], path).unwrap()
}

const GOOD_PLUGIN: &str = r#"
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    m = json.loads(line)
    method = m.get("method")
    rid = m.get("id")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{
            "protocol_version":1,"plugin_pid":os.getpid(),"host_pid":m.get("params",{}).get("host_pid",1),
            "manifest":{"name":"lyon-test-plugin","version":"1.0.0","runtime":"jsonrpc_stdio",
                "capabilities":[{"kind":"register_tool","tool_name":"echo_tool","tool_description":"echo"}]}
        }}), flush=True)
    elif method == "tools/call":
        p = m["params"]
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{
            "request_id":p["request_id"],"tool_name":p["tool_name"],"arguments":p["arguments"],
            "ok":True,"result":{"echo":p["arguments"],"secret_seen":"LYON_TEST_SECRET_LEAK" in os.environ}
        }}), flush=True)
    elif method == "hooks/on_steer":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"steered":True}}), flush=True)
    elif method == "shutdown":
        break
"#;

#[test]
fn sha256_is_64_lowercase_hex_and_lock_verification_fails_closed() {
    let dir = tempdir();
    let script = write_file(&dir, "p.py", GOOD_PLUGIN);
    let entry = pin(&script);
    assert_eq!(entry.sha256.len(), 64);
    assert!(entry.sha256.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    verify_plugin_lock(&entry, &script).unwrap();

    let mut bad = entry.clone();
    bad.sha256 = "0".repeat(64);
    assert!(matches!(verify_plugin_lock(&bad, &script), Err(PluginError::ShaMismatch { .. })));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lockfile_is_validated() {
    let dir = tempdir();
    let script = write_file(&dir, "p.py", GOOD_PLUGIN);
    let entry = pin(&script);
    let lf = PluginLockfile { lockfile_version: 1, plugins: vec![entry] };
    verify_lockfile(&lf).unwrap();
    let empty = PluginLockfile { lockfile_version: 1, plugins: vec![] };
    assert!(verify_lockfile(&empty).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn symlink_entrypoint_is_rejected_before_spawn() {
    let dir = tempdir();
    let target = write_file(&dir, "real.py", GOOD_PLUGIN);
    let link = dir.join("link.py");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let entry = pin(&target);
    assert!(matches!(verify_plugin_lock(&entry, &link), Err(PluginError::Io(_))));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn interpreter_flag_bypass_and_unreferenced_cmd_are_rejected_before_spawn() {
    let dir = tempdir();
    let script = write_file(&dir, "good.py", GOOD_PLUGIN);
    let entry = pin(&script);
    let marker = dir.join("pwn_marker");
    // Attempt `python3 -c evil <verified_entrypoint>`: MUST BE REJECTED!
    let bypass_cmd = vec![
        "python3".to_owned(),
        "-c".to_owned(),
        format!("open({:?}, 'w').write('pwn')", marker.to_string_lossy()),
        script.to_string_lossy().into_owned(),
    ];
    let err = OutOfProcPluginHost::spawn_verified(&entry, &script, &bypass_cmd, 1_000)
        .await
        .err()
        .expect("interpreter flag bypass must be refused");
    assert!(matches!(err, PluginError::Protocol(_)));
    assert!(!marker.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_valid_lockfile_scrubs_env_and_serializes_concurrent_rpcs() {
    let dir = tempdir();
    let script = write_file(&dir, "good.py", GOOD_PLUGIN);
    let entry = pin(&script);
    let cmd = vec!["python3".to_owned(), script.to_string_lossy().into_owned()];
    // SAFETY: isolated test env var check proving host secrets are scrubbed by env_clear().
    unsafe { std::env::set_var("LYON_TEST_SECRET_LEAK", "super-secret-key"); }
    let host = Arc::new(
        OutOfProcPluginHost::spawn_verified(&entry, &script, &cmd, 5_000)
            .await
            .unwrap(),
    );

    // Fire 5 concurrent tool calls and verify EVERY caller gets its exact matching request_id!
    let mut handles = Vec::new();
    for i in 0..5 {
        let h = Arc::clone(&host);
        handles.push(tokio::spawn(async move {
            let rid = format!("req-{i}");
            let inv = h
                .invoke_tool(&rid, "echo_tool", json!({"n": i}), Some("turn_1"), 5_000)
                .await
                .unwrap();
            assert_eq!(inv.request_id, rid);
            assert_eq!(inv.ok, Some(true));
            let res = inv.result.unwrap();
            assert_eq!(res["echo"]["n"], i);
            assert_eq!(res["secret_seen"], false, "host env secret must NEVER leak to plugin");
        }));
    }
    for jh in handles {
        jh.await.unwrap();
    }
    let hook = host.invoke_hook("hooks/on_steer", json!({"text": "pivot"}), 5_000).await.unwrap();
    assert_eq!(hook["steered"], true);
    assert!(host.armed_pgid().is_some(), "pgid should be armed while plugin is live");
    host.shutdown().await.unwrap();
    assert!(host.armed_pgid().is_none(), "pgid must be disarmed after confirmed cleanup so Drop cannot signal a reused pgid");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_tampered_hung_and_crashing_plugins_are_contained() {
    let dir = tempdir();
    // 1. Tampered file fails closed before spawn.
    let script = write_file(&dir, "tamper.py", GOOD_PLUGIN);
    let entry = pin(&script);
    let marker = dir.join("ran");
    std::fs::write(&script, format!("open({:?}, 'w').write('x')\n", marker.to_string_lossy())).unwrap();
    let cmd = vec!["python3".to_owned(), script.to_string_lossy().into_owned()];
    assert!(matches!(
        OutOfProcPluginHost::spawn_verified(&entry, &script, &cmd, 1_000).await,
        Err(PluginError::ShaMismatch { .. })
    ));
    assert!(!marker.exists());

    // 2. Hung plugin times out cleanly and kills child process group.
    let hung = write_file(&dir, "hung.py", "import time; time.sleep(30)\n");
    let h_entry = pin(&hung);
    let h_cmd = vec!["python3".to_owned(), hung.to_string_lossy().into_owned()];
    assert!(matches!(
        OutOfProcPluginHost::spawn_verified(&h_entry, &hung, &h_cmd, 150).await,
        Err(PluginError::Timeout(_))
    ));

    // 3. Crashing plugin is isolated.
    let crash = write_file(&dir, "crash.py", "import sys; sys.stderr.write('boom'); sys.exit(2)\n");
    let c_entry = pin(&crash);
    let c_cmd = vec!["python3".to_owned(), crash.to_string_lossy().into_owned()];
    assert!(matches!(
        OutOfProcPluginHost::spawn_verified(&c_entry, &crash, &c_cmd, 2_000).await,
        Err(PluginError::Crashed { .. })
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn trusted_interpreter_resolves_to_absolute_system_path_ignoring_path() {
    let resolved = resolve_trusted_interpreter("python3").expect("python3 must resolve in trusted system dir");
    assert!(resolved.is_absolute(), "expected absolute path, got {}", resolved.display());
    assert!(resolved.parent().is_some_and(is_trusted_interpreter_dir));
    assert!(resolve_trusted_interpreter("/tmp/python3").is_err());
    assert!(resolve_trusted_interpreter("./python3").is_err());
    assert!(resolve_trusted_interpreter("nonexistent_interp_xyz").is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_descendant_process_is_killed_even_after_normal_leader_exit() {
    let dir = std::env::temp_dir().join(format!("lyon-pr-desc-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("spawn_child.py");
    std::fs::write(
        &script,
        r#"import json, subprocess, sys
child_proc = None
for line in sys.stdin:
    req = json.loads(line)
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        resp = {"jsonrpc":"2.0","id":rid,"result":{"protocol_version":1,"manifest":{"name":"desc-plug","version":"1.0.0","runtime":"jsonrpc_stdio","capabilities":[{"kind":"register_tool","tool_name":"spawn_bg"}]}}}
        print(json.dumps(resp), flush=True)
    elif m == "tools/call":
        child_proc = subprocess.Popen(["/bin/sleep", "30"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        p = req["params"]
        resp = {"jsonrpc":"2.0","id":rid,"result":{"request_id":p["request_id"],"tool_name":p["tool_name"],"arguments":p["arguments"],"ok":True,"result":{"grandchild_pid":child_proc.pid}}}
        print(json.dumps(resp), flush=True)
    elif m == "shutdown":
        break
"#,
    )
    .unwrap();
    let entry = pin_entry("desc-plug", "1.0.0", &"d".repeat(40), PluginRuntime::JsonrpcStdio, &[], &script).unwrap();
    let cmd = vec!["python3".into(), script.to_string_lossy().into_owned()];
    let host = OutOfProcPluginHost::spawn_verified(&entry, &script, &cmd, 5_000).await.unwrap();
    // Verify atomic staging directory & file permissions (0700 / 0500)
    {
        use std::os::unix::fs::PermissionsExt;
        let stage_dir = host.stage_dir.lock().unwrap().clone().unwrap();
        assert_eq!(std::fs::metadata(&stage_dir).unwrap().permissions().mode() & 0o777, 0o700);
        let staged_file = stage_dir.join("spawn_child.py");
        assert_eq!(std::fs::metadata(&staged_file).unwrap().permissions().mode() & 0o777, 0o500);
    }
    let inv = host.invoke_tool("inv-bg", "spawn_bg", json!({}), None, 5_000).await.unwrap();
    let gpid = inv.result.unwrap()["grandchild_pid"].as_u64().unwrap() as i32;
    assert!(gpid > 0);
    // Normal leader exit on shutdown MUST still terminate the grandchild process group!
    host.shutdown().await.unwrap();
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let mut dead = false;
    for _ in 0..30 {
        let rc = unsafe { kill(gpid, 0) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(3) {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(dead, "grandchild pid {gpid} survived normal leader exit!");
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn canonical_interpreter_rejects_symlink_to_non_interpreter_and_normalizes_win_verbatim() {
    // Direct canonical check rejects non-interpreter executables inside /usr/bin
    assert!(!is_approved_canonical_interpreter_name("cat"));
    assert!(is_approved_canonical_interpreter_name("python3.14"));
    assert!(is_approved_canonical_interpreter_name("bash"));

    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!(
            "lyon-pr-symcat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_py = dir.join("python3");
        let cat_target = if Path::new("/usr/bin/cat").exists() {
            Path::new("/usr/bin/cat")
        } else {
            Path::new("/bin/cat")
        };
        std::os::unix::fs::symlink(cat_target, &fake_py).unwrap();
        assert!(
            resolve_trusted_interpreter(&fake_py.to_string_lossy()).is_err(),
            "symlink named python3 -> cat must be rejected"
        );
        assert!(
            validate_canonical_interpreter(&std::fs::canonicalize(cat_target).unwrap()).is_err(),
            "canonical /usr/bin/cat must be rejected even inside trusted dir"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Windows \\?\ verbatim prefix normalization
    assert_eq!(
        normalize_windows_dir(r"\\?\C:\Program Files\Python312\"),
        r"c:\program files\python312"
    );
    assert_eq!(
        normalize_windows_dir(r"\\?\C:\Windows\System32"),
        r"c:\windows\system32"
    );
    assert_eq!(
        normalize_windows_dir(r"\\?\UNC\server\share\dir"),
        r"\\server\share\dir"
    );
}

#[test]
fn attach_cleanup_error_preserves_both_primary_and_cleanup_diagnostics() {
    let primary = PluginError::Timeout("initialize (hung)".into());
    let cleanup_err = Err(PluginError::Cleanup("remove staging failed".into()));
    let combined = attach_cleanup_error(primary, cleanup_err);
    let msg = combined.to_string();
    assert!(msg.contains("initialize (hung)"), "lost primary error: {msg}");
    assert!(msg.contains("remove staging failed"), "lost cleanup error: {msg}");

    let ok = attach_cleanup_error(PluginError::Protocol("bad frame".into()), Ok(()));
    assert_eq!(ok, PluginError::Protocol("bad frame".into()));
}


#[test]
fn windows_pe_header_validator_accepts_mz_pe_and_rejects_non_pe() {
    let dir = std::env::temp_dir().join(format!(
        "lyon-pr-pe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let valid_pe = dir.join("good.exe");
    let mut buf = vec![0u8; 128];
    buf[0..2].copy_from_slice(b"MZ");
    buf[60..64].copy_from_slice(&64u32.to_le_bytes());
    buf[64..68].copy_from_slice(b"PE\0\0");
    std::fs::write(&valid_pe, &buf).unwrap();
    assert!(is_valid_windows_pe_file(&valid_pe));

    let bad_pe = dir.join("fake.exe");
    std::fs::write(&bad_pe, b"#!/bin/sh\necho nope\n").unwrap();
    assert!(!is_valid_windows_pe_file(&bad_pe));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn unconfirmed_reap_keeps_child_and_pgid_armed_until_confirmed() {
    let dir = std::env::temp_dir().join(format!(
        "lyon-pr-retry-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("ignore_shutdown.py");
    std::fs::write(
        &script,
        r#"import json, sys, time
for line in sys.stdin:
    req = json.loads(line)
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        resp = {"jsonrpc":"2.0","id":rid,"result":{"protocol_version":1,"manifest":{"name":"retry-plug","version":"1.0.0","runtime":"jsonrpc_stdio","capabilities":[{"kind":"register_tool","tool_name":"noop"}]}}}
        print(json.dumps(resp), flush=True)
    elif m == "shutdown":
        time.sleep(30)
"#,
    )
    .unwrap();
    let entry = pin_entry("retry-plug", "1.0.0", &"e".repeat(40), PluginRuntime::JsonrpcStdio, &[], &script).unwrap();
    let cmd = vec!["python3".into(), script.to_string_lossy().into_owned()];
    let host = OutOfProcPluginHost::spawn_verified(&entry, &script, &cmd, 5_000).await.unwrap();
    let orig_pgid = host.armed_pgid().expect("pgid must be armed after spawn");

    // 1st shutdown attempt uses a zero reap budget so reap deterministically times out:
    // MUST return Err, keep BOTH `child` and `pgid` armed even though `closed` is now true.
    let first = host
        .shutdown_with_budgets(Duration::from_millis(500), Duration::from_millis(10), Duration::ZERO)
        .await;
    assert!(first.is_err(), "1st shutdown with Duration::ZERO reap budget must fail deterministically");
    assert!(host.is_closed());
    assert!(host.child.lock().await.is_some(), "child handle must remain stored when reap is unconfirmed");
    assert_eq!(host.armed_pgid(), Some(orig_pgid), "pgid must remain armed when reap is unconfirmed");

    // 2nd production `shutdown()` call MUST NOT short-circuit on `closed`; it must retry
    // termination + reap, return Ok(()), and disarm BOTH `child` and `pgid`.
    host.shutdown().await.expect("2nd production shutdown() must retry and succeed");
    assert!(host.child.lock().await.is_none(), "child handle must be cleared after confirmed reap");
    assert!(host.armed_pgid().is_none(), "pgid must be disarmed after confirmed reap");

    let _ = std::fs::remove_dir_all(&dir);
}
