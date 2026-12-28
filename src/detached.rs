use crate::{Args, Result, platform};
use clap::CommandFactory;
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::fs::{File, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const MAX_LINE: usize = 8 << 20;
const LOCK_FD: &str = "LYON_DETACHED_LOCK_FD";
const RUN_ID: &str = "LYON_DETACHED_RUN_ID";

fn runs(path: &Path, create: bool) -> Result<platform::Dir> {
    let parent = if create {
        platform::create_absolute_dir(path)?
    } else {
        platform::open_absolute_dir(path)?
    };
    private_dir(&parent, "runs", create)
}

use platform::strict_private_dir as private_dir;

pub fn check_policy(args: &Args) -> Result<()> {
    if args.dangerously_skip_permissions || args.execution == crate::Execution::AcceptEdits {
        return Err("detached runs cannot bypass local approval or auto-accept edits".into());
    }
    if args.sandbox == Some(crate::sandbox::SandboxPolicy::Off) {
        return Err("detached runs require a sandbox; unsandboxed execution needs local approval".into());
    }
    Ok(())
}

pub fn launch(args: &Args) -> Result<()> {
    if args.cluster.is_some() {
        return Err("--detach requires a single prompt without a subcommand".into());
    }
    let mut argv = std::env::args_os().skip(1);
    if argv.next().as_deref() != Some(OsStr::new("--detach")) {
        return Err("place --detach first: lyon --detach -p <prompt>".into());
    }
    let prompt = args
        .prompt
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .ok_or("empty prompt")?;
    let user: Vec<OsString> = argv.collect();
    let id = start(
        prompt,
        &worker_args(&user),
        &std::env::current_exe()?,
        &runs(&platform::data_root()?, true)?,
    )?;
    let mut out = io::stdout().lock();
    writeln!(out, "{}", serde_json::json!({"run_id": id, "status": "started"}))
        .map_err(|error| format!("run {id} started, but its id could not be printed: {error}"))?;
    Ok(())
}

fn start(prompt: &str, argv: &[OsString], program: &Path, dir: &platform::Dir) -> Result<String> {
    let id = random_id()?;
    let mut created = Created { dir, names: Vec::new() };
    let mut lock = created.create(format!("{id}.lock"))?;
    // With stdio closed the lock lands on a number the child's own stdio takes over.
    if lock.as_raw_fd() <= 2 {
        lock = File::from(rustix::io::fcntl_dupfd_cloexec(&lock, 3)?);
    }
    lock.try_lock()?;
    let events = created.create(format!("{id}.jsonl"))?;
    let errors = created.create(format!("{id}.stderr"))?;
    let fd = lock.as_raw_fd();
    let mut cmd = Command::new(program);
    cmd.args(argv).env(LOCK_FD, fd.to_string()).env(RUN_ID, &id).stdin(Stdio::piped()).stdout(events).stderr(errors);
    // SAFETY: between fork and exec only async-signal-safe calls run: signal, setsid, fcntl.
    unsafe {
        cmd.pre_exec(move || {
            if libc::signal(libc::SIGHUP, libc::SIG_IGN) == libc::SIG_ERR || libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|error| format!("cannot start the worker: {error}"))?;
    drop(lock);
    let failure = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(prompt.as_bytes()).err(),
        None => Some(io::Error::other("the worker has no stdin")),
    };
    if let Some(error) = failure {
        let _ = child.kill();
        let _ = child.wait();
        let what = if error.kind() == io::ErrorKind::BrokenPipe {
            "the worker exited before reading the prompt"
        } else {
            "cannot pass the prompt to the worker"
        };
        return Err(format!("{what} ({error})").into());
    }
    created.names.clear();
    Ok(id)
}

struct Created<'a> {
    dir: &'a platform::Dir,
    names: Vec<String>,
}

impl Created<'_> {
    fn create(&mut self, name: String) -> io::Result<File> {
        let file = self.dir.create_exclusive(&name)?;
        self.names.push(name);
        Ok(file)
    }
}

impl Drop for Created<'_> {
    fn drop(&mut self) {
        for name in &self.names {
            let _ = self.dir.remove(name);
        }
    }
}

fn random_id() -> Result<String> {
    let mut random = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(format!("{:032x}", u128::from_le_bytes(random)))
}

/// The worker's command line: the user's arguments without any form of the prompt, which
/// travels by stdin alone, and `--prompt-stdin` exactly once.
fn worker_args(user: &[OsString]) -> Vec<OsString> {
    let mut argv: Vec<OsString> = ["--detached-turn", "--output-format", "stream-json", "--prompt-stdin"]
        .iter()
        .map(OsString::from)
        .collect();
    argv.extend(strip_prompt(user));
    argv
}

/// `user` without the prompt in every form clap accepts: `-p x`, `-px`, a group ending
/// in it such as `-cpx` or `-cp x`, `--prompt x`, `--prompt=x`, and `--prompt-stdin`.
/// The worker owns its output format, even if an internal caller supplied one.
/// Short options that take a value come from the definition itself, so `-mp` stays a
/// model named `p`. After `--` nothing is touched.
fn strip_prompt(user: &[OsString]) -> Vec<OsString> {
    let valued: Vec<char> = {
        let mut command = Args::command();
        command.build();
        command
            .get_arguments()
            .filter(|arg| arg.get_action().takes_values())
            .flat_map(|arg| {
                arg.get_short().into_iter().chain(arg.get_all_short_aliases().unwrap_or_default())
            })
            .collect()
    };
    let mut kept = Vec::new();
    let mut args = user.iter();
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            kept.push(arg.clone());
            continue;
        };
        if let Some(long) = text.strip_prefix("--") {
            if long.is_empty() {
                kept.push(arg.clone());
                kept.extend(args.cloned());
                break;
            }
            let (name, attached) = long.split_once('=').map_or((long, false), |(name, _)| (name, true));
            if matches!(name, "prompt" | "output-format") {
                if !attached {
                    args.next(); // clap took the next token as the value
                }
                continue;
            }
            if name != "prompt-stdin" {
                kept.push(arg.clone());
            }
            continue;
        }
        let Some(flags) = text.strip_prefix('-') else {
            kept.push(arg.clone());
            continue;
        };
        // Walk the group as clap does: a flag goes on, an option owns the rest of the
        // token, and the next token too when nothing is attached.
        let mut prefix = String::from("-");
        let mut rest = flags.chars();
        let (found, attached) = loop {
            match rest.next() {
                Some('p') => break (true, rest.next().is_some()),
                Some(c) if valued.contains(&c) => break (false, false),
                Some(c) => prefix.push(c),
                None => break (false, false),
            }
        };
        if !found {
            kept.push(arg.clone());
        } else {
            if !attached {
                args.next();
            }
            if prefix.len() > 1 {
                kept.push(prefix.into());
            }
        }
    }
    kept
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A run's file, private to the current user like its directory: a regular file with a
/// single link, 0600, below `runs`. `None` when it is missing.
fn private(dir: &platform::Dir, id: &str, ext: &str) -> Result<Option<File>> {
    if !valid_id(id) {
        return Err("invalid run id".into());
    }
    let Some((file, _)) = dir.open_file(format!("{id}.{ext}"))? else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o600 {
        return Err(format!("runs/{id}.{ext} must be private to the current user (0600)").into());
    }
    Ok(Some(file))
}

/// The events of run `id` and its lock, both checked.
fn open_run(path: &Path, id: &str) -> Result<(File, File)> {
    let dir = runs(path, false)?;
    let events = private(&dir, id, "jsonl")?.ok_or("unknown run id")?;
    let lock = private(&dir, id, "lock")?.ok_or("run has no lock file")?;
    Ok((events, lock))
}

/// # Safety
/// Only call at single-threaded startup. Never pass these worker credentials
/// to a helper, even on parse failure or an unexpected non-worker invocation.
pub unsafe fn take_lock_env() -> (Option<OsString>, Option<OsString>) {
    let pair = (std::env::var_os(LOCK_FD), std::env::var_os(RUN_ID));
    unsafe {
        std::env::remove_var(LOCK_FD);
        std::env::remove_var(RUN_ID);
    }
    pair
}

pub fn adopt_lock((value, id): (Option<OsString>, Option<OsString>)) -> Result<()> {
    if let Some(value) = value {
        let fd = value.to_str().ok_or("invalid detached lock fd")?.parse()?;
        set_cloexec(fd)?;
        let id = id.as_deref().and_then(OsStr::to_str).ok_or("missing detached run id")?;
        let dir = runs(&platform::data_root()?, false)?;
        let named = private(&dir, &id, "lock")?.ok_or("missing run lock")?;
        let meta = named.metadata()?;
        // SAFETY: set_cloexec validated this inherited descriptor; duplicate it without taking ownership.
        let mut lock = File::from(unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?);
        let actual = lock.metadata()?;
        if (actual.dev(), actual.ino()) != (meta.dev(), meta.ino()) || actual.len() != 0 || ended(&named)? {
            return Err("invalid inherited run lock".into());
        }
        lock.try_lock()?;
        let pid = std::process::id() as i32;
        let starttime = leader_start(pid)?;
        let record = json!({"pid":pid,"starttime":starttime,"started_at":crate::log::now_ms()});
        lock.write_all(record.to_string().as_bytes())?;
        lock.sync_data()?;
    }
    Ok(())
}

fn set_cloexec(fd: RawFd) -> Result<()> {
    if fd <= 2 {
        return Err("invalid detached lock fd".into());
    }
    // SAFETY: fcntl validates the descriptor and changes its flag without taking ownership.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn ended(lock: &File) -> Result<bool> {
    match lock.try_lock_shared() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn lock_record(lock: &File) -> Result<Value> {
    let mut bytes = Vec::new();
    lock.take(1025).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 { return Err("oversized run lock".into()); }
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list() -> Result<()> {
    println!("{}", list_at(&platform::data_root()?)?);
    Ok(())
}

fn list_at(root: &Path) -> Result<Value> {
    let dir = match runs(root, false) {
        Ok(dir) => dir,
        Err(e) if platform::refusal(e.as_ref()) == Some(platform::Refusal::Missing) => return Ok(json!([])),
        Err(e) => return Err(e),
    };
    let mut rows = Vec::new();
    for name in dir.entry_names()? {
        let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".lock")).filter(|s| valid_id(s)) else { continue };
        let Some(lock) = private(&dir, id, "lock")? else { continue };
        let status = if ended(&lock)? { "ended" } else { "running" };
        let started_at = lock_record(&lock).ok().and_then(|m| m["started_at"].as_u64());
        rows.push(json!({"run_id":id,"status":status,"started_at":started_at}));
    }
    rows.sort_unstable_by_key(|row| row["started_at"].as_u64());
    Ok(Value::Array(rows))
}

fn stat_start(stat: &[u8], pid: i32) -> Option<u64> {
    if !stat.starts_with(format!("{pid} (").as_bytes()) { return None; }
    let tail = &stat[stat.iter().rposition(|b| *b == b')')? + 1..];
    let mut fields = std::str::from_utf8(tail).ok()?.split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X") || fields.nth(1)?.parse::<i32>().ok()? != pid
        || fields.next()?.parse::<i32>().ok()? != pid { return None; }
    fields.nth(15)?.parse().ok()
}

fn leader_start(pid: i32) -> Result<u64> {
    let path = format!("/proc/{pid}");
    if pid <= 1 || std::fs::metadata(&path)?.uid() != rustix::process::geteuid().as_raw() {
        return Err("invalid run owner".into());
    }
    stat_start(&std::fs::read(format!("{path}/stat"))?, pid).ok_or_else(|| "invalid run leader".into())
}

/// Signals exactly the process bound to the pidfd after re-reading its identity,
/// so PID reuse between a check and the signal cannot redirect cancellation.
#[cfg(target_os = "linux")]
fn signal_leader(pid: i32, start: u64, signal: i32) -> Result<()> {
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
    let raw = Pid::from_raw(pid).ok_or("invalid run leader")?;
    let pidfd = pidfd_open(raw, PidfdFlags::empty()).map_err(io::Error::from)?;
    if pid == std::process::id() as i32 || leader_start(pid)? != start {
        return Err("run identity changed".into());
    }
    let signal = match signal {
        libc::SIGTERM => Signal::TERM,
        libc::SIGKILL => Signal::KILL,
        _ => return Err("invalid signal".into()),
    };
    pidfd_send_signal(&pidfd, signal).map_err(io::Error::from)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn signal_leader(_pid: i32, _start: u64, _signal: i32) -> Result<()> {
    Err("pidfd-bound cancellation unsupported on this platform".into())
}

pub fn cancel(id: &str) -> Result<()> {
    let status = cancel_at(&platform::data_root()?, id)?;
    println!("{}", json!({"run_id":id,"status":status}));
    Ok(())
}

fn cancel_at(root: &Path, id: &str) -> Result<&'static str> {
    if !valid_id(id) { return Err("invalid run id".into()); }
    let lock = private(&runs(root, false)?, id, "lock")?.ok_or("unknown run id")?;
    if ended(&lock)? { return Ok("already_ended"); }
    // The launcher can return the run ID before the worker writes its identity.
    let ready = std::time::Instant::now() + Duration::from_secs(1);
    while lock.metadata()?.len() == 0 && std::time::Instant::now() < ready {
        if ended(&lock)? { return Ok("already_ended"); }
        std::thread::sleep(Duration::from_millis(10));
    }
    let record = lock_record(&lock)?;
    let pid = record["pid"].as_i64().and_then(|n| i32::try_from(n).ok()).ok_or("invalid run leader")?;
    let start = record["starttime"].as_u64().ok_or("missing run start time")?;
    let audit = private_dir(&platform::open_absolute_dir(root)?, "execution-audit", true)?;
    for (signal, seconds) in [(libc::SIGTERM, 3), (libc::SIGKILL, 2)] {
        if ended(&lock)? {
            if signal == libc::SIGTERM { return Ok("already_ended"); }
            break;
        }
        if let Err(error) = signal_leader(pid, start, signal) {
            if !ended(&lock)? { return Err(error); }
            break;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
        while !ended(&lock)? && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25).min(deadline.saturating_duration_since(std::time::Instant::now())));
        }
        if ended(&lock)? { break; }
    }
    if !ended(&lock)? { return Err("run did not stop".into()); }
    let mut file = audit.create_exclusive(format!("cancel-{}.jsonl", random_id()?))?;
    writeln!(file, "{}", json!({
        "stage": "cancel_run",
        "run_id_hash": crate::engine::short_prefix_hash(id),
        "time_ms": crate::log::now_ms(),
        "host_principal_hash": crate::platform::audit_principal(),
    }))?;
    file.sync_data()?;
    Ok("cancelled")
}

pub fn follow(id: &str) -> Result<()> {
    follow_run(&platform::data_root()?, id, &mut io::stdout().lock())
}

fn follow_run(root: &Path, id: &str, out: &mut impl Write) -> Result<()> {
    let (events, lock) = open_run(root, id)?;
    let outcome = replay(BufReader::new(events), out, || {
        // The lock is free exactly once the worker is gone, whatever else holds stdout.
        let done = ended(&lock)?;
        if !done { std::thread::sleep(Duration::from_millis(100)); }
        Ok(done)
    })?;
    let failed = format!("run failed or interrupted; check runs/{id}.stderr");
    if outcome.partial {
        return Err(format!("{failed} (incomplete last line)").into());
    }
    if !outcome.success() {
        return Err(failed.into());
    }
    Ok(())
}
/// What a run's event stream said about its outcome.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Outcome {
    /// The last `result` came out well.
    saw_result_ok: bool,
    /// An `error`, a failed `result`, or a line that is no event at all: final either way.
    saw_error: bool,
    /// What the last `run_end` said, when there was one.
    run_end_ok: Option<bool>,
    /// The stream ended in the middle of a line.
    partial: bool,
}

impl Outcome {
    fn observe(&mut self, line: &[u8]) {
        let event: serde_json::Value = match serde_json::from_slice(line) {
            Ok(event) => event,
            Err(_) => {
                self.saw_error = true;
                return;
            }
        };
        let Some(kind) = event["type"].as_str() else {
            self.saw_error = true;
            return;
        };
        match kind {
            "result" => {
                self.saw_result_ok = event["ok"] == true;
                self.saw_error |= event["ok"] == false;
            }
            "error" => self.saw_error = true,
            "run_end" => self.run_end_ok = event["ok"].as_bool(),
            _ => (),
        }
    }

    fn success(&self) -> bool {
        !self.partial && !self.saw_error && self.saw_result_ok && self.run_end_ok != Some(false)
    }
}

fn replay<R: BufRead>(
    mut reader: R,
    out: &mut impl Write,
    mut ended: impl FnMut() -> Result<bool>,
) -> Result<Outcome> {
    let mut outcome = Outcome::default();
    let mut line = Vec::new();
    let mut done = false;
    loop {
        let left = MAX_LINE + 1 - line.len();
        let read = (&mut reader).take(left as u64).read_until(b'\n', &mut line)?;
        if line.len() > MAX_LINE {
            return Err("run event line exceeds 8 MiB".into());
        }
        if read != 0 {
            if line.ends_with(b"\n") {
                out.write_all(&line)?;
                out.flush()?;
                outcome.observe(&line);
                line.clear();
            }
            continue;
        }
        if done {
            break;
        }
        if ended()? {
            done = true; // Gone: whatever it wrote before dying may still be ahead.
        }
    }
    outcome.partial = !line.is_empty();
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::io::Cursor;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn list_private_runs_and_cancel_ended() -> Result<()> {
        let (root, dir) = root("statuses");
        assert_eq!(list_at(&root.join("absent"))?, json!([]));
        assert_eq!(list_at(&root)?, json!([]));
        let mut lock = dir.create_exclusive(format!("{ID}.lock"))?;
        lock.try_lock()?;
        write!(lock, "{}", json!({"pid":12345,"started_at":42,"prompt":"secret"}))?;
        assert_eq!(list_at(&root)?, json!([{"run_id":ID,"status":"running","started_at":42}]));
        drop(lock);
        // A fork in another test thread can keep a copy of the closed descriptor until its exec.
        let mut rows = Value::Null;
        for _ in 0..100 {
            rows = list_at(&root)?;
            if rows[0]["status"] == "ended" { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(rows, json!([{"run_id":ID,"status":"ended","started_at":42}]));
        assert_eq!(cancel_at(&root, ID)?, "already_ended");
        assert!(cancel_at(&root, &ID.to_uppercase()).is_err());
        std::fs::set_permissions(root.join("runs"), std::fs::Permissions::from_mode(0o755))?;
        assert!(list_at(&root).is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn leader_stat_handles_embedded_parentheses_and_spaces() {
        let stat = b"42 (a ) b (c)) S 1 42 42 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 999 23";
        assert_eq!(stat_start(stat, 42), Some(999));
        assert_eq!(stat_start(stat, 43), None);
    }

    #[test]
    fn pidfd_cancellation_rejects_identity_mismatch_and_invalid_signals_before_sending() -> Result<()> {
        let mut cmd = Command::new("sleep");
        cmd.arg("10").stdin(Stdio::null());
        #[cfg(target_os = "linux")]
        // SAFETY: setsid is async-signal-safe.
        unsafe { cmd.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }); }
        let mut child = cmd.spawn()?;
        let pid = child.id() as i32;
        #[cfg(target_os = "linux")]
        {
            let start = leader_start(pid)?;
            assert!(signal_leader(pid, start + 1, libc::SIGTERM).unwrap_err().to_string().contains("identity changed"));
            assert!(signal_leader(pid, start, 99).is_err());
            assert!(signal_leader(std::process::id() as i32, start, libc::SIGTERM).is_err());
            assert!(child.try_wait()?.is_none(), "failed checks must not signal the child");
        }
        #[cfg(not(target_os = "linux"))]
        assert!(signal_leader(pid, 1, libc::SIGTERM).unwrap_err().to_string().contains("unsupported"));
        child.kill()?;
        child.wait()?;
        Ok(())
    }

    #[test]
    fn cancel_rejects_reuse_then_stops_own_session() -> Result<()> {
        use std::os::unix::process::ExitStatusExt;
        let (root, dir) = root("cancel");
        let mut lock = dir.create_exclusive(format!("{ID}.lock"))?;
        lock.try_lock()?;
        let mut cmd = Command::new("sleep");
        cmd.arg("10").stdin(Stdio::from(lock.try_clone()?));
        // SAFETY: setsid is async-signal-safe.
        unsafe { cmd.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }); }
        let mut child = cmd.spawn()?;
        let pid = child.id() as i32;
        let start = leader_start(pid)?;
        let record = |time| json!({"pid":pid,"starttime":time,"started_at":1}).to_string();
        lock.write_all(record(start + 1).as_bytes())?;
        assert!(cancel_at(&root, ID).is_err());
        assert!(child.try_wait()?.is_none());
        drop(cmd);
        drop(lock);
        std::fs::write(root.join(format!("runs/{ID}.lock")), record(start))?;
        let audit = root.join("execution-audit");
        std::fs::create_dir_all(&audit)?;
        std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o755))?;
        assert!(cancel_at(&root, ID).unwrap_err().to_string().contains("execution-audit directory must be private"));
        assert_eq!(std::fs::metadata(&audit)?.mode() & 0o7777, 0o755);
        assert!(child.try_wait()?.is_none());
        std::fs::remove_dir(&audit)?;

        let before = crate::log::now_ms();
        assert_eq!(cancel_at(&root, ID)?, "cancelled");
        assert_eq!(child.wait()?.signal(), Some(libc::SIGTERM));
        assert_eq!(std::fs::metadata(&audit)?.mode() & 0o7777, 0o700);
        let record = std::fs::read_dir(&audit)?.next().unwrap()?;
        let event: Value = serde_json::from_slice(&std::fs::read(record.path())?)?;
        assert_eq!(event["stage"], "cancel_run");
        assert_eq!(event["run_id_hash"], crate::engine::short_prefix_hash(ID));
        assert_eq!(event["host_principal_hash"], json!(platform::audit_principal()));
        assert!((before..=crate::log::now_ms()).contains(&event["time_ms"].as_u64().unwrap()));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
    const RESULT: &str = "{\"type\":\"result\",\"ok\":true}\n";
    const END: &str = "{\"type\":\"run_end\",\"ok\":true}\n";
    const FINAL: &str = "{\"type\":\"background_final\"}\n";

    fn replay_of(stream: &[u8]) -> Result<(Outcome, Vec<u8>)> {
        let mut out = Vec::new();
        let outcome = replay(Cursor::new(stream.to_vec()), &mut out, || Ok(true))?;
        Ok((outcome, out))
    }

    fn root(tag: &str) -> (PathBuf, platform::Dir) {
        let root = std::env::temp_dir().join(format!("lyon-runs-{tag}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let dir = runs(&root, true).unwrap();
        (root, dir)
    }

    /// Hands out one chunk per read and reports end of file once between chunks, the
    /// way a growing file does; like any reader, the same bytes until they are consumed.
    struct Chunks {
        chunks: Vec<Vec<u8>>,
        next: usize,
        offset: usize,
        eof: bool,
    }

    impl Chunks {
        fn new(chunks: Vec<Vec<u8>>) -> Self {
            Self { chunks, next: 0, offset: 0, eof: false }
        }
    }

    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.fill_buf()?;
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for Chunks {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.eof {
                self.eof = false;
                return Ok(&[]);
            }
            match self.chunks.get(self.next) {
                Some(chunk) => Ok(&chunk[self.offset..]),
                None => Ok(&[]),
            }
        }

        fn consume(&mut self, n: usize) {
            let Some(exhausted) = self.chunks.get(self.next).map(|chunk| self.offset + n >= chunk.len()) else {
                return;
            };
            self.offset += n;
            if exhausted {
                self.next += 1;
                self.offset = 0;
                self.eof = true;
            }
        }
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn cloexec(fd: RawFd) -> bool {
        // SAFETY: `fd` is open.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        flags & libc::FD_CLOEXEC != 0
    }

    #[test]
    fn real_worker_launch_running_follow_ended_and_failed() -> Result<()> {
        let (root, dir) = root("worker");
        let events_path = root.join("runs").join(format!("{ID}.jsonl"));
        dir.create_exclusive(format!("{ID}.jsonl"))?;
        let mut lock = dir.create_exclusive(format!("{ID}.lock"))?;
        lock.try_lock()?;
        lock.write_all(json!({"pid":0,"started_at":7}).to_string().as_bytes())?;
        let quoted = events_path.to_string_lossy().replace('\'', "'\\''");
        let script = format!(
            "sleep 0.4; printf '%s' '{RESULT}' >> '{quoted}'; sleep 0.4; printf '%s' '{END}' >> '{quoted}'"
        );
        let mut child = Command::new("sh")
            .args(["-c", &script])
            .stdin(Stdio::from(lock.try_clone()?))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        drop(lock);
        // The process holds the lock, so launch is observable as running before the first event.
        assert_eq!(list_at(&root)?, json!([{"run_id":ID,"status":"running","started_at":7}]));
        let mut followed = Vec::new();
        follow_run(&root, ID, &mut followed)?;
        assert_eq!(followed, format!("{RESULT}{END}").as_bytes());
        assert!(child.wait()?.success());
        assert_eq!(list_at(&root)?, json!([{"run_id":ID,"status":"ended","started_at":7}]));

        // A real failed worker is surfaced as a failed follow, not a success.
        let bad = "ffffffffffffffffffffffffffffffff";
        let bad_path = root.join("runs").join(format!("{bad}.jsonl"));
        dir.create_exclusive(format!("{bad}.jsonl"))?;
        let lock = dir.create_exclusive(format!("{bad}.lock"))?;
        lock.try_lock()?;
        let quoted = bad_path.to_string_lossy().replace('\'', "'\\''");
        let error = "{\"type\":\"error\",\"ok\":false}\n";
        let script = format!("printf '%s' '{error}' >> '{quoted}'; exit 3");
        let mut child = Command::new("sh")
            .args(["-c", &script])
            .stdin(Stdio::from(lock.try_clone()?))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        drop(lock);
        let mut out = Vec::new();
        assert!(follow_run(&root, bad, &mut out).is_err());
        assert!(String::from_utf8_lossy(&out).contains("error"));
        assert!(!child.wait()?.success());
        assert_eq!(follow_run(&root, "not-a-run-id", &mut Vec::new()).unwrap_err().to_string(), "invalid run id");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn detached_rejects_approval_bypasses() {
        for mode in ["--detach", "--detached-turn"] {
            for flag in ["--yolo", "--sandbox=off", "--mode=accept-edits"] {
                let args = Args::try_parse_from(["lyon", mode, "-p", "test", flag]).unwrap();
                assert!(check_policy(&args).is_err());
            }
        }
    }

    #[test]
    fn follow_decides_from_the_result_the_errors_and_the_run_end() {
        let failed = "{\"type\":\"run_end\",\"ok\":false}\n";
        let refused = "{\"type\":\"result\",\"ok\":false}\n";
        let error = "{\"type\":\"error\",\"ok\":false}\n";
        for (stream, success) in [
            (RESULT.to_string(), true),
            (format!("{RESULT}{FINAL}{END}"), true),
            (format!("{RESULT}{END}"), true),
            (format!("{RESULT}{failed}"), false),
            (format!("{error}{RESULT}{END}"), false),
            (format!("{refused}{END}"), false),
            (END.to_string(), false),
            (format!("{RESULT}not json\n"), false),
            (format!("{RESULT}{{\"session\":\"x\"}}\n"), false),
            (format!("{{\"type\":\"delta\",\"text\":\"hi\"}}\n{RESULT}"), true),
        ] {
            let (outcome, out) = replay_of(stream.as_bytes()).unwrap();
            assert_eq!(outcome.success(), success, "{stream}");
            assert!(!outcome.partial, "{stream}");
            assert_eq!(out, stream.as_bytes(), "every complete line is passed on as-is");
        }
        assert_eq!(
            replay_of(format!("{RESULT}{FINAL}{END}").as_bytes()).unwrap().0,
            Outcome { saw_result_ok: true, saw_error: false, run_end_ok: Some(true), partial: false }
        );
        assert_eq!(
            replay_of(format!("{error}{RESULT}").as_bytes()).unwrap().0,
            Outcome { saw_result_ok: true, saw_error: true, run_end_ok: None, partial: false }
        );
        // A run cut off mid-line is rejected, and the fragment is not passed on.
        let (outcome, out) = replay_of(format!("{RESULT}{{\"type\":").as_bytes()).unwrap();
        assert_eq!(outcome, Outcome { saw_result_ok: true, saw_error: false, run_end_ok: None, partial: true });
        assert!(!outcome.success());
        assert_eq!(out, RESULT.as_bytes());
    }

    #[test]
    fn follow_carries_partial_lines_across_polls_and_caps_each_line() {
        // A line split by a poll is carried whole.
        let stream = format!("{RESULT}{END}");
        let bytes = stream.as_bytes();
        let split = RESULT.len() - 4;
        let chunks = Chunks::new(vec![bytes[..split].to_vec(), bytes[split..].to_vec()]);
        let mut out = Vec::new();
        let mut polls = 0;
        let outcome = replay(chunks, &mut out, || {
            polls += 1;
            Ok(polls > 1) // alive at the first poll, gone at the second
        })
        .unwrap();
        assert_eq!(polls, 2);
        assert!(outcome.success() && !outcome.partial);
        assert_eq!(out, stream.as_bytes());

        // Exactly the limit is taken; one byte more is refused.
        let overhead = "{\"type\":\"pad\",\"v\":\"\"}\n".len();
        let pad = format!("{{\"type\":\"pad\",\"v\":\"{}\"}}\n", "x".repeat(MAX_LINE - overhead));
        let full = format!("{pad}{RESULT}");
        assert_eq!(pad.len(), MAX_LINE);
        assert!(replay_of(full.as_bytes()).unwrap().0.success());

        // A line that never ends is refused at the limit too, across many partial reads.
        let growing = Chunks::new(vec![vec![b'x'; 1 << 20]; 9]);
        let mut out = Vec::new();
        assert_eq!(
            replay(growing, &mut out, || Ok(false)).unwrap_err().to_string(),
            "run event line exceeds 8 MiB"
        );
        assert!(out.is_empty());
    }

    #[test]
    fn follow_only_opens_private_regular_runs_by_lowercase_id() {
        let (root, dir) = root("open");
        assert_eq!(dir.file().metadata().unwrap().mode() & 0o777, 0o700);
        for invalid in ["", "../escape", &ID[..31], &ID.to_uppercase(), &format!("{ID}0"), &format!("../{}", &ID[3..])] {
            assert_eq!(open_run(&root, invalid).unwrap_err().to_string(), "invalid run id");
        }
        let events = dir.create_exclusive(format!("{ID}.jsonl")).unwrap();
        assert_eq!(open_run(&root, ID).unwrap_err().to_string(), "run has no lock file");
        let lock = dir.create_exclusive(format!("{ID}.lock")).unwrap();
        assert_eq!(open_run(&root, ID).unwrap().1.metadata().unwrap().mode() & 0o777, 0o600);
        for (file, ext) in [(&lock, "lock"), (&events, "jsonl")] {
            file.set_permissions(std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                open_run(&root, ID).unwrap_err().to_string(),
                format!("runs/{ID}.{ext} must be private to the current user (0600)")
            );
            file.set_permissions(std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let path = root.join("runs").join(format!("{ID}.lock"));
        std::fs::rename(&path, root.join("target")).unwrap();
        symlink(root.join("target"), &path).unwrap();
        assert!(open_run(&root, ID).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(root.join("target"), &path).unwrap();
        assert!(dir.create_exclusive(format!("{ID}.jsonl")).is_err());
        symlink(&root, root.join("alias")).unwrap();
        assert!(runs(&root.join("alias/subdir"), true).is_err());
        assert!(!root.join("subdir").exists());
        // A runs directory open to others is refused as a whole.
        std::fs::set_permissions(root.join("runs"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            open_run(&root, ID).unwrap_err().to_string(),
            "runs directory must be private to the current user"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_launch_refuses_a_runs_directory_left_open_to_others() {
        let (root, _) = root("left");
        let runs_path = root.join("runs");
        std::fs::set_permissions(&runs_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = runs(&root, true).unwrap_err();
        assert!(error.to_string().contains("runs directory must be private to the current user"), "{error}");
        assert_eq!(std::fs::metadata(&runs_path).unwrap().mode() & 0o7777, 0o755);
        std::fs::set_permissions(&runs_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(runs(&root, true).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn follow_waits_for_the_lock_and_never_for_the_events_file() {
        let (root, dir) = root("follow");
        let path = root.join("runs").join(format!("{ID}.jsonl"));
        dir.create_exclusive(format!("{ID}.jsonl")).unwrap().write_all(RESULT.as_bytes()).unwrap();
        dir.create_exclusive(format!("{ID}.lock")).unwrap();

        // A worker holding the lock keeps follow waiting, wherever the holder lives.
        let holder = dir.open_file(format!("{ID}.lock")).unwrap().unwrap().0;
        holder.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = root.clone();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = tx.send(follow_run(&waiting, ID, &mut out).map(|_| out));
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "still following");
        drop(holder);
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap().unwrap(), RESULT.as_bytes());

        // Whatever holds the events file, a tool process that inherited stdout say,
        // does not keep the run looking alive.
        let events = dir.open_file(format!("{ID}.jsonl")).unwrap().unwrap().0;
        events.lock().unwrap();
        let mut out = Vec::new();
        assert_eq!(follow_run(&root, ID, &mut out).map_err(|error| error.to_string()), Ok(()));
        assert_eq!(out, RESULT.as_bytes());
        drop(events);

        let failed = format!("run failed or interrupted; check runs/{ID}.stderr");
        let mut events = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        events.write_all(b"{\"type\":\"run_end\",\"ok\":false}\n").unwrap();
        assert_eq!(follow_run(&root, ID, &mut Vec::new()).unwrap_err().to_string(), failed);
        events.write_all(b"{\"type\":").unwrap();
        assert_eq!(follow_run(&root, ID, &mut Vec::new()).unwrap_err().to_string(), format!("{failed} (incomplete last line)"));
        drop(events);
        assert_eq!(follow_run(&root, "ffffffffffffffffffffffffffffffff", &mut Vec::new()).unwrap_err().to_string(), "unknown run id");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_prompt_reaches_the_worker_by_stdin_in_no_argument() {
        for (user, kept) in [
            (vec!["-p", "secret"], vec![]),
            (vec!["--prompt", "secret"], vec![]),
            (vec!["--prompt=secret"], vec![]),
            (vec!["-psecret"], vec![]),
            (vec!["-cp", "secret"], vec!["-c"]),
            (vec!["-cpx"], vec!["-c"]),
            (vec!["-cp=x"], vec!["-c"]),
            (vec!["-p", "secret", "-m", "gpt", "--prompt=retold", "-Cfp"], vec!["-m", "gpt", "-Cfp"]),
            (vec!["-mp"], vec!["-mp"]),
            (vec!["--prompt-stdin", "-c"], vec!["-c"]),
            (vec!["--", "-p", "secret"], vec!["--", "-p", "secret"]),
            (vec!["-"], vec!["-"]),
        ] {
            assert_eq!(strip_prompt(&os(&user)), os(&kept), "{user:?}");
        }
        assert_eq!(
            worker_args(&os(&["-cp", "secret", "--sandbox", "read-only"])),
            os(&["--detached-turn", "--output-format", "stream-json", "--prompt-stdin", "-c", "--sandbox", "read-only"])
        );
        assert_eq!(
            worker_args(&os(&["--prompt-stdin"])),
            os(&["--detached-turn", "--output-format", "stream-json", "--prompt-stdin"])
        );
    }

    #[test]
    fn a_launch_leaves_nothing_behind_when_the_worker_cannot_start_or_take_the_prompt() {
        let (root, dir) = root("launch");
        {
            let mut files = Created { dir: &dir, names: Vec::new() };
            dir.create_exclusive("existing").unwrap();
            files.create("new".into()).unwrap();
            assert!(files.create("existing".into()).is_err());
        }
        assert!(dir.open_file("existing").unwrap().is_some());
        dir.remove("existing").unwrap();

        let error = start("hi", &os(&[]), Path::new("/nonexistent/lyon-worker"), &dir).unwrap_err();
        assert!(error.to_string().starts_with("cannot start the worker"), "{error}");
        assert!(dir.entry_names().unwrap().is_empty());

        // A worker that closes stdin without reading: the oversized prompt meets a closed pipe.
        let prompt = "x".repeat(2 << 20);
        let script = os(&["-c", "exec 0<&-; exec sleep 30"]);
        let error = start(&prompt, &script, Path::new("/bin/sh"), &dir).unwrap_err();
        assert!(error.to_string().starts_with("the worker exited before reading the prompt"), "{error}");
        assert!(dir.entry_names().unwrap().is_empty());

        // A worker that takes the prompt holds the lock until it exits, and the files stay.
        let id = start("hi\n", &os(&[]), Path::new("/bin/cat"), &dir).unwrap();
        assert_eq!(id.len(), 32);
        let (events, lock) = open_run(&root, &id).unwrap();
        assert_eq!(events.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(lock.metadata().unwrap().mode() & 0o777, 0o600);
        drop((events, lock));
        let error = follow_run(&root, &id, &mut Vec::new()).unwrap_err().to_string();
        assert!(error.starts_with("run failed or interrupted"), "cat echoed the prompt, which is no event: {error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn adopting_the_lock_restores_cloexec_on_the_lock_descriptor_only() {
        let (root, dir) = root("adopt");
        let lock = dir.create_exclusive(format!("{ID}.lock")).unwrap();
        lock.lock().unwrap();
        let bystander = dir.create_exclusive(format!("{ID}.stderr")).unwrap();
        let (fd, other) = (lock.as_raw_fd(), bystander.as_raw_fd());
        // SAFETY: both descriptors are open; this is what pre_exec did to the lock.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, 0);
            libc::fcntl(other, libc::F_SETFD, 0);
        }
        assert!(!cloexec(fd) && !cloexec(other));
        set_cloexec(fd).unwrap();
        assert!(cloexec(fd), "the lock descriptor is close-on-exec again");
        assert!(!cloexec(other), "nothing else is touched");
        drop((lock, bystander));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod detach249_qa {
    use super::*;
    use clap::Parser;
    use clap::error::ErrorKind;

    const MARKER: &str = "QA249_PROMPT_SECRET";
    const PROMPT_EQ: &str = "--prompt=QA249_PROMPT_SECRET";
    const PROMPT_ATTACHED: &str = "-pQA249_PROMPT_SECRET";
    const GROUPED_PROMPT: &str = "-cpQA249_PROMPT_SECRET";
    const PROMPT_EQ_DASH: &str = "--prompt=-QA249_PROMPT_SECRET";
    const PROMPT_DASH: &str = "-p-QA249_PROMPT_SECRET";

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn parse_cli(args: &[&str]) -> std::result::Result<Args, clap::Error> {
        Args::try_parse_from(std::iter::once("Lyon").chain(args.iter().copied()))
    }

    fn reparse_worker(user: &[OsString]) -> std::result::Result<Args, clap::Error> {
        let mut full = vec![OsString::from("Lyon")];
        full.extend(worker_args(user));
        Args::try_parse_from(full)
    }

    fn no_marker(argv: &[OsString], marker: &str) {
        for arg in argv {
            assert!(
                !arg.to_string_lossy().contains(marker),
                "prompt value leaked into worker argv: {argv:?}"
            );
        }
        assert!(
            !argv.iter().any(|arg| arg.as_os_str() == OsStr::new("-p") || arg.as_os_str() == OsStr::new("--prompt")),
            "unexpected prompt flag in worker argv: {argv:?}"
        );
    }

    #[test]
    fn detach249_args_reports_conflict_for_detach_and_output_format() {
        for argv in [
            vec!["--detach", "--output-format", "json", "-p", MARKER],
            vec!["--detach", "-p", MARKER, "--output-format", "stream-json"],
            vec!["--output-format=json", "--detach", "-p", MARKER],
            vec!["--detach", "--prompt=secret", "--output-format=text"],
        ] {
            let error = match parse_cli(&argv) {
                Ok(_) => panic!("--detach conflicts with --output-format: {argv:?}"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{argv:?}: {error}");
        }
    }

    #[test]
    fn detach249_args_reports_conflict_for_detach_and_detached_turn() {
        for argv in [
            vec!["--detach", "--detached-turn", "-p", MARKER],
            vec!["--detached-turn", "--detach", "-p", MARKER],
            vec!["--detach", "--detached-turn", "--prompt-stdin"],
        ] {
            let error = match parse_cli(&argv) {
                Ok(_) => panic!("--detach conflicts with --detached-turn: {argv:?}"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{argv:?}: {error}");
        }
    }

    #[test]
    fn detach249_worker_args_drops_output_format_equals_and_reparses() {
        let user = os(&["--output-format=json", "--prompt=secret", "-c"]);
        let argv = worker_args(&user);
        assert_eq!(
            argv,
            os(&["--detached-turn", "--output-format", "stream-json", "--prompt-stdin", "-c"]),
            "attached --output-format must be removed"
        );
        assert_eq!(argv.iter().filter(|arg| arg.as_os_str() == OsStr::new("--output-format")).count(), 1);
        let reparsed = reparse_worker(&user).unwrap_or_else(|error| {
            panic!("worker argv {argv:?} must reparse: {error}")
        });
        assert!(reparsed.detached_turn);
        assert!(matches!(reparsed.output_format, crate::Output::StreamJson));
        assert!(reparsed.prompt_stdin);
        assert!(reparsed.prompt.is_none());
    }

    #[test]
    fn detach249_worker_args_drops_output_format_space_value_and_reparses() {
        let user = os(&["--output-format", "json", "-p", "secret", "-c"]);
        let argv = worker_args(&user);
        assert_eq!(
            argv,
            os(&["--detached-turn", "--output-format", "stream-json", "--prompt-stdin", "-c"]),
            "separate --output-format value must not remain in worker argv: {argv:?}"
        );
        assert_eq!(argv.iter().filter(|arg| arg.as_os_str() == OsStr::new("--output-format")).count(), 1);
        let reparsed = reparse_worker(&user).unwrap_or_else(|error| {
            panic!("worker argv {argv:?} must reparse: {error}")
        });
        assert!(reparsed.detached_turn);
        assert!(matches!(reparsed.output_format, crate::Output::StreamJson));
        assert!(reparsed.prompt_stdin);
        assert!(reparsed.prompt.is_none());
    }

    #[test]
    fn detach249_worker_args_preserves_value_taking_long_options_equals_and_dash() {
        for (user, kept) in [
            (vec!["--model", "gpt", "-p", "secret"], vec!["--model", "gpt"]),
            (vec!["--model=gpt", "--prompt", "secret"], vec!["--model=gpt"]),
            (vec!["--model", "-", "-p", "secret"], vec!["--model", "-"]),
            (vec!["--model=-gpt", "-p", "secret"], vec!["--model=-gpt"]),
            (vec!["-m-gpt", "-p", "secret"], vec!["-m-gpt"]),
            (vec!["-cm", "gpt", "-p", "secret"], vec!["-cm", "gpt"]),
            (
                vec!["--model=--prompt=not-the-prompt", "-p", "secret"],
                vec!["--model=--prompt=not-the-prompt"],
            ),
            (
                vec!["--model=--output-format=json", "-p", "secret"],
                vec!["--model=--output-format=json"],
            ),
        ] {
            let mut expected = vec!["--detached-turn", "--output-format", "stream-json", "--prompt-stdin"];
            expected.extend(kept);
            assert_eq!(worker_args(&os(&user)), os(&expected), "{user:?}");
        }
    }

    #[test]
    fn detach249_reachable_long_prompt_space_value_is_not_leaked() {
        let original = parse_cli(&["--detach", "--prompt", MARKER, "--model", "gpt"])
            .expect("original detach command must parse");
        assert!(original.detach && !original.detached_turn);
        let user = os(&["--prompt", MARKER, "--model", "gpt"]);
        let argv = worker_args(&user);
        assert_eq!(
            argv,
            os(&["--detached-turn", "--output-format", "stream-json", "--prompt-stdin", "--model", "gpt"]),
            "separate --prompt value leaked into worker argv: {argv:?}"
        );
        no_marker(&argv, MARKER);
        let reparsed = reparse_worker(&user).unwrap_or_else(|error| {
            panic!("worker argv {argv:?} must reparse: {error}")
        });
        assert!(reparsed.detached_turn);
        assert!(matches!(reparsed.output_format, crate::Output::StreamJson));
        assert!(reparsed.prompt_stdin);
        assert!(reparsed.prompt.is_none());
    }

    #[test]
    fn detach249_reachable_prompt_forms_and_prompt_stdin_reparse_without_leak() {
        for argv in [
            vec!["--detach", "-p", MARKER, "--model", "gpt"],
            vec!["--detach", PROMPT_EQ, "--model", "gpt"],
            vec!["--detach", PROMPT_ATTACHED, "-m", "gpt"],
            vec!["--detach", GROUPED_PROMPT, "--sandbox", "read-only"],
            vec!["--detach", PROMPT_EQ_DASH, "--model", "gpt"],
            vec!["--detach", PROMPT_DASH, "--model", "gpt"],
            vec!["--detach", "--prompt-stdin", "--model", "gpt"],
            vec!["--detach", "--prompt-stdin", "--model=gpt", "-c"],
        ] {
            let original = parse_cli(&argv).unwrap_or_else(|error| {
                panic!("original command {argv:?} must parse: {error}")
            });
            assert!(original.detach && !original.detached_turn);
            let user = os(&argv[1..]);
            let worker = worker_args(&user);
            assert_eq!(
                &worker[..4],
                &os(&["--detached-turn", "--output-format", "stream-json", "--prompt-stdin"])[..],
                "{argv:?} -> {worker:?}"
            );
            assert_eq!(worker.iter().filter(|arg| arg.as_os_str() == OsStr::new("--detached-turn")).count(), 1);
            assert_eq!(worker.iter().filter(|arg| arg.as_os_str() == OsStr::new("--output-format")).count(), 1);
            assert_eq!(worker.iter().filter(|arg| arg.as_os_str() == OsStr::new("--prompt-stdin")).count(), 1);
            no_marker(&worker, MARKER);
            let reparsed = reparse_worker(&user).unwrap_or_else(|error| {
                panic!("worker argv {worker:?} must reparse: {error}")
            });
            assert!(reparsed.detached_turn && !reparsed.detach);
            assert!(matches!(reparsed.output_format, crate::Output::StreamJson));
            assert!(reparsed.prompt_stdin);
            assert!(reparsed.prompt.is_none());
        }
    }

    #[test]
    fn detach249_reachable_hyphen_like_values_reparse_without_leak() {
        for argv in [
            vec!["--detach", "-p", MARKER, "--model", "-"],
            vec!["--detach", "-p", MARKER, "--model=-gpt"],
            vec!["--detach", "-p", MARKER, "-m-gpt"],
            vec!["--detach", "-p", MARKER, "-m", "-"],
            vec!["--detach", "-p", MARKER, "--model", "gpt", "--compact-bytes", "0"],
            vec!["--detach", "-p", MARKER, "--model=--prompt=not-the-prompt"],
            vec!["--detach", "-p", MARKER, "--model=--output-format=json"],
        ] {
            let original = parse_cli(&argv).unwrap_or_else(|error| {
                panic!("original command {argv:?} must parse: {error}")
            });
            assert!(original.detach);
            let user = os(&argv[1..]);
            let worker = worker_args(&user);
            no_marker(&worker, MARKER);
            assert_eq!(worker.iter().filter(|arg| arg.as_os_str() == OsStr::new("--detached-turn")).count(), 1);
            assert_eq!(worker.iter().filter(|arg| arg.as_os_str() == OsStr::new("--output-format")).count(), 1);
            let reparsed = reparse_worker(&user).unwrap_or_else(|error| {
                panic!("worker argv {worker:?} must reparse: {error}")
            });
            assert!(reparsed.detached_turn && !reparsed.detach);
            assert!(matches!(reparsed.output_format, crate::Output::StreamJson));
            assert!(reparsed.prompt_stdin);
            assert!(reparsed.prompt.is_none());
        }
    }

    #[test]
    fn detach249_args_rejects_separate_hyphen_like_option_values() {
        for argv in [
            vec!["--detach", "-p", MARKER, "--model", "-gpt"],
            vec!["--detach", "-p", MARKER, "--model", "--prompt=other"],
            vec!["--detach", "-p", MARKER, "--model", "--output-format=json"],
            vec!["--detach", "-p", MARKER, "--model", "--"],
            vec!["--detach", "-p", MARKER, "--model", "-p", "other"],
        ] {
            let error = match parse_cli(&argv) {
                Ok(_) => panic!("clap must reject an option-like separate value: {argv:?}"),
                Err(error) => error,
            };
            assert!(!error.to_string().is_empty(), "{argv:?}");
        }
    }
}
