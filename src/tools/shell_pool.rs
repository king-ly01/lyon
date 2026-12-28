//! One idle worker per workspace. Taking ownership across await makes cancellation
//! discard the process group, without replaying a possibly executed command.
use super::*;
use std::{
    ffi::OsString,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    sync::Mutex,
};
use tokio::{io::AsyncWriteExt, process::Child};

pub(super) type Pool = Arc<Mutex<Option<Worker>>>;

#[derive(Debug)]
pub(super) struct Worker {
    _group: platform::Group,
    child: Child,
    env: Vec<(OsString, Option<OsString>)>,
    cwd: PathBuf,
    identity: (u64, u64),
}

// Background jobs, PID-sensitive scripts, multiline input and detached GUIs need
// the original process lifetime. Never reuse across a network-policy change.
pub(super) fn eligible(script: &str) -> bool {
    matches!(SandboxPolicy::network_policy(), "default" | "allow")
        && !script.contains(['\0', '\n', '`'])
        && !script.contains("$$")
        && !script.match_indices('&').any(|(i, _)| !script[..i].ends_with('>'))
        && !script.contains("coproc")
        && !script.contains("$(")
        && !script.contains("/dev/fd")
        && !script.contains("/proc/")
        && !script.contains("$BASHPID")
        && !script.contains("$PPID")
        && !script.contains("$0")
        && !script.contains("<(")
        && !script.contains(">(")
        && script.len() < 65536
}

// Only literal, stateless builtins can run in the parent. In particular printf
// -v, redirections, expansions and shell assignments must never persist.
fn literal(script: &str) -> bool {
    matches!(
        script.split_ascii_whitespace().next(),
        Some("printf" | "echo" | "pwd" | "true" | "false" | ":")
    ) && script
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" ._/:".contains(&b))
}

fn quote(path: &Path) -> crate::Result<String> {
    let path = path.to_str().ok_or("temporary path is not UTF-8")?;
    if path.contains('\n') {
        return Err("temporary path contains a newline".into());
    }
    Ok(format!("'{}'", path.replace('\'', "'\\''")))
}

// Each non-literal command writes into private FIFOs drained per command. A
// descendant holding a FIFO open cannot write into later commands, and output
// is never spilled unboundedly to disk.
struct FifoGuard {
    stdout: PathBuf,
    stderr: PathBuf,
    _stdout_writer: File,
    _stderr_writer: File,
}

impl Drop for FifoGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.stdout);
        let _ = std::fs::remove_file(&self.stderr);
    }
}

fn make_fifo(path: &Path) -> crate::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(path);
        return Err(error.into());
    }
    Ok(())
}

fn create_in_dir(
    dir: &Path,
    nonce: u128,
) -> crate::Result<(
    FifoGuard,
    String,
    String,
    tokio::net::unix::pipe::Receiver,
    tokio::net::unix::pipe::Receiver,
)> {
    let base = format!("lyon-pool-{}-{nonce:032x}", std::process::id());
    let stdout = dir.join(format!("{base}.out"));
    let stderr = dir.join(format!("{base}.err"));
    let (out, err) = (quote(&stdout)?, quote(&stderr)?);
    make_fifo(&stdout)?;
    if let Err(error) = make_fifo(&stderr) {
        let _ = std::fs::remove_file(&stdout);
        return Err(error);
    }
    let opened = (|| -> crate::Result<_> {
        let stdout_rx = tokio::net::unix::pipe::OpenOptions::new().open_receiver(&stdout)?;
        let stdout_writer = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&stdout)?;
        let stderr_rx = tokio::net::unix::pipe::OpenOptions::new().open_receiver(&stderr)?;
        let stderr_writer = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&stderr)?;
        Ok((stdout_writer, stderr_writer, stdout_rx, stderr_rx))
    })();
    match opened {
        Ok((stdout_writer, stderr_writer, stdout_rx, stderr_rx)) => Ok((
            FifoGuard {
                stdout,
                stderr,
                _stdout_writer: stdout_writer,
                _stderr_writer: stderr_writer,
            },
            out,
            err,
            stdout_rx,
            stderr_rx,
        )),
        Err(error) => {
            let _ = std::fs::remove_file(&stdout);
            let _ = std::fs::remove_file(&stderr);
            Err(error)
        }
    }
}

fn temp_candidates(tools: &Tools, env: &[(OsString, Option<OsString>)]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for name in ["TMPDIR", "TMP", "TEMP"] {
        if let Some((_, Some(value))) = env
            .iter()
            .find(|(key, _)| key.as_os_str() == std::ffi::OsStr::new(name))
            && !value.is_empty()
        {
            dirs.push(PathBuf::from(value));
        }
    }
    if let Some(dir) = tools.session_tmp() {
        dirs.push(dir);
    }
    dirs.push(PathBuf::from("/tmp"));
    let mut unique = Vec::new();
    for dir in dirs {
        if !unique.contains(&dir) {
            unique.push(dir);
        }
    }
    unique
}

fn session_temp(tools: &Tools) -> Option<PathBuf> {
    tools
        .session_tmp
        .get_or_init(|| {
            SessionTmp::create(&tools.root_path, &tools.session)
                .or_else(|_| {
                    let unique = format!("p{}-{}", std::process::id(), platform::serial());
                    SessionTmp::create(&tools.root_path, &unique)
                })
                .ok()
        })
        .as_ref()
        .map(SessionTmp::dir)
}

fn create_fifos(
    tools: &Tools,
    env: &[(OsString, Option<OsString>)],
    nonce: u128,
) -> crate::Result<(
    FifoGuard,
    String,
    String,
    tokio::net::unix::pipe::Receiver,
    tokio::net::unix::pipe::Receiver,
)> {
    let mut last: Option<Box<dyn std::error::Error + Send + Sync>> = None;
    let mut tried = Vec::new();
    for dir in temp_candidates(tools, env) {
        let dir = if dir.is_absolute() { dir } else { tools.root_path.join(dir) };
        if tried.contains(&dir) {
            continue;
        }
        tried.push(dir.clone());
        match create_in_dir(&dir, nonce) {
            Ok(opened) => return Ok(opened),
            Err(error) => last = Some(error),
        }
    }
    if let Some(dir) = session_temp(tools)
        && !tried.contains(&dir)
    {
        match create_in_dir(&dir, nonce) {
            Ok(opened) => return Ok(opened),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| "no usable temporary directory for shell pool".into()))
}

pub(super) async fn run(tools: &Tools, script: &str, limit: usize) -> crate::Result<(PipeCapture, PipeCapture, i32)> {
    // The pool's worker outlives the command; only the session's own shell may use it.
    debug_assert!(!tools.linked_agent, "a delegated shell must run cold");
    // Build through the same environment, umask and cwd policy as cold dispatch.
    const WORKER: &str = "while IFS= read -r REPLY; do eval \"$REPLY\"; done";
    let mut cmd = tools.shell_command(WORKER)?;
    let env = cmd
        .as_std()
        .get_envs()
        .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
        .collect::<Vec<_>>();
    let cwd = tools.root_path.clone();
    let mut nonce = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let nonce = u128::from_le_bytes(nonce);
    let marker = format!("LYON{nonce:032x}:");
    let (line, files) = if literal(script) {
        let body = script.to_owned();
        (format!("{body}; printf '\\036{marker}%03d' $?; printf '\\036{marker}000' >&2\n"), None)
    } else {
        let (guard, out, err, stdout_rx, stderr_rx) = create_fifos(tools, &env, nonce)?;
        let script = script.replace('\'', "'\\''");
        let body = format!("(unset REPLY; eval '{script}') </dev/null >{out} 2>{err}");
        let line = format!(
            "{body}; __lyon_status=$?; printf '\\036{marker}%03d' \"$__lyon_status\" >{out}; printf '\\036{marker}000' >{err}; unset __lyon_status\n"
        );
        (line, Some((guard, stdout_rx, stderr_rx)))
    };
    let mut worker = tools.pool.lock().unwrap().take();
    let meta = cwd.metadata()?;
    let identity = (meta.dev(), meta.ino());
    if let Some(w) = &mut worker
        && (w.identity != identity || w.env != env || w.cwd != cwd || w.child.try_wait()?.is_some())
    {
        worker = None;
    }
    let mut worker = match worker {
        Some(w) => w,
        None => {
            use std::process::Stdio;
            platform::own_group(&mut cmd);
            let child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            Worker {
                _group: platform::Group::of(&child).ok_or("missing worker PID")?,
                child,
                env,
                cwd,
                identity,
            }
        }
    };
    let child = &mut worker.child;
    let (mut out, mut err) = (Frame::new(&marker), Frame::new(&marker));
    child.stdin.as_mut().unwrap().write_all(line.as_bytes()).await?;
    let (stdout, stderr) = match files {
        Some((_guard, stdout_rx, stderr_rx)) => tokio::try_join!(
            drain_bounded_read(limit, stdout_rx, Some(&mut out)),
            drain_bounded_read(limit, stderr_rx, Some(&mut err)),
        )?,
        None => tokio::try_join!(
            drain_bounded_read(limit, child.stdout.as_mut().unwrap(), Some(&mut out)),
            drain_bounded_read(limit, child.stderr.as_mut().unwrap(), Some(&mut err)),
        )?,
    };
    if out.code == 0 {
        *tools.pool.lock().unwrap() = Some(worker);
    }
    Ok((stdout, stderr, out.code))
}

pub(super) struct Frame<'a> {
    marker: &'a [u8],
    partial: Vec<u8>,
    code: i32,
}

impl<'a> Frame<'a> {
    fn new(marker: &'a str) -> Self {
        Self {
            marker: marker.as_bytes(),
            partial: Vec::new(),
            code: -1,
        }
    }

    // Preserve binary output, including incomplete marker prefixes at read boundaries.
    pub(super) async fn read(
        &mut self,
        reader: &mut (impl tokio::io::AsyncRead + Unpin),
        buf: &mut [u8],
    ) -> crate::Result<usize> {
        while self.code < 0 {
            let saved = self.partial.len();
            buf[..saved].copy_from_slice(&self.partial);
            self.partial.clear();
            let n = reader.read(&mut buf[saved..]).await?;
            if n == 0 {
                return Err("shell worker closed mid-command".into());
            }
            let end = saved + n;
            let mut scan = 0;
            loop {
                let Some(offset) = buf[scan..end].iter().position(|&b| b == 30) else {
                    return Ok(end);
                };
                let i = scan + offset;
                let suffix = &buf[i + 1..end];
                let matched = suffix.len().min(self.marker.len());
                if suffix[..matched] == self.marker[..matched] {
                    if suffix.len() >= self.marker.len() + 3 {
                        let digits = &suffix[self.marker.len()..self.marker.len() + 3];
                        self.code = std::str::from_utf8(digits)?.parse::<u8>()?.into();
                        return Ok(i);
                    }
                    self.partial.extend_from_slice(&buf[i..end]);
                    if i > 0 {
                        return Ok(i);
                    }
                    break;
                }
                scan = i + 1;
            }
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn split_frame_and_duplicate_prefix() -> crate::Result<()> {
        let mut frame = Frame::new("LYON:");
        let mut input = &b"\x1eLY\x1eLYON:123"[..];
        let mut output = Vec::new();
        let mut buf = [0; 10];
        loop {
            let n = frame.read(&mut input, &mut buf).await?;
            if n == 0 {
                break;
            }
            output.extend_from_slice(&buf[..n]);
        }
        assert_eq!(output, b"\x1eLY");
        assert_eq!(frame.code, 123);
        Ok(())
    }

    #[tokio::test]
    async fn frame_matches_valid_marker_before_trailing_record_separator() -> crate::Result<()> {
        let mut frame = Frame::new("LYON:");
        let mut input = &b"ok\x1eLYON:042\x1e"[..];
        let mut output = Vec::new();
        let mut buf = [0; 16];
        loop {
            let n = frame.read(&mut input, &mut buf).await?;
            if n == 0 {
                break;
            }
            output.extend_from_slice(&buf[..n]);
        }
        assert_eq!(output, b"ok");
        assert_eq!(frame.code, 42);
        Ok(())
    }

    #[tokio::test]
    async fn frame_keeps_fixed_code_and_discards_trailing_bytes() -> crate::Result<()> {
        let mut frame = Frame::new("LYON:");
        let mut input = &b"ok\x1eLYON:042tail"[..];
        let mut output = Vec::new();
        let mut buf = [0; 16];
        loop {
            let n = frame.read(&mut input, &mut buf).await?;
            if n == 0 {
                break;
            }
            output.extend_from_slice(&buf[..n]);
        }
        assert_eq!(output, b"ok");
        assert_eq!(frame.code, 42);
        Ok(())
    }

    fn scratch(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "lyon-shell-pool-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct TempEnv(Option<std::ffi::OsString>);
    impl TempEnv {
        fn set(value: &Path) -> Self {
            let old = std::env::var_os("TMPDIR");
            unsafe { std::env::set_var("TMPDIR", value) };
            Self(old)
        }
    }
    impl Drop for TempEnv {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => unsafe { std::env::set_var("TMPDIR", value) },
                None => unsafe { std::env::remove_var("TMPDIR") },
            }
        }
    }

    #[tokio::test]
    async fn pooled_shell_descendant_output_stays_out_of_next_command() -> crate::Result<()> {
        let root = scratch("descendant");
        std::fs::create_dir(&root)?;
        let _cleanup = Cleanup(root.clone());
        let tools = Tools::new(&root, true, true)?.with_sandbox(SandboxPolicy::Off);
        let call = |s| tools.run_shell(s, Duration::from_secs(3));
        call("setsid -f sh -c 'sleep 0.1; printf ran > descendant-ran; printf LEAKOUT; printf LEAKERR >&2'").await?;
        let first = tools.pool.lock().unwrap().as_ref().unwrap().child.id();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !root.join("descendant-ran").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("descendant did not run");
        assert_eq!(std::fs::read_to_string(root.join("descendant-ran"))?, "ran");
        let reply: Value =
            serde_json::from_str(&call("printf SECOND; printf ERR >&2").await?)?;
        assert_eq!(reply["stdout"], "SECOND");
        assert_eq!(reply["stderr"], "ERR");
        assert_eq!(tools.pool.lock().unwrap().as_ref().unwrap().child.id(), first);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pooled_temp_entries_are_owner_only() -> crate::Result<()> {
        if crate::run_env_fixture_in_child() { return Ok(()); }
        let base = scratch("mode");
        std::fs::create_dir(&base)?;
        let _cleanup = Cleanup(base.clone());
        let tmp = base.join("tmp");
        let root = base.join("workspace");
        std::fs::create_dir(&tmp)?;
        std::fs::create_dir(&root)?;
        let _env = TempEnv::set(&tmp);
        let tools = Tools::new(&root, true, true)?.with_sandbox(SandboxPolicy::Off);
        let task = tokio::spawn({
            let tools = tools.clone();
            async move { tools.run_shell("sleep 0.3", Duration::from_secs(3)).await }
        });
        let entries = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let entries: Vec<_> = std::fs::read_dir(&tmp)?
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .collect();
                if !entries.is_empty() {
                    return Ok::<_, std::io::Error>(entries);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("temp entries never appeared")?;
        use std::os::unix::fs::PermissionsExt;
        for path in entries {
            let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
        let reply: Value = serde_json::from_str(&task.await.expect("task panicked")?)?;
        assert_eq!(reply["status"], 0);
        assert!(std::fs::read_dir(&tmp)?.next().is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pooled_nonliteral_skips_unquotable_tmpdir_and_runs_once() -> crate::Result<()> {
        if crate::run_env_fixture_in_child() { return Ok(()); }
        use std::os::unix::ffi::OsStringExt;
        let base = scratch("unquotable");
        std::fs::create_dir(&base)?;
        let _cleanup = Cleanup(base.clone());
        let newline = base.join("bad\nname");
        let non_utf8 = base.join(std::ffi::OsString::from_vec(b"bad\xff".to_vec()));
        for (index, bad) in [newline, non_utf8].into_iter().enumerate() {
            std::fs::create_dir(&bad)?;
            let root = base.join(format!("workspace-{index}"));
            std::fs::create_dir(&root)?;
            let _env = TempEnv::set(&bad);
            let tools = Tools::new(&root, true, true)?.with_sandbox(SandboxPolicy::Off);
            let reply: Value = serde_json::from_str(
                &tools
                    .run_shell("printf x; printf x >> once.txt", Duration::from_secs(3))
                    .await?,
            )?;
            assert_eq!(reply["status"], 0);
            assert_eq!(reply["stdout"], "x");
            assert_eq!(std::fs::read_to_string(root.join("once.txt"))?, "x");
            assert!(std::fs::read_dir(&bad)?.next().is_none());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pooled_shell_output_stays_bounded() -> crate::Result<()> {
        let root = scratch("bounded");
        std::fs::create_dir(&root)?;
        let _cleanup = Cleanup(root.clone());
        let tools = Tools::new(&root, true, true)?.with_sandbox(SandboxPolicy::Off);
        let reply: Value = serde_json::from_str(
            &tools
                .run_shell("head -c 200000 /dev/zero", Duration::from_secs(3))
                .await?,
        )?;
        assert_eq!(reply["status"], 0);
        let stdout = reply["stdout"].as_str().unwrap();
        assert!(stdout.len() <= OUTPUT_LIMIT + 256, "{}", stdout.len());
        assert!(stdout.contains("output truncated:"), "{}", stdout.len());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pooled_temp_falls_back_when_tmpdir_is_broken() -> crate::Result<()> {
        if crate::run_env_fixture_in_child() { return Ok(()); }
        let base = scratch("broken");
        std::fs::create_dir(&base)?;
        let _cleanup = Cleanup(base.clone());
        let root = base.join("workspace");
        std::fs::create_dir(&root)?;
        let _env = TempEnv::set(&base.join("missing"));
        let tools = Tools::new(&root, true, true)?.with_sandbox(SandboxPolicy::Off);
        let reply: Value = serde_json::from_str(
            &tools.run_shell("printf '%s' ok", Duration::from_secs(3)).await?,
        )?;
        assert_eq!(reply["status"], 0);
        assert_eq!(reply["stdout"], "ok");
        Ok(())
    }

    #[tokio::test]
    async fn shell_pool_isolation_and_recovery() -> crate::Result<()> {
        let tools = Tools::new(Path::new("."), true, true)?.with_sandbox(SandboxPolicy::Off);
        let call = |s| tools.run_shell(s, Duration::from_secs(3));
        call("cd /; export LEAK=value; umask 077").await?;
        let pid = || tools.pool.lock().unwrap().as_ref().unwrap().child.id();
        let first = pid();
        let reply: Value = serde_json::from_str(&call("printf '%s' \"$LEAK$PWD\"; printf 'err' >&2").await?)?;
        assert_eq!(reply["stdout"], tools.root_path.to_str().unwrap());
        assert_eq!(reply["stderr"], "err");
        assert_eq!(pid(), first);
        assert!(tools.run_shell("sleep 3", Duration::from_millis(30)).await.is_err());
        assert!(call("printf fresh").await?.contains("fresh"));
        assert_ne!(pid(), first);
        let reply: Value = serde_json::from_str(&call("printf '\\036LYON'; exit 19").await?)?;
        assert_eq!(reply["stdout"], "\x1eLYON");
        assert_eq!(reply["status"], 19);
        assert!(tools.pool.lock().unwrap().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_bench() -> crate::Result<()> {
        if std::env::var_os("LYON_RUN_BENCH").is_none() {
            return Ok(());
        }
        let tools = Tools::new(Path::new("."), true, true)?.with_sandbox(SandboxPolicy::Off);
        let mut cold_ns = 0;
        for cold in [true, false] {
            let mut times = Vec::new();
            for _ in 0..201 {
                let start = std::time::Instant::now();
                let result = if cold {
                    tools
                        .run_cold_shell("printf ok", Duration::from_secs(5), OUTPUT_LIMIT)
                        .await?
                } else {
                    tools.run_shell("printf ok", Duration::from_secs(5)).await?
                };
                times.push(start.elapsed().as_nanos());
                assert!(result.contains("\"stdout\":\"ok\""));
            }
            times.sort_unstable();
            println!("shell {} {} ns", if cold { "cold" } else { "pool" }, times[100]);
            if cold {
                cold_ns = times[100];
            } else {
                println!("dispatch median speedup: {:.2}x", cold_ns as f64 / times[100] as f64);
            }
        }
        Ok(())
    }
}
