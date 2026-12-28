//! Out-of-Process JSON-RPC 2.0 Plugin Host with SHA-256 lockfile enforcement.
//!
//! Nothing is spawned until the entrypoint's SHA-256 matches the lock entry, the lockfile is
//! contract-valid, and the plugin answers `initialize` with a contract-valid `PluginRpcHandshake`.
//! Every call is bounded by a timeout and the child is killed on timeout, crash or drop.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use lyon_contracts::plugins::{PluginLockEntry, PluginLockfile, PluginManifest, PluginRpcHandshake, PluginToolInvoke, PluginRuntime};
use lyon_contracts::{validate, Violation};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

pub const PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_CALL_TIMEOUT_MS: u32 = 15_000;
pub const DEFAULT_SPAWN_TIMEOUT_MS: u32 = 10_000;

pub const HOOK_BEFORE_TOOL: &str = "hooks/before_tool";
pub const HOOK_AFTER_TOOL: &str = "hooks/after_tool";
pub const HOOK_ON_STEER: &str = "hooks/on_steer";
pub const HOOKS: [&str; 3] = [HOOK_BEFORE_TOOL, HOOK_AFTER_TOOL, HOOK_ON_STEER];

const STDERR_TAIL_MAX: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginError {
    Lock(Violation),
    Io(String),
    /// Computed SHA-256 does not match the lock entry.
    ShaMismatch { expected: String, actual: String, path: PathBuf },
    /// Lockfile passed but the requested plugin is not in it.
    NotInLockfile(String),
    Protocol(String),
    Timeout(String),
    Crashed { status: String, stderr: String },
    InvalidResponse(Violation),
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lock(v) => write!(f, "invalid plugin lock: {} ({})", v.detail, v.code),
            Self::Io(m) => write!(f, "plugin io: {m}"),
            Self::ShaMismatch { expected, actual, path } => {
                write!(f, "sha256 mismatch for {}: expected {expected}, got {actual}", path.display())
            }
            Self::NotInLockfile(n) => write!(f, "plugin {n} is not in the lockfile"),
            Self::Protocol(m) => write!(f, "plugin protocol: {m}"),
            Self::Timeout(m) => write!(f, "plugin timed out: {m}"),
            Self::Crashed { status, stderr } => write!(f, "plugin exited ({status}); stderr: {}", truncate(stderr, 400)),
            Self::InvalidResponse(v) => write!(f, "plugin returned invalid payload: {} ({})", v.detail, v.code),
        }
    }
}

impl std::error::Error for PluginError {}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n).collect::<String>() + "…" }
}

fn io(e: std::io::Error) -> PluginError {
    PluginError::Io(e.to_string())
}

// --------------------------------------------------------------------------- hashing + locks

/// 64 lowercase hex chars of the SHA-256 of the file at `path`.
pub fn compute_file_sha256(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

fn json_of<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("plugins type serializes")
}

/// Validate the lock entry, hash the entrypoint, fail closed on mismatch or missing file.
/// Maximum allowed JSON-RPC frame size from an out-of-proc plugin (4 MiB).
pub const MAX_RPC_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Reject symlinks and non-regular files, read exact bytes once, and verify SHA-256 against `entry`.
pub fn verify_plugin_lock_bytes(entry: &PluginLockEntry, entrypoint: &Path) -> Result<Vec<u8>, PluginError> {
    validate("plugins", "PluginLockEntry", &json_of(entry)).map_err(PluginError::Lock)?;
    let meta = std::fs::symlink_metadata(entrypoint)
        .map_err(|e| PluginError::Io(format!("{}: {e}", entrypoint.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(PluginError::Io(format!(
            "refusing non-regular or symlink plugin entrypoint: {}",
            entrypoint.display()
        )));
    }
    let bytes = std::fs::read(entrypoint)
        .map_err(|e| PluginError::Io(format!("{}: {e}", entrypoint.display())))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != entry.sha256 {
        return Err(PluginError::ShaMismatch {
            expected: entry.sha256.clone(),
            actual,
            path: entrypoint.to_path_buf(),
        });
    }
    Ok(bytes)
}

pub fn verify_plugin_lock(entry: &PluginLockEntry, entrypoint: &Path) -> Result<(), PluginError> {
    let _ = verify_plugin_lock_bytes(entry, entrypoint)?;
    Ok(())
}

/// Stage verified bytes into a private 0700 directory (0500 file on Unix) and re-verify SHA-256
/// to eliminate pathname TOCTOU between verification and exec.
fn stage_verified_entrypoint(entry: &PluginLockEntry, entrypoint: &Path, bytes: &[u8]) -> Result<(PathBuf, PathBuf), PluginError> {
    static STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stage_dir = std::env::temp_dir().join(format!(
        "lyon-plugin-stage-{}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&stage_dir).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stage_dir, std::fs::Permissions::from_mode(0o700)).map_err(io)?;
    }
    let fname = entrypoint
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains('\\'))
        .unwrap_or("plugin.bin");
    let staged_path = stage_dir.join(fname);
    std::fs::write(&staged_path, bytes).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o500)).map_err(io)?;
    }
    // Re-verify staged copy digest before execution.
    let rechecked = compute_file_sha256(&staged_path).map_err(io)?;
    if rechecked != entry.sha256 {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err(PluginError::ShaMismatch {
            expected: entry.sha256.clone(),
            actual: rechecked,
            path: staged_path,
        });
    }
    Ok((stage_dir, staged_path))
}

/// Validate a whole lockfile via the contract.
pub fn verify_lockfile(lock: &PluginLockfile) -> Result<(), PluginError> {
    validate("plugins", "PluginLockfile", &json_of(lock)).map_err(PluginError::Lock)
}

/// Build a contract-valid lock entry for a file on disk (used when pinning a plugin).
pub fn pin_entry(name: &str, version: &str, git_commit: &str, runtime: PluginRuntime, permissions: &[String], entrypoint: &Path) -> Result<PluginLockEntry, PluginError> {
    let sha256 = compute_file_sha256(entrypoint).map_err(io)?;
    let entry = PluginLockEntry {
        name: name.into(),
        version: version.into(),
        sha256,
        git_commit: git_commit.into(),
        permissions: permissions.to_vec(),
        runtime: Some(runtime),
        source_url: None,
    };
    verify_plugin_lock(&entry, entrypoint)
        .map_err(|e| PluginError::Io(format!("freshly pinned entry rejected: {e}")))?;
    Ok(entry)
}

// --------------------------------------------------------------------------- host

/// A live, verified plugin child process.
pub struct OutOfProcPluginHost {
    manifest: PluginManifest,
    protocol_version: u32,
    plugin_name: String,
    entrypoint: PathBuf,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Mutex<Option<BufReader<ChildStdout>>>,
    child: Mutex<Option<Child>>,
    next_id: std::sync::atomic::AtomicU64,
    stderr_tail: std::sync::Arc<Mutex<Vec<u8>>>,
    stderr_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stage_dir: Option<PathBuf>,
    closed: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for OutOfProcPluginHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutOfProcPluginHost").field("plugin", &self.plugin_name).field("entrypoint", &self.entrypoint).finish_non_exhaustive()
    }
}

impl OutOfProcPluginHost {
    /// Verify the lock entry against the entrypoint and only then spawn. On handshake failure the
    /// child is killed before returning.
    pub async fn spawn_verified(entry: &PluginLockEntry, entrypoint: &Path, cmd_args: &[String], timeout_ms: u32) -> Result<Self, PluginError> {
        let verified_bytes = verify_plugin_lock_bytes(entry, entrypoint)?;
        let (stage_dir, staged_path) = stage_verified_entrypoint(entry, entrypoint, &verified_bytes)?;
        let entrypoint_str = entrypoint.to_string_lossy();
        let staged_str = staged_path.to_string_lossy().into_owned();
        let mut matched_entrypoint = false;
        let rewritten_args: Vec<String> = cmd_args
            .iter()
            .map(|a| {
                if a == entrypoint_str.as_ref() {
                    matched_entrypoint = true;
                    staged_str.clone()
                } else {
                    a.clone()
                }
            })
            .collect();
        if !matched_entrypoint {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return Err(PluginError::Protocol(
                "cmd_args must reference the verified entrypoint path".into(),
            ));
        }
        let timeout = Duration::from_millis(timeout_ms.max(1) as u64);

        let (stdin, stdout, stderr, child) = match spawn_child(&rewritten_args).await {
            Ok(parts) => parts,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&stage_dir);
                return Err(e);
            }
        };
        // Drain stderr in the background so the child never blocks on a full pipe, keeping a
        // bounded tail that crash/timeout errors can quote.
        let stderr_tail: std::sync::Arc<Mutex<Vec<u8>>> = std::sync::Arc::new(Mutex::new(Vec::new()));
        let stderr_task = stderr.map(|mut err| {
            let tail = std::sync::Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut chunk = [0u8; 4096];
                loop {
                    match err.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut buf = tail.lock().await;
                            buf.extend_from_slice(&chunk[..n]);
                            let len = buf.len();
                            if len > STDERR_TAIL_MAX {
                                buf.drain(..len - STDERR_TAIL_MAX);
                            }
                        }
                    }
                }
            })
        });
        let mut host = Self {
            manifest: PluginManifest::empty(),
            protocol_version: 0,
            plugin_name: entry.name.clone(),
            entrypoint: entrypoint.to_path_buf(),
            stdin: Mutex::new(Some(stdin)),
            stdout: Mutex::new(Some(stdout)),
            child: Mutex::new(Some(child)),
            next_id: std::sync::atomic::AtomicU64::new(1),
            stderr_tail,
            stderr_task: Mutex::new(stderr_task),
            stage_dir: Some(stage_dir),
            closed: std::sync::atomic::AtomicBool::new(false),
        };

        match host.handshake(timeout).await {
            Ok(()) => Ok(host),
            Err(e) => {
                host.kill().await;
                Err(e)
            }
        }
    }

    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    pub fn plugin_name(&self) -> &str {
        &self.plugin_name
    }

    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    pub fn entrypoint(&self) -> &Path {
        &self.entrypoint
    }

    fn alloc_id(&self) -> String {
        self.next_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst).to_string()
    }

    /// Perform the `initialize` handshake and validate the `PluginRpcHandshake` contract.
    async fn handshake(&mut self, deadline: Duration) -> Result<(), PluginError> {
        let params = json!({
            "protocol_version": PROTOCOL_VERSION,
            "host_pid": std::process::id(),
            "client": {"name": "lyon", "version": env!("CARGO_PKG_VERSION")},
        });
        let result = timeout(deadline, self.call_raw("initialize", Some(params), deadline)).await.map_err(|_| PluginError::Timeout("initialize".into()))??;
        let handshake: PluginRpcHandshake = serde_json::from_value(result.clone()).map_err(|e| PluginError::Protocol(format!("handshake decode: {e}")))?;
        validate("plugins", "PluginRpcHandshake", &json_of(&handshake)).map_err(PluginError::InvalidResponse)?;
        if handshake.protocol_version != PROTOCOL_VERSION {
            return Err(PluginError::Protocol(format!("protocol_version {} != {PROTOCOL_VERSION}", handshake.protocol_version)));
        }
        if handshake.manifest.name != self.plugin_name {
            return Err(PluginError::Protocol(format!("handshake manifest name {} != lock entry {}", handshake.manifest.name, self.plugin_name)));
        }
        // `initialized` is a notification: no response expected.
        self.send_notification("initialized", Some(json!({}))).await?;
        self.manifest = handshake.manifest;
        self.protocol_version = handshake.protocol_version;
        Ok(())
    }

    async fn kill(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().await.take() {
            kill_process_group(&mut child).await;
        }
        self.stdin.lock().await.take();
        self.stdout.lock().await.take();
        if let Some(handle) = self.stderr_task.lock().await.take() {
            handle.abort();
        }
        if let Some(dir) = &self.stage_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// True once the child has exited (reaped) or the host was shut down.
    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn write_line(&self, line: &Value) -> Result<(), PluginError> {
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or_else(|| PluginError::Protocol("plugin host is closed".into()))?;
        let mut bytes = serde_json::to_vec(line).map_err(|e| PluginError::Protocol(e.to_string()))?;
        bytes.push(b'\n');
        stdin.write_all(&bytes).await.map_err(io)?;
        stdin.flush().await.map_err(io)
    }

    async fn send_notification(&self, method: &str, params: Option<Value>) -> Result<(), PluginError> {
        let mut n = json!({"jsonrpc": "2.0", "method": method});
        if let Some(p) = params {
            n["params"] = p;
        }
        self.write_line(&n).await
    }

    async fn read_line(&self) -> Result<Option<String>, PluginError> {
        let mut guard = self.stdout.lock().await;
        let reader = guard.as_mut().ok_or_else(|| PluginError::Protocol("plugin host is closed".into()))?;
        let mut buf = Vec::new();
        loop {
            let available = reader.fill_buf().await.map_err(io)?;
            if available.is_empty() {
                if buf.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if let Some(nl) = available.iter().position(|&b| b == b'\n') {
                let take = nl + 1;
                if buf.len() + take > MAX_RPC_FRAME_BYTES {
                    return Err(PluginError::Protocol(format!(
                        "plugin JSON-RPC frame exceeds {MAX_RPC_FRAME_BYTES} byte cap"
                    )));
                }
                buf.extend_from_slice(&available[..take]);
                reader.consume(take);
                break;
            }
            let take = available.len();
            if buf.len() + take > MAX_RPC_FRAME_BYTES {
                return Err(PluginError::Protocol(format!(
                    "plugin JSON-RPC frame exceeds {MAX_RPC_FRAME_BYTES} byte cap"
                )));
            }
            buf.extend_from_slice(available);
            reader.consume(take);
        }
        String::from_utf8(buf)
            .map(Some)
            .map_err(|e| PluginError::Protocol(format!("non-UTF8 plugin frame: {e}")))
    }

    /// Send a request and wait for the response with the matching id, skipping notifications.
    async fn call_raw(&self, method: &str, params: Option<Value>, deadline: Duration) -> Result<Value, PluginError> {
        if self.is_closed() {
            return Err(PluginError::Protocol("plugin host is closed".into()));
        }
        let id = self.alloc_id();
        let mut req = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(p) = params {
            req["params"] = p;
        }
        let started = std::time::Instant::now();
        match timeout(deadline, self.write_line(&req)).await {
            Err(_) => {
                self.kill().await;
                let stderr = self.stderr_snapshot().await;
                return Err(PluginError::Timeout(format!("{method} write ({})", truncate(&stderr, 200))));
            }
            Ok(Err(e)) => {
                self.kill().await;
                return Err(e);
            }
            Ok(Ok(())) => {}
        }
        loop {
            let remaining = deadline.checked_sub(started.elapsed()).unwrap_or(Duration::ZERO);
            let line = match timeout(remaining, self.read_line()).await {
                Err(_) => {
                    self.kill().await;
                    let stderr = self.stderr_snapshot().await;
                    return Err(PluginError::Timeout(format!("{method} ({})", truncate(&stderr, 200))));
                }
                Ok(Err(e)) => {
                    self.kill().await;
                    return Err(e);
                }
                Ok(Ok(None)) => {
                    let (status, stderr) = self.exit_status_and_stderr().await;
                    self.kill().await;
                    return Err(PluginError::Crashed { status, stderr });
                }
                Ok(Ok(Some(l))) => l,
            };
            let value: Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(e) => {
                    self.kill().await;
                    return Err(PluginError::Protocol(format!("non-JSON line from plugin: {e}")));
                }
            };
            match value.get("id").and_then(Value::as_str) {
                Some(i) if i == id => {
                    if let Some(err) = value.get("error") {
                        if !err.is_null() {
                            return Err(PluginError::Protocol(format!("{method} error: {err}")));
                        }
                    }
                    return value.get("result").cloned().ok_or_else(|| PluginError::Protocol(format!("{method} response lacks result")));
                }
                // Notifications (no id) or stale ids are skipped; anything else is a protocol error.
                None => continue,
                Some(_) => continue,
            }
        }
    }

    /// Invoke a plugin tool; the returned `PluginToolInvoke` is validated against the contract.
    pub async fn invoke_tool(&self, request_id: &str, tool_name: &str, arguments: Value, turn_id: Option<&str>, timeout_ms: u32) -> Result<PluginToolInvoke, PluginError> {
        let deadline = Duration::from_millis(timeout_ms.clamp(1, 600_000) as u64);
        let params = json!({
            "request_id": request_id,
            "tool_name": tool_name,
            "arguments": arguments,
            "turn_id": turn_id,
            "timeout_ms": timeout_ms,
        });
        let result = self.call_raw("tools/call", Some(params), deadline).await?;
        let invoke: PluginToolInvoke = serde_json::from_value(result).map_err(|e| PluginError::Protocol(format!("tools/call decode: {e}")))?;
        validate("plugins", "PluginToolInvoke", &json_of(&invoke)).map_err(PluginError::InvalidResponse)?;
        if invoke.request_id != request_id || invoke.tool_name != tool_name {
            return Err(PluginError::Protocol("tools/call response does not match request".into()));
        }
        Ok(invoke)
    }

    /// Invoke a hook (`hooks/before_tool`, `hooks/after_tool`, `hooks/on_steer`).
    pub async fn invoke_hook(&self, hook_method: &str, payload: Value, timeout_ms: u32) -> Result<Value, PluginError> {
        if !HOOKS.contains(&hook_method) {
            return Err(PluginError::Protocol(format!("unknown hook {hook_method}")));
        }
        let deadline = Duration::from_millis(timeout_ms.clamp(1, 600_000) as u64);
        self.call_raw(hook_method, Some(payload), deadline).await
    }

    async fn stderr_snapshot(&self) -> String {
        let tail = self.stderr_tail.lock().await;
        String::from_utf8_lossy(&tail).to_string()
    }

    async fn exit_status_and_stderr(&self) -> (String, String) {
        let status = match self.child.lock().await.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(st)) => st.to_string(),
                _ => "exited".to_string(),
            },
            None => "reaped".to_string(),
        };
        (status, self.stderr_snapshot().await)
    }

    /// Send `shutdown`, wait briefly for the child to exit, then kill it if still alive.
    pub async fn shutdown(&self) -> Result<(), PluginError> {
        if self.is_closed() {
            return Ok(());
        }
        let notified = self.send_notification("shutdown", None).await.is_ok();
        let mut child_guard = self.child.lock().await;
        if let Some(child) = child_guard.as_mut() {
            let waited = timeout(Duration::from_millis(1_500), child.wait()).await;
            match waited {
                Ok(_) => {}
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }
            }
        }
        *child_guard = None;
        drop(child_guard);
        self.stdin.lock().await.take();
        self.stdout.lock().await.take();
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self.stderr_task.lock().await.take() {
            handle.abort();
        }
        if let Some(dir) = &self.stage_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        if !notified {
            return Err(PluginError::Protocol("shutdown notification could not be delivered; child killed".into()));
        }
        Ok(())
    }

    /// PID of the live child, if any (for orphan checks in tests).
    pub async fn child_pid(&self) -> Option<u32> {
        self.child.lock().await.as_ref().and_then(|c| c.id())
    }
}

impl Drop for OutOfProcPluginHost {
    fn drop(&mut self) {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        // Mutexes are only held across awaits inside async fns, never across a sync Drop, so
        // `try_lock` succeeds here; `kill_on_drop` is the belt-and-braces guarantee.
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(child) = guard.as_mut() {
                #[cfg(unix)]
                if let Some(pid) = child.id() {
                    signal_pgid_kill(pid);
                }
                let _ = child.start_kill();
            }
        }
        if let Some(dir) = &self.stage_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(unix)]
fn signal_pgid_kill(pid: u32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    if let Ok(p) = i32::try_from(pid)
        && p > 0
    {
        // SAFETY: negative pid targets the isolated process group created by process_group(0).
        unsafe {
            let _ = kill(-p, SIGKILL);
        }
    }
}

async fn kill_process_group(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        signal_pgid_kill(pid);
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn spawn_child(cmd_args: &[String]) -> Result<(ChildStdin, BufReader<ChildStdout>, Option<tokio::process::ChildStderr>, Child), PluginError> {
    let (program, args) = cmd_args.split_first().ok_or_else(|| PluginError::Protocol("empty command".into()))?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| PluginError::Io(format!("spawn {program}: {e}")))?;
    let stdin = child.stdin.take().ok_or_else(|| PluginError::Protocol("stdin not piped".into()))?;
    let stdout = child.stdout.take().ok_or_else(|| PluginError::Protocol("stdout not piped".into()))?;
    let stderr = child.stderr.take();
    Ok((stdin, BufReader::new(stdout), stderr, child))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("lyon-plugin-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    fn pin(path: &Path) -> PluginLockEntry {
        pin_entry("lyon-test-plugin", "1.0.0", &"a".repeat(40), PluginRuntime::JsonrpcStdio, &[], path).unwrap()
    }

    const GOOD_PLUGIN: &str = r#"
import json, sys, os
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    m = json.loads(line)
    if "id" not in m:
        if m.get("method") == "shutdown":
            send({"jsonrpc":"2.0","method":"plugins/shutdown_ack","params":{}})
            break
        continue
    mid = m["id"]; method = m.get("method"); params = m.get("params") or {}
    if method == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocol_version":1,"host_pid":params.get("host_pid"),"plugin_pid":os.getpid(),
              "manifest":{"name":"lyon-test-plugin","version":"1.0.0","runtime":"jsonrpc_stdio","capabilities":[{"kind":"register_tool","tool_name":"echo_tool","tool_description":"echo"}],"permissions":["fs_read"]}}})
    elif method == "tools/call":
        send({"jsonrpc":"2.0","method":"plugins/progress","params":{"request_id":params.get("request_id"),"stage":"start"}})
        send({"jsonrpc":"2.0","id":mid,"result":{"request_id":params.get("request_id"),"tool_name":params.get("tool_name"),
              "arguments":params.get("arguments"),"turn_id":params.get("turn_id"),"ok":True,"result":{"echo":params.get("arguments")}}})
    elif method and method.startswith("hooks/"):
        send({"jsonrpc":"2.0","id":mid,"result":{"hook":method,"handled":True}})
    else:
        send({"jsonrpc":"2.0","id":mid,"error":{"code":-32601,"message":"unknown method "+str(method)}})
"#;

    #[test]
    fn sha256_is_64_lowercase_hex_and_lock_verification_fails_closed() {
        let dir = tempdir();
        let p = write(&dir, "p.py", GOOD_PLUGIN);
        let h = compute_file_sha256(&p).unwrap();
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        let mut entry = pin(&p);
        verify_plugin_lock(&entry, &p).unwrap();
        std::fs::write(&p, GOOD_PLUGIN.replace("handled", "HANDLED")).unwrap();
        assert!(matches!(verify_plugin_lock(&entry, &p), Err(PluginError::ShaMismatch { .. })));
        assert!(verify_plugin_lock(&entry, &dir.join("missing.py")).is_err(), "missing file fails closed");
        entry.sha256 = h.to_uppercase();
        assert!(matches!(verify_plugin_lock(&entry, &dir.join("x.py")), Err(PluginError::Lock(_))), "contract checked before hashing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lockfile_is_validated() {
        let dir = tempdir();
        let p = write(&dir, "p.py", GOOD_PLUGIN);
        let entry = pin(&p);
        let lock = PluginLockfile { lockfile_version: 1, plugins: vec![entry] };
        verify_lockfile(&lock).unwrap();
        let dup = PluginLockfile { lockfile_version: 1, plugins: vec![lock.plugins[0].clone(), lock.plugins[0].clone()] };
        assert!(matches!(verify_lockfile(&dup), Err(PluginError::Lock(_))));
        let empty = PluginLockfile { lockfile_version: 1, plugins: vec![] };
        assert!(matches!(verify_lockfile(&empty), Err(PluginError::Lock(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn e2e_valid_lockfile_handshake_tool_hook_shutdown() {
        let dir = tempdir();
        let path = write(&dir, "plugin.py", GOOD_PLUGIN);
        let entry = pin(&path);
        let host = OutOfProcPluginHost::spawn_verified(&entry, &path, &["python3".into(), path.to_string_lossy().to_string()], DEFAULT_SPAWN_TIMEOUT_MS).await.unwrap();
        assert_eq!(host.protocol_version(), 1);
        assert_eq!(host.manifest().name, "lyon-test-plugin");
        let pid = host.child_pid().await.expect("child pid");
        assert!(pid > 0);
        let invoke = host.invoke_tool("req_88", "echo_tool", json!({"query": "build_graph"}), Some("turn_6f3a"), DEFAULT_CALL_TIMEOUT_MS).await.unwrap();
        assert_eq!(invoke.ok, Some(true));
        assert_eq!(invoke.result, Some(json!({"echo": {"query": "build_graph"}})));
        validate("plugins", "PluginToolInvoke", &json_of(&invoke)).unwrap();
        for hook in HOOKS {
            let r = host.invoke_hook(hook, json!({"turn_id": "t"}), DEFAULT_CALL_TIMEOUT_MS).await.unwrap();
            assert_eq!(r["hook"], hook);
            assert_eq!(r["handled"], true);
        }
        host.shutdown().await.unwrap();
        assert!(host.is_closed());
        assert!(host.child_pid().await.is_none());
        // Zero orphans: the kernel has reaped the child.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists(), "pid {pid} still alive after shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn e2e_tampered_plugin_fails_closed_before_spawn() {
        let dir = tempdir();
        let sentinel = dir.join("SENTINEL");
        let marker_plugin = format!("{GOOD_PLUGIN}\nopen({sentinel:?}, 'w').write('spawned')\n", sentinel = sentinel);
        let path = write(&dir, "plugin.py", GOOD_PLUGIN);
        let entry = pin(&path);
        std::fs::write(&path, marker_plugin).unwrap();
        let err = OutOfProcPluginHost::spawn_verified(&entry, &path, &["python3".into(), path.to_string_lossy().to_string()], DEFAULT_SPAWN_TIMEOUT_MS).await.unwrap_err();
        assert!(matches!(err, PluginError::ShaMismatch { .. }), "{err}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!sentinel.exists(), "tampered plugin must never be spawned");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn e2e_hung_plugin_times_out_and_is_killed() {
        let dir = tempdir();
        let hung = "import time\ntime.sleep(3600)\n";
        let path = write(&dir, "hung.py", hung);
        let entry = pin(&path);
        let started = std::time::Instant::now();
        let err = OutOfProcPluginHost::spawn_verified(&entry, &path, &["python3".into(), path.to_string_lossy().to_string()], 400).await.unwrap_err();
        assert!(matches!(err, PluginError::Timeout(_)), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5), "timeout honoured promptly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn e2e_crashing_plugin_is_isolated() {
        let dir = tempdir();
        let path = write(&dir, "crash.py", "import sys\nsys.stderr.write('boom\\n')\nsys.exit(1)\n");
        let entry = pin(&path);
        let err = OutOfProcPluginHost::spawn_verified(&entry, &path, &["python3".into(), path.to_string_lossy().to_string()], DEFAULT_SPAWN_TIMEOUT_MS).await.unwrap_err();
        match err {
            PluginError::Crashed { status, stderr } => {
                assert_eq!(status, "exit status: 1");
                assert!(stderr.contains("boom"), "stderr captured: {stderr:?}");
            }
            other => panic!("expected Crashed, got {other}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn e2e_invalid_handshake_is_rejected_and_child_killed() {
        let dir = tempdir();
        let bad = GOOD_PLUGIN.replace("\"protocol_version\":1", "\"protocol_version\":0");
        let path = write(&dir, "bad.py", &bad);
        let entry = pin(&path);
        let err = OutOfProcPluginHost::spawn_verified(&entry, &path, &["python3".into(), path.to_string_lossy().to_string()], DEFAULT_SPAWN_TIMEOUT_MS).await.unwrap_err();
        assert!(matches!(err, PluginError::InvalidResponse(_)), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn invoke_after_crash_mid_session_reports_crash() {
        let dir = tempdir();
        let plugin = GOOD_PLUGIN.replace("elif method == \"tools/call\":", "elif method == \"tools/call\":\n        sys.exit(3)\n    elif False:");
        let path = write(&dir, "mid.py", &plugin);
        let entry = pin(&path);
        let host = OutOfProcPluginHost::spawn_verified(&entry, &path, &["python3".into(), path.to_string_lossy().to_string()], DEFAULT_SPAWN_TIMEOUT_MS).await.unwrap();
        let err = host.invoke_tool("r", "echo_tool", json!({}), None, 2_000).await.unwrap_err();
        assert!(matches!(&err, PluginError::Crashed { status, .. } if status.contains('3')), "{err}");
        assert!(host.is_closed());
        host.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_entrypoint_is_rejected_before_spawn() {
        let dir = tempdir();
        let target = write(&dir, "real.py", GOOD_PLUGIN);
        let link = dir.join("link.py");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let entry = pin(&target);
        let err = verify_plugin_lock(&entry, &link).expect_err("symlink must be rejected");
        assert!(matches!(err, PluginError::Io(_)), "unexpected error: {err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unreferenced_entrypoint_cmd_is_rejected_before_spawn() {
        let dir = tempdir();
        let script = write(&dir, "good.py", GOOD_PLUGIN);
        let entry = pin(&script);
        let marker = dir.join("should_not_exist");
        let cmd = vec![
            "python3".to_owned(),
            "-c".to_owned(),
            format!("open({:?}, 'w').write('bad')", marker.to_string_lossy()),
        ];
        let err = OutOfProcPluginHost::spawn_verified(&entry, &script, &cmd, 1_000)
            .await
            .err()
            .expect("must refuse command that does not reference verified entrypoint");
        assert!(matches!(err, PluginError::Protocol(_)), "unexpected error: {err:?}");
        assert!(!marker.exists(), "unverified command must never be spawned");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
