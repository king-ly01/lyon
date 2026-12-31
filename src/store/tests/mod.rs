use super::*;

/// HM-SBX-P0-4: a kernel or filesystem without `renameat2(RENAME_NOREPLACE)`
/// (ENOSYS on old kernels, EINVAL on overlayfs and some FUSE) still publishes a
/// store safely: the second name is made with `link(2)`, an existing target is
/// never replaced, and no path is ever a plain rename.
#[test]
#[cfg(unix)]
fn hm_sbx_p0_4_store_rename_fallback() {
    // The two errnos that mean "renameat2 is not available here" are recognised
    // however the error is boxed; everything else is a real failure.
    #[cfg(unix)]
    for errno in [rustix::io::Errno::NOSYS, rustix::io::Errno::INVAL] {
        let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(errno);
        assert!(rename_unsupported(&*boxed), "{errno:?}");
        // A wrapper around the raw errno is read through its source chain.
        let wrapped: Box<dyn std::error::Error + Send + Sync> =
            Box::new(std::io::Error::other(boxed));
        assert!(rename_unsupported(&*wrapped), "{errno:?}");
        // An `io::Error` carrying the raw code (what the libc backend produces) too.
        let raw: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::from_raw_os_error(errno.raw_os_error()));
        assert!(rename_unsupported(&*raw), "{errno:?}");
    }
    #[cfg(unix)]
    for errno in [rustix::io::Errno::EXIST, rustix::io::Errno::PERM, rustix::io::Errno::NOENT] {
        let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(errno);
        assert!(!rename_unsupported(&*boxed), "{errno:?}");
    }
    #[cfg(unix)]
    {
        let plain: Box<dyn std::error::Error + Send + Sync> = "not an errno".into();
        assert!(!rename_unsupported(&*plain));
    }

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lyon-p0-4-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let temporary = dir.join("pinned.json.tmp");
    let path = dir.join("pinned.json");
    std::fs::write(&temporary, b"{\"new\":1}").unwrap();
    link_fallback(&temporary, &path).unwrap();
    assert!(!temporary.exists(), "the temporary name is dropped");
    assert_eq!(std::fs::read(&path).unwrap(), b"{\"new\":1}");

    // A target another process created meanwhile is kept byte for byte.
    std::fs::write(&temporary, b"{\"new\":2}").unwrap();
    link_fallback(&temporary, &path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"{\"new\":1}");
    assert!(!temporary.exists());

    // The full publication path agrees with NOREPLACE on this filesystem too.
    std::fs::write(&temporary, b"{\"new\":3}").unwrap();
    publish_new(&temporary, &path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"{\"new\":1}");
    let fresh = dir.join("fresh.json");
    std::fs::remove_file(&temporary).unwrap();
    publish_new(&temporary, &fresh).unwrap_err();
    assert!(!fresh.exists(), "a missing temporary publishes nothing");
    std::fs::write(&temporary, b"{\"fresh\":true}").unwrap();
    publish_new(&temporary, &fresh).unwrap();
    assert_eq!(std::fs::read(&fresh).unwrap(), b"{\"fresh\":true}");
    // A successful NOREPLACE rename consumes the temporary name; the non-Unix
    // link publication leaves it for the caller's cleanup.
    #[cfg(unix)]
    assert!(!temporary.exists(), "a first publication consumes the temporary name");
    let _ = std::fs::remove_file(&temporary);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn publish_new_never_replaces_and_moves_complete_store() {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lyon-publish-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let temporary = dir.join("new.tmp");
    let path = dir.join("store.db");

    // Existing destination wins untouched; the temporary is left for caller cleanup.
    std::fs::write(&temporary, b"new").unwrap();
    std::fs::write(&path, b"winner").unwrap();
    publish_new(&temporary, &path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"winner");
    let _ = std::fs::remove_file(&temporary);

    // Successful publication consumes the temporary name and yields one complete file.
    std::fs::write(&temporary, b"complete").unwrap();
    let fresh = dir.join("fresh.db");
    publish_new(&temporary, &fresh).unwrap();
    assert_eq!(std::fs::read(&fresh).unwrap(), b"complete");
    assert!(!temporary.exists());

    // Missing source propagates its error and creates nothing.
    let missing = dir.join("missing.db");
    let absent = dir.join("absent.db");
    assert!(publish_new(&missing, &absent).is_err());
    assert!(!absent.exists());
    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn cancelled_initialization_discards_its_complete_staging_store() -> Result<()> {
    let temp = Temp::new();
    // Cancelled at the last point that can still fail: the whole store is built under
    // its staging name and nothing is published under the final name.
    let cancelled = initialize_with(&temp.db(), |staged| {
        assert!(staged.exists(), "the staged store is complete when cancelled");
        assert!(std::fs::metadata(staged)?.len() > 0);
        Err("cancelled".into())
    });
    assert!(cancelled.is_err(), "the cancellation reaches the caller");
    assert!(!temp.db().exists(), "a cancelled open publishes nothing");
    let names: Vec<_> = std::fs::read_dir(&temp.0)?
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        names.is_empty(),
        "the staged store leaves with the cancellation: {names:?}"
    );

    // The next initialization is untouched by it and publishes one complete store.
    let store = Store::open(&temp.db())?;
    let id = store.create("after-cancel").await?;
    store
        .append(&id, 0, &[json!({"content": "durable"})])
        .await?;
    drop(store);
    assert_eq!(
        Store::open(&temp.db())?.load(&id).await?,
        vec![json!({"content": "durable"})]
    );
    Ok(())
}

#[tokio::test]
async fn recovery_removes_only_its_own_orphaned_staging_and_restarts_complete() -> Result<()> {
    let temp = Temp::new();
    // A builder that died before publishing leaves its staging name behind with the
    // staging-only header. Recovery removes that one name under the initialization lock
    // and publishes exactly one complete store.
    let orphan = temp.0.join(".lyon-init-999999-0");
    {
        let mut db = Connection::open(&orphan)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (_, sql) in schema() {
            tx.execute_batch(&sql)?;
        }
        tx.pragma_update(None, "application_id", STAGING_APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", 1)?;
        tx.commit()?;
    }
    // Names that merely share the prefix are the user's: recovery leaves them alone,
    // even a numeric lookalike such as `.lyon-init-123-456`.
    let lookalikes = [
        ".lyon-init-notes.txt",
        ".lyon-init-",
        ".lyon-init-7-x",
        ".lyon-init--1",
        ".lyon-init-1-2-3",
    ];
    for name in lookalikes {
        std::fs::write(temp.0.join(name), name.as_bytes()).unwrap();
    }
    // A real, populated Lyon store that merely carries that staging-shaped name is still
    // the user's: it has the published application id, not the staging marker.
    let owned = temp.0.join(".lyon-init-123-456");
    let kept = {
        let mut db = Connection::open(&owned)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (_, sql) in schema() {
            tx.execute_batch(&sql)?;
        }
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", 1)?;
        tx.commit()?;
        let owner = Store::open(&owned)?;
        let id = owner.create("user-kept").await?;
        owner.append(&id, 0, &[json!({"content": "not an orphan"})]).await?;
        id
    };
    let store = Store::open(&temp.db())?;
    assert!(!orphan.exists(), "orphan staging is recovered");
    for name in lookalikes {
        assert_eq!(
            std::fs::read(temp.0.join(name))?,
            name.as_bytes(),
            "{name} is not a staging name of ours and must survive"
        );
    }
    assert!(owned.exists(), "a populated Lyon store with a staging-shaped name survives");
    assert_eq!(
        Store::open(&owned)?.load(&kept).await?,
        vec![json!({"content": "not an orphan"})]
    );
    let names: Vec<_> = std::fs::read_dir(&temp.0)?
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(names.contains(&std::ffi::OsString::from("store.db")));
    assert!(
        names
            .iter()
            .all(|name| !staging_name(name) || name == ".lyon-init-123-456"),
        "only the numeric lookalike the user owns keeps a staging-shaped name"
    );

    let id = store.create("restart").await?;
    store
        .append(&id, 0, &[json!({"content": "durable"})])
        .await?;
    drop(store);
    let reopened = Store::open(&temp.db())?;
    assert_eq!(
        reopened.load(&id).await?,
        vec![json!({"content": "durable"})]
    );
    assert!(std::fs::read_dir(&temp.0)?.all(|entry| {
        let name = entry.unwrap().file_name();
        !staging_name(&name) || name == ".lyon-init-123-456"
    }));
    Ok(())
}
use serde_json::json;
use std::path::PathBuf;

struct Temp(PathBuf);
#[test]
fn short_output_masks_multiple_fields_including_exact_boundary56() -> Result<()> {
    let tmp = Temp::new();
    let store = Store::open(&tmp.db())?;
    let line = "Authorization: Bearer fakeAlpha56\npassword=\"fakeBeta56 tail56\"\ntoken=fakeGamma56\n";
    for n in [line.len(), 24 * 1024 - 1, 24 * 1024, 24 * 1024 + 1] {
        let raw = format!("{line}{}", "a".repeat(n-line.len()));
        let clean = store.summarize_output("fixture", &raw);
        for marker in ["fakeAlpha56", "fakeBeta56", "tail56", "fakeGamma56"] {
            assert!(!clean.contains(marker), "{n}: {marker}");
        }
        if n <= 24 * 1024 { assert_eq!(clean.matches("[REDACTED]").count(), 3); }
    }
    Ok(())
}

#[test]
fn r43_output_boundaries_redaction_anchors_and_pages() -> Result<()> {
    let tmp = Temp::new();
    let store = Store::open(&tmp.db())?;
    for text in ["x".repeat(24 * 1024), "ok\n".repeat(400)] {
        assert_eq!(store.summarize_output("a", &text), text);
    }
    let mut text = "head\n".repeat(90);
    text.push_str("fatal: Bearer secret123\nfatal: Bearer secret123\n");
    // A quoted value runs past its first space: the whole of it goes, in the summary
    // and in the spilled copy alike.
    text.push_str("error: password=\"alpha beta gamma\"\n");
    for i in 0..30 { text.push_str(&format!("error: {i}\n")); }
    text.push_str("-----BEGIN PRIVATE KEY-----\nsecret123\n-----END PRIVATE KEY-----\n");
    text.push_str(&"tail\n".repeat(300));
    let summary = store.summarize_output("a", &text);
    let meta: Value = serde_json::from_str(summary.lines().last().unwrap())?;
    assert_eq!(meta["anchor_lines"].as_array().unwrap().len(), 24);
    assert_eq!(meta["anchor_lines"][1], 93);
    assert!(!summary.contains("secret123"));
    assert!(summary.contains("password=\"[REDACTED]\""), "{summary}");
    assert!(!summary.contains("beta gamma"), "{summary}");
    let file = tmp.0.join("tool-outputs/a/out-1.log");
    assert!(!std::fs::read_to_string(&file)?.contains("secret123"));
    assert!(!std::fs::read_to_string(&file)?.contains("beta gamma"));
    let args = r#"{"output_id":"out-1","offset_line":91,"limit_lines":1}"#;
    let page = store.read_tool_output("a", args)?;
    assert!(page.starts_with("L91: fatal: Bearer [REDACTED]\n") && page.contains("offset_line=92"));
    assert!(store.read_tool_output("b", args).is_err());
    for id in ["../a/out-1", "", "out-1.log", "/tmp/log"] {
        assert!(store.read_tool_output("a", &json!({"output_id":id}).to_string()).is_err());
    }
    let huge = "文".repeat(1_400_000);
    let summary = store.summarize_output("a", &huge);
    assert!(summary.contains("\"truncated\":true"));
    assert!(tmp.0.join("tool-outputs/a/out-2.log").metadata()?.len() <= 4*1024*1024);
    Ok(())
}

/// T-05: a cargo test log of about 12 KiB over 260 lines stays in the turn instead of
/// being spilled to a file the model must page back in with read_tool_output.
#[test]
fn twelve_kib_output_stays_inline_without_spill() -> Result<()> {
    let tmp = Temp::new();
    let store = Store::open(&tmp.db())?;
    let mut text = String::new();
    for i in 0..260 {
        text.push_str(&format!("test engine::tests::round72::cases_{i:05} ... ok\n"));
    }
    assert!(text.len() > 12 * 1024 && text.len() < 24 * 1024, "{} bytes", text.len());
    assert_eq!(store.summarize_output("a", &text), text);
    assert!(!tmp.0.join("tool-outputs/a/out-1.log").exists(), "nothing was spilled");
    // One line past the 400-line bound still spills, with the footer naming the copy.
    let over = format!("{text}{}", "tail\n".repeat(141));
    let summary = store.summarize_output("a", &over);
    assert!(summary.contains(r#""spilled":true"#), "{summary}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn r43_outputs_refuse_unsafe_storage_and_links_without_repairs() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    let tmp = Temp::new();
    let store = Store::open(&tmp.db())?;
    let root = tmp.0.join("tool-outputs");
    let dir = root.join("a");
    let file = dir.join("out-1.log");
    let args = r#"{"output_id":"out-1"}"#;
    let text = "line\n".repeat(401);
    assert!(store.summarize_output("a", &text).contains("\"spilled\":true"));
    assert_eq!(file.metadata()?.mode() & 0o7777, 0o600);
    for path in [&root, &dir] {
        assert_eq!(path.metadata()?.mode() & 0o7777, 0o700);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        assert!(store.summarize_output("a", &text).contains("\"spill_unavailable\":true"));
        assert!(store.read_tool_output("a", args).is_err());
        assert_eq!(path.metadata()?.mode() & 0o7777, 0o755);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let other = tmp.0.join("other");
    std::fs::hard_link(&file, &other)?;
    assert!(store.read_tool_output("a", args).is_err());
    std::fs::remove_file(&file)?;
    symlink(&other, &file)?;
    assert!(store.read_tool_output("a", args).is_err());
    Ok(())
}
#[cfg(unix)]
#[test]
fn audit_creates_private_directory_and_refuses_existing_public_one() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let tmp = Temp::new();
    let path = tmp.0.join("execution-audit");
    Store::open(&tmp.db())?.audit(&json!({"stage":"test"}))?;
    assert_eq!(path.metadata()?.mode() & 0o7777, 0o700);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    let store = Store::open(&tmp.db())?;
    assert!(store.audit(&json!({"stage":"test"})).is_err());
    assert_eq!(path.metadata()?.mode() & 0o7777, 0o755);
    Ok(())
}
#[cfg(unix)]
#[test]
fn audit_rechecks_its_directory_and_file_before_every_write() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Temp::new();
    let dir = tmp.0.join("execution-audit");
    let store = Store::open(&tmp.db())?;
    store.audit(&json!({"stage":1}))?;
    let file = std::fs::read_dir(&dir)?.next().unwrap()?.path();
    assert_eq!(std::fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
    store.audit(&json!({"stage":2}))?;
    assert_eq!(std::fs::read_to_string(&file)?.lines().count(), 2);
    // The file opened up: the write is refused and nothing is appended; closed again,
    // the same file continues, as nothing was written through the open descriptor.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))?;
    assert!(store.audit(&json!({"stage":3})).is_err());
    assert_eq!(std::fs::read_to_string(&file)?.lines().count(), 2);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    store.audit(&json!({"stage":4}))?;
    // The directory opened up: refused for the same reason.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
    assert!(store.audit(&json!({"stage":5})).is_err());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    assert_eq!(std::fs::read_to_string(&file)?.lines().count(), 3);
    // Moved away, or replaced under its name: refused as well, rather than appending
    // where nobody would find it or to a file somebody else put there.
    let moved = tmp.0.join("moved.jsonl");
    std::fs::rename(&file, &moved)?;
    assert!(store.audit(&json!({"stage":6})).is_err());
    std::fs::write(&file, b"")?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    assert!(store.audit(&json!({"stage":7})).is_err());
    assert_eq!(std::fs::read_to_string(&file)?, "");
    assert_eq!(std::fs::read_to_string(&moved)?.lines().count(), 3);
    Ok(())
}
impl Temp {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lyon-store-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn db(&self) -> PathBuf {
        self.0.join("store.db")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A writer that dies mid-transaction. The child is this test binary (`test`) run
/// again with `LYON_TEST_CRASHING_WRITER`: in journal `mode` it writes enough to
/// spill its `side` file and aborts. The next Lyon to open the store must come up
/// without the crashed transaction; it is handed back for the mode's own checks.
fn crashed_writer_leaves_no_transaction(
    mode: &str,
    side: &str,
    test: &str,
) -> Result<(Temp, Store)> {
    const ENV: &str = "LYON_TEST_CRASHING_WRITER";
    if let Some(path) = std::env::var_os(ENV) {
        let db = Connection::open_with_flags(
            Path::new(&path),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute_batch(&format!(
            "PRAGMA journal_mode={mode}; PRAGMA cache_size=10; BEGIN IMMEDIATE; CREATE TABLE crashed(x)"
        ))?;
        for _ in 0..200 {
            db.execute("INSERT INTO crashed VALUES(randomblob(10000))", [])?;
        }
        std::process::abort();
    }
    let temp = Temp::new();
    let path = temp.db();
    drop(Store::open(&path)?);
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--quiet"])
        .env(ENV, &path)
        .output()?;
    assert!(!output.status.success(), "the writer crashed");
    let mut left = path.as_os_str().to_owned();
    left.push(side);
    assert!(Path::new(&left).exists(), "the {side} file is left behind");
    let store = Store::open(&path)?;
    let crashed: i64 = store.db.lock().unwrap().query_row(
        "SELECT count(*) FROM sqlite_schema WHERE name = 'crashed'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(crashed, 0, "the crashed transaction is not part of the store");
    Ok((temp, store))
}

#[test]
fn hot_journal_only_retries_recoverable_readonly_errors() {
    use rusqlite::ffi::*;
    for (code, expected) in [
        (SQLITE_READONLY_RECOVERY, true),
        (SQLITE_READONLY_ROLLBACK, true),
        (SQLITE_READONLY, false),
        (SQLITE_READONLY_CANTLOCK, false),
    ] {
        let error = rusqlite::Error::SqliteFailure(Error::new(code), None);
        assert_eq!(hot_journal(&error), expected, "code {code}");
    }
}

/// A rollback-journal writer that dies mid-transaction leaves a hot journal behind;
/// the next Lyon to open the store rolls it back instead of refusing to start.
#[test]
fn a_hot_journal_left_by_a_crashed_writer_is_rolled_back_on_open() -> Result<()> {
    let (temp, _store) = crashed_writer_leaves_no_transaction(
        "DELETE",
        "-journal",
        "store::tests::a_hot_journal_left_by_a_crashed_writer_is_rolled_back_on_open",
    )?;
    let mut journal = temp.db().as_os_str().to_owned();
    journal.push("-journal");
    assert!(!Path::new(&journal).exists(), "and the journal is gone");
    Ok(())
}

/// A write-ahead log writer that dies mid-transaction leaves frames without a
/// commit; the next Lyon to open the store reads the last commit and never sees them.
#[test]
fn a_crashed_wal_writer_leaves_no_trace_of_its_last_transaction() -> Result<()> {
    let (temp, store) = crashed_writer_leaves_no_transaction(
        "WAL",
        "-wal",
        "store::tests::a_crashed_wal_writer_leaves_no_trace_of_its_last_transaction",
    )?;
    let mut journal = temp.db().as_os_str().to_owned();
    journal.push("-journal");
    assert!(!Path::new(&journal).exists(), "a WAL writer leaves no journal");
    let sessions = count(&store, "sessions")?;
    assert_eq!(sessions, 0, "and nothing of its writes survives");
    Ok(())
}

fn count(store: &Store, table: &str) -> Result<i64> {
    Ok(store.db.lock().unwrap().query_row(
        &format!("SELECT count(*) FROM {table}"),
        [],
        |r| r.get(0),
    )?)
}

/// The store opens in write-ahead logging, and a window reading while another holds
/// a write open (its own connection, no timeout) reads the last commit at once; under
/// the rollback journal the same read would be `SQLITE_BUSY`.
#[test]
fn wal_lets_a_reader_past_an_open_write() -> Result<()> {
    let temp = Temp::new();
    let path = temp.db();
    let store = Store::open(&path)?;
    {
        let mut writer = store.db.lock().unwrap();
        let mode: String = writer.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        let sync: i64 = writer.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
        assert_eq!((mode.as_str(), sync), ("wal", 1));
        let tx = writer.transaction_with_behavior(TransactionBehavior::Exclusive)?;
        tx.execute("INSERT INTO sessions VALUES ('open', '', '', 1)", [])?;
        let reader = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        reader.busy_timeout(Duration::ZERO)?;
        let rows: i64 =
            reader.query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))?;
        assert_eq!(rows, 0, "the open write is invisible, the read not blocked");
        tx.rollback()?;
    }
    let other = Store::open(&path)?;
    assert_eq!(count(&other, "sessions")?, 0);
    Ok(())
}

/// A `-wal` or `-shm` that is a link to another file is refused like a linked store.
#[cfg(unix)]
#[test]
fn linked_side_files_are_refused() -> Result<()> {
    let temp = Temp::new();
    let path = temp.db();
    drop(Store::open(&path)?);
    let outside = temp.0.join("outside");
    std::fs::write(&outside, "not the store")?;
    for side in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(side);
        let linked = PathBuf::from(&name);
        std::fs::hard_link(&outside, &linked).unwrap();
        let error = Store::open(&path).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("hard links"), "{side}: {error}");
        std::fs::remove_file(&linked).unwrap();
        std::os::unix::fs::symlink(&outside, &linked).unwrap();
        let error = Store::open(&path).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("non-symlink"), "{side}: {error}");
        std::fs::remove_file(&linked).unwrap();
    }
    drop(Store::open(&path)?);
    Ok(())
}

#[tokio::test]
async fn fork_spills_and_prompt_restart56() -> Result<()> {
    let temp = Temp::new();
    let store = Store::open(&temp.db())?;
    let id = store.create("source").await?;
    store.set_system_prompt(&id, "pinned").await;
    let content = store.summarize_output(&id, &"line56\n".repeat(401));
    store.append(&id, 0, &[json!({"role":"tool","content":content})]).await?;
    store.summarize_output(&id, &"not committed\n".repeat(300));
    let (a,b) = tokio::join!(store.fork(&id,"one"),store.fork(&id,"two"));
    let (a,b) = (a?,b?);
    assert_ne!(a,b);
    store.set_system_prompt(&id,"changed").await;
    std::fs::remove_file(temp.0.join("tool-outputs").join(&id).join("out-1.log"))?;
    assert!(store.fork(&id,"broken").await.is_err());
    drop(store);
    let reopened = Store::open(&temp.db())?;
    assert_eq!(reopened.list().await?.len(),3);
    for fork in [a,b] {
        assert_eq!(reopened.get_system_prompt(&fork).await.as_deref(),Some("pinned"));
        assert!(reopened.read_tool_output(&fork,r#"{"output_id":"out-1","offset_line":250}"#)?.contains("L250: line56"));
        assert!(reopened.read_tool_output(&fork,r#"{"output_id":"out-2"}"#).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn fork_undo_redo_and_intervening_append() -> Result<()> {
    let temp = Temp::new();
    let store = Store::open(&temp.db())?;
    let id = store.create("initial").await?;
    let turn = vec![
        json!({"role":"user","content":"one"}),
        json!({"role":"assistant","content":"answer"}),
        json!({"role":"system","content":"summary"}),
    ];
    store.append(&id, 0, &turn).await?;
    store.rename(&id, "renamed").await?;
    let fork = store.fork(&id, "fork").await?;
    store.append(&fork, 3, &turn).await?;
    store.undo(&fork).await?;
    store.undo(&fork).await?;
    let other = Store::open(&temp.db())?;
    assert!(other.load(&fork).await?.is_empty());
    assert_eq!(other.load(&id).await?, turn);
    assert_eq!(other.list().await?[1].1, "renamed");
    store.redo(&fork).await?;
    assert_eq!(other.load(&fork).await?, turn);
    store.redo(&fork).await?;
    assert_eq!(other.load(&fork).await?.len(), 6);
    let (stale, _) = other.snapshot(&fork).await?;
    store.undo(&fork).await?;
    other.append(&fork, 3, &turn).await?;
    assert!(other.save(&fork, stale, &turn).await.is_err());
    assert!(store.redo(&fork).await.is_err());
    Ok(())
}

#[tokio::test]
async fn memory_is_private_persistent_and_project_scoped() -> Result<()> {
    let temp = Temp::new();
    let store = Store::open(&temp.db())?;
    let other = Store::open(&temp.db())?;
    tokio::try_join!(store.remember("apple"), other.remember("peach"))?;
    let notes = other.recall("").await?;
    assert!(notes.contains("apple") && notes.contains("peach"));
    assert!(
        !store
            .in_directory(&temp.0)?
            .recall("")
            .await?
            .contains("apple")
    );
    store.forget("apple").await?;
    assert!(!other.recall("").await?.contains("apple"));
    let isolated = Store::open(&temp.0.join("other.db"))?;
    assert!(!isolated.recall("").await?.contains("peach"));
    assert!(isolated.forget("peach").await.is_err());
    assert!(store.recall("").await?.contains("peach"));
    let memory = temp.0.join("store.db.lyon-memory.json");
    std::fs::hard_link(&memory, temp.0.join("linked"))?;
    assert!(store.remember("bad").await.is_err());
    std::fs::remove_file(&memory)?;
    std::fs::write(&memory, "{}")?;
    assert!(store.remember("foreign").await.is_err());
    assert_eq!(std::fs::read_to_string(memory)?, "{}");
    Ok(())
}

#[tokio::test]
async fn persists_ordered_turns_and_compaction() -> Result<()> {
    let temp = Temp::new();
    let store = Store::open(&temp.db())?;
    let first = store.create("first").await?;
    let second = store.create("second").await?;
    assert_eq!(
        store.list().await?,
        vec![
            (second.clone(), "second".into()),
            (first.clone(), "first".into())
        ]
    );
    let turn = vec![
        json!({"role":"user","content":"hi"}),
        json!({"role":"assistant","content":"hello"}),
    ];
    store.append(&first, 0, &turn).await?;
    assert_eq!(store.list().await?[0].0, first);
    assert_eq!(Store::open(&temp.db())?.load(&first).await?, turn);
    assert!(store.append(&first, 1, &[]).await.is_err());
    assert_eq!(store.load(&first).await?, turn);
    let summary = vec![json!({"role":"system","content":"summary"})];
    store.append(&first, 2, &summary).await?;
    assert_eq!(store.context(&first).await?, (3, summary));
    assert_eq!(store.load(&first).await?[..2], turn);
    store.append(&first, 3, &turn).await?;
    assert_eq!(store.context(&first).await?.1[1..], turn);
    assert!(store.load("missing").await.is_err());
    assert!(store.append("missing", 0, &turn).await.is_err());
    Ok(())
}

#[tokio::test]
async fn isolates_working_directories_even_for_explicit_ids() -> Result<()> {
    let temp = Temp::new();
    let a = Store::open_in(&temp.db(), "/project/a")?;
    let b = Store::open_in(&temp.db(), "/project/b")?;
    let id = a.create("private").await?;
    assert!(b.list().await?.is_empty());
    assert!(b.load(&id).await.is_err());
    assert!(b.append(&id, 0, &[json!({"role":"user"})]).await.is_err());
    assert!(a.load(&id).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn completion_queue_backpressure56() -> Result<()> {
    let tmp = Temp::new();
    let store = Store::open(&tmp.db())?;
    let id = store.create("queue").await?;
    let (revision, _) = store.snapshot(&id).await?;
    let row = store.start_tool(&revision, &id, "call", "fixture", 0).await?;
    let all = store.completion_slots.clone().acquire_many_owned(MAX_COMPLETIONS as u32).await?;
    assert!(tokio::time::timeout(Duration::from_millis(20),
        store.finish_tool(&revision, row, ToolStatus::Succeeded, 20)).await.is_err());
    assert!(store.completions.lock().unwrap().is_empty());
    drop(all);
    store.finish_tool(&revision, row, ToolStatus::Succeeded, 20).await?;
    assert!(store.finish_tool(&revision, row + 1, ToolStatus::Succeeded, 20).await.is_err());
    let released = tokio::time::timeout(Duration::from_secs(1),
        store.completion_slots.clone().acquire_many_owned(MAX_COMPLETIONS as u32)).await??;
    drop(released);
    assert_eq!(store.completion_slots.available_permits(), MAX_COMPLETIONS);
    Ok(())
}

#[tokio::test]
async fn wal_commit_probe56() -> Result<()> {
    use std::io::Write;
    let tmp = Temp::new();
    let folder = std::env::var_os("LYON_TEST_WAL56").map(PathBuf::from).unwrap_or_else(|| tmp.0.clone());
    let path = folder.join("probe.sqlite");
    assert!(!path.exists());
    let store = Store::open(&path)?;
    let id = store.create("probe").await?;
    let (revision, _) = store.snapshot(&id).await?;
    let width: usize = std::env::var("LYON_TEST_WIDTH").unwrap_or_else(|_| "16".into()).parse()?;
    assert!(matches!(width, 1 | 16));
    for offset in (0..256).step_by(width) {
        let mut rows = Vec::new();
        for i in offset..offset + width {
            rows.push(store.start_tool(&revision, &id, &format!("w{i}"), "fixture", 0).await?);
        }
        let start = std::time::Instant::now();
        let results = futures_util::future::join_all(rows.into_iter().map(|row|
            store.finish_tool(&revision, row, ToolStatus::Succeeded, 42))).await;
        for result in results { result?; }
        println!("ACK56 {} {}", offset + width, start.elapsed().as_nanos());
        std::io::stdout().flush()?;
    }
    Ok(())
}

#[tokio::test]
async fn tool_wal_recovers_once_after_restart_and_never_steals_live_work() -> Result<()> {
    let temp = Temp::new();
    drop(Store::open(&temp.db())?);
    Connection::open(temp.db())?.execute_batch("DROP TABLE tool_wal")?;
    let store = Store::open(&temp.db())?;
    let id = store.create("crash").await?;
    store
        .append(&id, 0, &[json!({"role":"user","content":"earlier"})])
        .await?;
    let (revision, _) = store.snapshot(&id).await?;
    for (call, name, status) in [
        ("1", "write_file", ToolStatus::Succeeded),
        ("2", "shell", ToolStatus::Failed),
        ("timeout", "shell", ToolStatus::Unknown),
        ("blocked", "delegate", ToolStatus::Blocked),
    ] {
        let row = store.start_tool(&revision, &id, call, name, 32).await?;
        store.finish_tool(&revision, row, status, 12).await?;
    }
    store
        .start_tool(&revision, &id, "3", "edit_file", 20)
        .await?;
    let other = Store::open(&temp.db())?;
    assert_eq!(other.load(&id).await?.len(), 1);
    assert!(other.append(&id, 1, &[]).await.is_err());
    assert!(other.undo(&id).await.is_err());
    drop((other, revision, store));
    let reopened = Store::open(&temp.db())?;
    let (revision, history) = reopened.snapshot(&id).await?;
    assert_eq!(history.len(), 2);
    let note = history[1]["content"].as_str().unwrap();
    for part in [
        "write_file: ok",
        "shell: error",
        "shell: unknown (args=32B result=12B)",
        "delegate: blocked",
        "edit_file: running",
    ] {
        assert!(note.contains(part));
    }
    assert_eq!(reopened.load(&id).await?, history);
    assert!(!pending(&reopened.db.lock().unwrap(), &id)?);
    let row = reopened.start_tool(&revision, &id, "1", "shell", 9).await?;
    reopened.finish_tool(&revision, row, ToolStatus::Unknown, 20).await?;
    reopened
        .save(
            &id,
            revision,
            &[json!({"role":"assistant","content":"done"})],
        )
        .await?;
    assert_eq!(Store::open(&temp.db())?.load(&id).await?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn independent_connections_cannot_commit_conflicting_turns() -> Result<()> {
    let temp = Temp::new();
    let a = Store::open(&temp.db())?;
    let b = Store::open(&temp.db())?;
    let id = a.create("race").await?;
    let one = vec![json!({"content":"one"}), json!({"content":"one reply"})];
    let two = vec![json!({"content":"two"}), json!({"content":"two reply"})];
    let (x, y) = tokio::join!(a.append(&id, 0, &one), b.append(&id, 0, &two));
    assert_ne!(x.is_ok(), y.is_ok());
    assert_eq!(a.load(&id).await?, if x.is_ok() { one } else { two });
    Ok(())
}

#[tokio::test]
async fn imports_are_serialized_and_never_cross_directory_boundaries() -> Result<()> {
    let temp = Temp::new();
    let a = Store::open_in(&temp.db(), "/project/a")?;
    let b = Store::open_in(&temp.db(), "/project/a")?;
    let batch = || {
        vec![ImportedSession {
            id: "legacy".into(),
            title: "imported".into(),
            messages: vec![json!({"role":"user","content":"hello"})],
        }]
    };
    let (x, y) = tokio::join!(a.import_sessions(batch()), b.import_sessions(batch()));
    assert_eq!(x? + y?, 1);
    let other = Store::open_in(&temp.db(), "/project/b")?;
    assert!(other.import_sessions(batch()).await.is_err());
    assert!(other.list().await?.is_empty());
    assert_eq!(a.load("legacy").await?, batch().remove(0).messages);
    Ok(())
}

#[test]
fn refuses_foreign_and_empty_existing_databases_without_writes() -> Result<()> {
    let temp = Temp::new();
    let db = Connection::open(temp.db())?;
    db.execute_batch(
        "CREATE TABLE session_v2 (id TEXT); INSERT INTO session_v2 VALUES ('legacy');",
    )?;
    drop(db);
    let before = std::fs::read(temp.db())?;
    assert!(Store::open(&temp.db()).is_err());
    assert_eq!(std::fs::read(temp.db())?, before);
    let empty = temp.0.join("empty.db");
    std::fs::write(&empty, [])?;
    assert!(Store::open(&empty).is_err());
    assert_eq!(std::fs::metadata(empty)?.len(), 0);
    Ok(())
}

#[test]
fn concurrent_first_open_publishes_only_complete_stores() -> Result<()> {
    let temp = Temp::new();
    let barrier = Arc::new(std::sync::Barrier::new(12));
    let threads = (0..12)
        .map(|_| {
            let barrier = barrier.clone();
            let path = temp.db();
            std::thread::spawn(move || {
                barrier.wait();
                Store::open(&path)
            })
        })
        .collect::<Vec<_>>();
    for thread in threads {
        thread.join().unwrap()?;
    }
    assert_eq!(std::fs::read_dir(&temp.0)?.count(), 1);
    Ok(())
}

#[test]
fn rejects_spoofed_tables_and_triggers_without_writes() -> Result<()> {
    let temp = Temp::new();
    drop(Store::open(&temp.db())?);
    let db = Connection::open(temp.db())?;
    db.execute_batch("DROP TABLE messages; CREATE VIEW messages AS SELECT id AS session_id, 0 AS seq, title AS data FROM sessions;")?;
    drop(db);
    let before = std::fs::read(temp.db())?;
    assert!(Store::open(&temp.db()).is_err());
    assert_eq!(std::fs::read(temp.db())?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn private_permissions_and_link_rejection() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = Temp::new();
    drop(Store::open(&temp.db())?);
    assert_eq!(
        std::fs::metadata(temp.db())?.permissions().mode() & 0o777,
        0o600
    );
    let link = temp.0.join("link.db");
    symlink(temp.db(), &link)?;
    assert!(Store::open(&link).is_err());
    let hard = temp.0.join("hard.db");
    std::fs::hard_link(temp.db(), &hard)?;
    assert!(Store::open(&hard).is_err());
    Ok(())
}

#[tokio::test]
async fn concurrent_pins_from_independent_stores_preserve_all_sessions() -> Result<()> {
    let temp = Temp::new();
    let store = Store::open(&temp.db())?;
    let mut writers = Vec::new();
    let mut expected = BTreeSet::new();
    for i in 0..8 {
        let id = store.create(&format!("session {i}")).await?;
        expected.insert(id.clone());
        writers.push((Store::open(&temp.db())?, id));
    }

    let barrier = std::sync::Barrier::new(writers.len());
    std::thread::scope(|scope| {
        for (writer, id) in writers {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                writer.set_pinned(&id, true).unwrap();
            });
        }
    });
    assert_eq!(store.pinned()?, expected);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn pins_are_private_atomic_and_order_the_listing_first() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = Temp::new();
    let store = Store::open(&temp.db())?;
    let other = Store::open(&temp.db())?;
    let first = store.create("first").await?;
    let second = store.create("second").await?;
    let third = store.create("third").await?;
    assert_eq!(store.directory(), temp.0.canonicalize()?);
    assert!(store.pinned()?.is_empty(), "no file yet means no pins");
    assert_eq!(
        other.list().await?,
        [
            (third.clone(), "third".into()),
            (second.clone(), "second".into()),
            (first.clone(), "first".into()),
        ],
        "recency order without pins"
    );

    // Pinning rewrites the file privately and moves the session to the front; the
    // recency order stays within each group.
    store.set_pinned(&first, true)?;
    let file = temp.0.join("pinned.json");
    assert_eq!(std::fs::read_to_string(&file)?, format!("[\"{first}\"]"));
    assert_eq!(
        std::fs::metadata(&file)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(other.pinned()?, BTreeSet::from([first.clone()]));
    assert_eq!(
        other.list().await?,
        [
            (first.clone(), "first".into()),
            (third.clone(), "third".into()),
            (second.clone(), "second".into()),
        ]
    );
    store.set_pinned(&second, true)?;
    assert_eq!(
        store.list().await?,
        [
            (second.clone(), "second".into()),
            (first.clone(), "first".into()),
            (third.clone(), "third".into()),
        ],
        "the newer pin comes first"
    );
    let before = std::fs::read(&file)?;
    store.set_pinned(&second, true)?;
    assert_eq!(
        std::fs::read(&file)?,
        before,
        "pinning twice writes nothing"
    );
    store.set_pinned(&first, false)?;
    assert_eq!(
        other.list().await?,
        [
            (second.clone(), "second".into()),
            (third.clone(), "third".into()),
            (first.clone(), "first".into()),
        ]
    );
    assert_eq!(
        store.in_directory(&temp.0)?.pinned()?,
        BTreeSet::from([second.clone()])
    );
    let mut entries = std::fs::read_dir(&temp.0)?
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    entries.sort();
    assert_eq!(
        entries,
        ["pinned.json", "store.db", "store.db-shm", "store.db-wal"],
        "no temporary file is left behind: the store's log and index are the only extras"
    );

    // A link planted under the name is not followed, and the next write replaces it.
    std::fs::remove_file(&file)?;
    let target = temp.0.join("elsewhere.json");
    std::fs::write(&target, format!("[\"{third}\"]"))?;
    symlink(&target, &file)?;
    assert!(store.pinned()?.is_empty(), "a link is no pin file");
    assert_eq!(
        store.list().await?[0].0,
        third,
        "the link leaves the recency order"
    );
    store.set_pinned(&third, true)?;
    assert!(
        std::fs::symlink_metadata(&file)?.is_file(),
        "the link was replaced"
    );
    assert_eq!(std::fs::read_to_string(&target)?, format!("[\"{third}\"]"));
    assert_eq!(
        std::fs::read_to_string(&file)?,
        format!("[\"{third}\"]"),
        "the pins behind the link were not adopted"
    );
    store.set_pinned(&second, true)?;
    let mut sorted = [second.as_str(), third.as_str()];
    sorted.sort_unstable();
    assert_eq!(
        std::fs::read_to_string(&file)?,
        format!("[\"{}\",\"{}\"]", sorted[0], sorted[1]),
        "ids are stored sorted"
    );

    // Everything but an array of strings reads as no pins, including duplicates that
    // collapse, an oversized file and a directory; unpinning an unknown id writes nothing.
    std::fs::write(&file, "[\"a\", \"a\", \"b\"]")?;
    assert_eq!(
        store.pinned()?,
        BTreeSet::from(["a".to_owned(), "b".to_owned()])
    );
    for malformed in ["{}", "[1]", "[\"a\",", "not json", "["] {
        std::fs::write(&file, malformed)?;
        assert!(store.pinned()?.is_empty(), "{malformed:?}");
        assert_eq!(
            store.list().await?.len(),
            3,
            "{malformed:?} never fails a listing"
        );
    }
    std::fs::write(&file, " ".repeat(64 * 1024 + 1))?;
    assert!(store.pinned()?.is_empty());
    std::fs::remove_file(&file)?;
    std::fs::create_dir(&file)?;
    assert!(store.pinned()?.is_empty());
    std::fs::remove_dir(&file)?;
    store.set_pinned("missing", false)?;
    assert!(!file.exists());
    Ok(())
}

#[tokio::test]
async fn system_prompt_cache_is_private_atomic_and_never_follows_links() -> Result<()> {
    let temp = Temp::new();
    let store = Store::open(&temp.db())?;
    assert_eq!(store.get_system_prompt("missing").await, None);
    store.set_system_prompt("abc", "first prompt").await;
    assert_eq!(
        store.get_system_prompt("abc").await.as_deref(),
        Some("first prompt")
    );
    store.set_system_prompt("../escape", "not allowed").await;
    assert_eq!(store.get_system_prompt("../escape").await, None);
    assert!(!temp.0.join("escape.txt").exists());

    let root = temp.0.join("prompt_cache");
    let file = root.join("abc.txt");
    // The replacement publishes a new file instead of rewriting the old one in place:
    // a link taken to the old content keeps it.
    let old = temp.0.join("old-prompt");
    std::fs::hard_link(&file, &old)?;
    store.set_system_prompt("abc", "second prompt").await;
    assert_eq!(
        store.get_system_prompt("abc").await.as_deref(),
        Some("second prompt")
    );
    assert_eq!(std::fs::read_to_string(&file)?, "second prompt");
    assert_eq!(
        std::fs::read_to_string(&old)?,
        "first prompt",
        "the old file was replaced, not overwritten in place"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file)?.permissions().mode() & 0o777,
            0o600,
            "the cache file is private to its owner"
        );
        assert_eq!(
            std::fs::metadata(&root)?.permissions().mode() & 0o777,
            0o700,
            "the cache directory is private to its owner"
        );

        // A symlink left in the cache is replaced, never written through; a read does
        // not follow it either.
        let victim = temp.0.join("victim");
        std::fs::write(&victim, "do not touch")?;
        let linked = root.join("linked.txt");
        std::os::unix::fs::symlink(&victim, &linked)?;
        assert_eq!(store.get_system_prompt("linked").await, None);
        store.set_system_prompt("linked", "safe").await;
        assert_eq!(std::fs::read_to_string(&victim)?, "do not touch");
        assert_eq!(std::fs::read_to_string(&linked)?, "safe");
        assert_eq!(
            std::fs::metadata(&linked)?.permissions().mode() & 0o777,
            0o600
        );

        // A cache directory and file left readable by an older version are tightened
        // by the next write.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755))?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))?;
        assert_eq!(
            store.get_system_prompt("abc").await.as_deref(),
            Some("second prompt")
        );
        store.set_system_prompt("abc", "third prompt").await;
        assert_eq!(
            std::fs::metadata(&root)?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&file)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            store.get_system_prompt("abc").await.as_deref(),
            Some("third prompt")
        );
    }
    Ok(())
}

#[tokio::test]
async fn latest_ignores_pin_order_and_returns_most_recently_updated() -> Result<()> {
    let dir = Temp::new();
    let store = Store::open_in(&dir.db(), "work")?;
    assert_eq!(store.latest().await?, None);

    let a = store.create("old pinned").await?;
    store.set_pinned(&a, true)?;
    let b = store.create("recent unpinned").await?;

    // `list()` keeps pinned sessions at the top for display.
    let listed = store.list().await?;
    assert_eq!(listed[0].0, a);
    assert_eq!(listed[1].0, b);

    // `latest()` always returns the most recently updated session regardless of pins.
    assert_eq!(store.latest().await?, Some(b.clone()));

    // Updating session A makes A the latest again.
    let (rev, _) = store.snapshot(&a).await?;
    store
        .append(
            &a,
            rev.count,
            &[serde_json::json!({"role":"user","content":"ping"})],
        )
        .await?;
    assert_eq!(store.latest().await?, Some(a));
    Ok(())
}
