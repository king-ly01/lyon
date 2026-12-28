//! Lazy `lyon-desktopd` lifecycle manager: zero startup cost, hardened process spawning,
//! Unix `-pgid` + Windows `CREATE_SUSPENDED` Job Object containment, and retryable confirmed reap.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

use crate::ipc::{default_ipc_path, DesktopIpcClient};
use crate::wire::{DesktopMethod, DesktopRpcRequest, DesktopRpcResponse, SafetyContext};

const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "XDG_RUNTIME_DIR",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SYSTEMROOT",
    "COMSPEC",
];

#[derive(Debug, Clone)]
pub struct DesktopClientConfig {
    pub socket_path: PathBuf,
    pub binary_path: Option<PathBuf>,
    /// Native backend is default (`false`). Simulated backend is strictly opt-in (`true`) for tests/headless CI.
    pub simulated: bool,
    /// Whether to lazily auto-spawn `lyon-desktopd` if the socket is not yet listening.
    pub auto_spawn: bool,
    pub rpc_timeout: Duration,
    pub spawn_timeout: Duration,
}

impl Default for DesktopClientConfig {
    fn default() -> Self {
        let socket_path = std::env::var("LYON_DESKTOPD_SOCKET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_ipc_path);
        let binary_path = std::env::var("LYON_DESKTOPD_BIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);
        Self {
            socket_path,
            binary_path,
            simulated: false,
            auto_spawn: true,
            rpc_timeout: Duration::from_secs(5),
            spawn_timeout: Duration::from_secs(4),
        }
    }
}

impl DesktopClientConfig {
    /// Connects to an already-running daemon at `socket_path` without spawning a child.
    pub fn connect_only(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            auto_spawn: false,
            ..Self::default()
        }
    }

    /// Explicit simulated opt-in for deterministic headless tests.
    pub fn simulated(socket_path: impl Into<PathBuf>, binary_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            binary_path: Some(binary_path.into()),
            simulated: true,
            auto_spawn: true,
            ..Self::default()
        }
    }
}


#[cfg(any(windows, test))]
pub(crate) fn is_valid_windows_pe(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut dos = [0u8; 64];
    if f.read_exact(&mut dos).is_err() || &dos[0..2] != b"MZ" {
        return false;
    }
    let off = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]) as u64;
    if off < 64 || off > 16 * 1024 * 1024 || f.seek(SeekFrom::Start(off)).is_err() {
        return false;
    }
    let mut sig = [0u8; 4];
    f.read_exact(&mut sig).is_ok() && &sig == b"PE\0\0"
}

/// Validates that `path` is a canonical non-symlink executable regular file safe to launch.
pub fn validate_desktopd_binary(path: &Path) -> io::Result<PathBuf> {
    let lmeta = std::fs::symlink_metadata(path)?;
    if lmeta.file_type().is_symlink() || !lmeta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing symlink or non-regular lyon-desktopd binary: {}", path.display()),
        ));
    }
    let canon = std::fs::canonicalize(path)?;
    let meta = std::fs::symlink_metadata(&canon)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("canonical lyon-desktopd binary is not a regular file: {}", canon.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = meta.permissions().mode();
        let me = crate::ipc::current_uid();
        let my_gid = unsafe { libc::getegid() };
        let owner_ok = meta.uid() == me || meta.uid() == 0;
        let group_write_unsafe = (mode & 0o020) != 0 && meta.gid() != my_gid;
        if !owner_ok || (mode & 0o111) == 0 || (mode & 0o002) != 0 || group_write_unsafe {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("unsafe lyon-desktopd ownership/permissions (uid={}, mode={:o}) on {}", meta.uid(), mode & 0o777, canon.display()),
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing reparse-point lyon-desktopd binary: {}", canon.display()),
            ));
        }
        let is_exe = canon
            .extension()
            .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("exe"));
        if !is_exe || !is_valid_windows_pe(&canon) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("lyon-desktopd must be a valid .exe PE binary on Windows: {}", canon.display()),
            ));
        }
    }
    Ok(canon)
}

/// Resolves the `lyon-desktopd` binary from explicit path, `LYON_DESKTOPD_BIN`, sibling of `current_exe()`,
/// or well-known local install paths (NEVER invoking a shell or unvalidated relative path).
pub fn resolve_desktopd_binary(explicit: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(p) = explicit {
        return validate_desktopd_binary(p);
    }
    let mut candidates = Vec::<PathBuf>::new();
    let bin_name = if cfg!(windows) {
        "lyon-desktopd.exe"
    } else {
        "lyon-desktopd"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(bin_name));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            candidates.push(PathBuf::from(&home).join(".local/bin").join(bin_name));
        }
    }
    #[cfg(unix)]
    {
        candidates.push(PathBuf::from("/usr/local/bin").join(bin_name));
    }
    for cand in candidates {
        if cand.exists() {
            if let Ok(valid) = validate_desktopd_binary(&cand) {
                return Ok(valid);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "lyon-desktopd binary not found (set LYON_DESKTOPD_BIN or install next to lyon)",
    ))
}

#[cfg(unix)]
fn ensure_private_socket_parent(socket_path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let parent = socket_path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "socket path has no parent directory")
    })?;
    let me = crate::ipc::current_uid();
    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing symlink or non-directory socket parent: {}", parent.display()),
                ));
            }
            if meta.uid() != me || (meta.permissions().mode() & 0o077) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("socket parent {} must be owner-only (0700)", parent.display()),
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true).mode(0o700);
            b.create(parent)
        }
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
struct WinJobGuard {
    handle: *mut core::ffi::c_void,
}

#[cfg(windows)]
unsafe impl Send for WinJobGuard {}
#[cfg(windows)]
unsafe impl Sync for WinJobGuard {}

#[cfg(windows)]
impl WinJobGuard {
    fn attach(child: &Child) -> io::Result<Self> {
        #[repr(C)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }
        #[repr(C)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }
        #[repr(C)]
        struct JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateJobObjectW(attrs: *mut core::ffi::c_void, name: *const u16) -> *mut core::ffi::c_void;
            fn SetInformationJobObject(job: *mut core::ffi::c_void, class: u32, info: *const core::ffi::c_void, len: u32) -> i32;
            fn AssignProcessToJobObject(job: *mut core::ffi::c_void, proc_handle: *mut core::ffi::c_void) -> i32;
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }
        const CLASS_EXTENDED: u32 = 9;
        const KILL_ON_JOB_CLOSE: u32 = 0x2000;
        let raw_proc = child
            .raw_handle()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "missing Windows child handle"))?;
        unsafe {
            let job = CreateJobObjectW(core::ptr::null_mut(), core::ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info: JobObjectExtendedLimitInformation = core::mem::zeroed();
            info.basic_limit_information.limit_flags = KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                CLASS_EXTENDED,
                (&info as *const JobObjectExtendedLimitInformation).cast(),
                core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            ) == 0
            {
                let err = io::Error::last_os_error();
                let _ = CloseHandle(job);
                return Err(err);
            }
            if AssignProcessToJobObject(job, raw_proc) == 0 {
                let err = io::Error::last_os_error();
                let _ = CloseHandle(job);
                return Err(err);
            }
            Ok(Self { handle: job })
        }
    }

    fn resume_process_threads(pid: u32) -> io::Result<()> {
        #[repr(C)]
        struct ThreadEntry32 {
            dw_size: u32,
            cnt_usage: u32,
            th32_thread_id: u32,
            th32_owner_process_id: u32,
            tp_base_pri: i32,
            tp_delta_pri: i32,
            dw_flags: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateToolhelp32Snapshot(flags: u32, th32_process_id: u32) -> *mut core::ffi::c_void;
            fn Thread32First(snapshot: *mut core::ffi::c_void, entry: *mut ThreadEntry32) -> i32;
            fn Thread32Next(snapshot: *mut core::ffi::c_void, entry: *mut ThreadEntry32) -> i32;
            fn OpenThread(desired_access: u32, inherit_handle: i32, thread_id: u32) -> *mut core::ffi::c_void;
            fn ResumeThread(thread_handle: *mut core::ffi::c_void) -> u32;
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }
        const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
        const THREAD_SUSPEND_RESUME: u32 = 0x0002;
        const INVALID_HANDLE_VALUE: *mut core::ffi::c_void = (-1isize) as *mut core::ffi::c_void;
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap.is_null() || snap == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry: ThreadEntry32 = core::mem::zeroed();
            entry.dw_size = core::mem::size_of::<ThreadEntry32>() as u32;
            let mut resumed = 0usize;
            if Thread32First(snap, &mut entry) != 0 {
                loop {
                    if entry.th32_owner_process_id == pid {
                        let th = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id);
                        if !th.is_null() {
                            let prev = ResumeThread(th);
                            let _ = CloseHandle(th);
                            if prev != u32::MAX {
                                resumed += 1;
                            }
                        }
                    }
                    if Thread32Next(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
            if resumed == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("failed to resume suspended primary thread for pid {pid}"),
                ));
            }
            Ok(())
        }
    }

    fn terminate_and_close(&mut self) -> io::Result<()> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn TerminateJobObject(job: *mut core::ffi::c_void, exit_code: u32) -> i32;
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }
        if !self.handle.is_null() {
            let h = self.handle;
            self.handle = core::ptr::null_mut();
            unsafe {
                let _ = TerminateJobObject(h, 1);
                if CloseHandle(h) == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for WinJobGuard {
    fn drop(&mut self) {
        let _ = self.terminate_and_close();
    }
}

#[cfg(unix)]
fn signal_pgid(pgid: u32, sig: i32) -> io::Result<()> {
    let p = i32::try_from(pgid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid pgid {pgid}")))?;
    if p <= 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid pgid {pgid}")));
    }
    // SAFETY: negative pid signals the isolated process group created via `process_group(0)`.
    let rc = unsafe { libc::kill(-p, sig) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(err)
    }
}

async fn kill_and_reap(child: &mut Child, pgid: Option<u32>, reap_budget: Duration) -> io::Result<()> {
    let mut first_err: Option<io::Error> = None;
    #[cfg(unix)]
    if let Some(pg) = pgid.or_else(|| child.id()) {
        let _ = signal_pgid(pg, libc::SIGTERM);
        if timeout(Duration::from_millis(250), child.wait()).await.is_ok_and(|r| r.is_ok()) {
            let _ = signal_pgid(pg, libc::SIGKILL);
            return Ok(());
        }
        if let Err(e) = signal_pgid(pg, libc::SIGKILL) {
            first_err = Some(e);
        }
    }
    #[cfg(not(unix))]
    let _ = pgid;

    let _ = child.start_kill();
    if reap_budget.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "lyon-desktopd reap timed out after SIGKILL",
        ));
    }
    match timeout(reap_budget, child.wait()).await {
        Ok(Ok(_)) => {
            if let Some(e) = first_err {
                Err(e)
            } else {
                Ok(())
            }
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "lyon-desktopd reap timed out after SIGKILL",
        )),
    }
}

/// Lazy-connecting, lazy-spawning client to `lyon-desktopd` with zero idle overhead.
pub struct ManagedDesktopClient {
    config: DesktopClientConfig,
    ipc: Mutex<Option<DesktopIpcClient>>,
    child: Mutex<Option<Child>>,
    #[cfg(unix)]
    pgid: AtomicU32,
    #[cfg(windows)]
    job: Mutex<Option<WinJobGuard>>,
    spawned_by_us: AtomicBool,
}

impl ManagedDesktopClient {
    /// Creates a lazy handle. Performs ZERO I/O and spawns ZERO processes until the first RPC.
    pub fn new(config: DesktopClientConfig) -> Self {
        Self {
            config,
            ipc: Mutex::new(None),
            child: Mutex::new(None),
            #[cfg(unix)]
            pgid: AtomicU32::new(0),
            #[cfg(windows)]
            job: Mutex::new(None),
            spawned_by_us: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> &DesktopClientConfig {
        &self.config
    }

    /// Returns true if this client has lazily spawned a managed `lyon-desktopd` child process.
    pub fn has_spawned_daemon(&self) -> bool {
        self.spawned_by_us.load(Ordering::Acquire)
    }

    #[cfg(unix)]
    pub fn armed_pgid(&self) -> Option<u32> {
        let v = self.pgid.load(Ordering::Acquire);
        (v != 0).then_some(v)
    }

    #[cfg(unix)]
    fn disarm_pgid(&self) {
        self.pgid.store(0, Ordering::Release);
    }

    pub async fn daemon_pid(&self) -> Option<u32> {
        self.child.lock().await.as_ref().and_then(|c| c.id())
    }

    /// Lazily connects to `lyon-desktopd`, auto-spawning it ONLY on first use if configured.
    pub async fn ensure_connected(&self) -> io::Result<()> {
        let mut ipc_guard = self.ipc.lock().await;
        if ipc_guard.is_some() {
            return Ok(());
        }
        match DesktopIpcClient::connect(&self.config.socket_path).await {
            Ok(client) => {
                *ipc_guard = Some(client);
                return Ok(());
            }
            Err(_) if self.config.auto_spawn => {}
            Err(e) => return Err(e),
        }

        // Lazy spawn `lyon-desktopd --socket <path> [--simulate]`
        let bin = resolve_desktopd_binary(self.config.binary_path.as_deref())?;
        #[cfg(unix)]
        ensure_private_socket_parent(&self.config.socket_path)?;

        let mut cmd = Command::new(&bin);
        cmd.arg("--socket")
            .arg(&self.config.socket_path)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if self.config.simulated {
            cmd.arg("--simulate");
        }
        for key in ENV_ALLOWLIST {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_SUSPENDED: u32 = 0x0000_0004;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }

        #[cfg_attr(unix, allow(unused_mut))]
        let mut child = cmd.spawn()?;
        #[cfg(unix)]
        let spawned_pid = child.id().unwrap_or(0);

        #[cfg(windows)]
        let win_job = {
            let pid = child
                .id()
                .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "missing Windows daemon pid"))?;
            let mut job = match WinJobGuard::attach(&child) {
                Ok(j) => j,
                Err(e) => {
                    let _ = kill_and_reap(&mut child, None, Duration::from_secs(2)).await;
                    return Err(e);
                }
            };
            if let Err(e) = WinJobGuard::resume_process_threads(pid) {
                let _ = job.terminate_and_close();
                let _ = kill_and_reap(&mut child, None, Duration::from_secs(2)).await;
                return Err(e);
            }
            job
        };

        {
            *self.child.lock().await = Some(child);
            #[cfg(unix)]
            self.pgid.store(spawned_pid, Ordering::Release);
            #[cfg(windows)]
            {
                *self.job.lock().await = Some(win_job);
            }
            self.spawned_by_us.store(true, Ordering::Release);
        }

        // Poll until local IPC socket accepts connections + passes peer_cred + answers Health
        let deadline = Instant::now() + self.config.spawn_timeout;
        let mut last_err = io::Error::new(io::ErrorKind::TimedOut, "lyon-desktopd did not become ready");
        while Instant::now() < deadline {
            // Fail fast if daemon exited prematurely.
            if let Some(ch) = self.child.lock().await.as_mut() {
                if let Ok(Some(st)) = ch.try_wait() {
                    last_err = io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("lyon-desktopd exited prematurely ({st})"),
                    );
                    break;
                }
            }
            match DesktopIpcClient::connect(&self.config.socket_path).await {
                Ok(client) => {
                    let req = DesktopRpcRequest::new(
                        client.alloc_id(),
                        DesktopMethod::Health,
                        serde_json::json!({}),
                        SafetyContext::default(),
                    );
                    match client.call_timeout(&req, Duration::from_millis(500)).await {
                        Ok(resp) if resp.ok => {
                            *ipc_guard = Some(client);
                            return Ok(());
                        }
                        Ok(resp) => {
                            last_err = io::Error::new(
                                io::ErrorKind::Other,
                                format!("lyon-desktopd health check rejected: {:?}", resp.error),
                            );
                        }
                        Err(e) => last_err = e,
                    }
                }
                Err(e) => last_err = e,
            }
            sleep(Duration::from_millis(15)).await;
        }

        drop(ipc_guard);
        let cleanup_res = self.shutdown().await;
        if let Err(ce) = cleanup_res {
            Err(io::Error::new(
                last_err.kind(),
                format!("{last_err}; daemon cleanup failed: {ce}"),
            ))
        } else {
            Err(last_err)
        }
    }

    /// Executes a raw RPC against `lyon-desktopd` (lazily connecting/spawning first).
    pub async fn call_raw(
        &self,
        method: DesktopMethod,
        params: serde_json::Value,
        safety_context: SafetyContext,
    ) -> io::Result<DesktopRpcResponse> {
        self.ensure_connected().await?;
        let guard = self.ipc.lock().await;
        let client = guard.as_ref().expect("ensure_connected guarantees ipc");
        let req = DesktopRpcRequest::new(client.alloc_id(), method, params, safety_context);
        client.call_timeout(&req, self.config.rpc_timeout).await
    }

    /// Cleanly terminates any managed `lyon-desktopd` daemon, confirms reap before disarming
    /// `child`/`pgid`, and removes our private socket file. Safe to retry if reap fails.
    pub async fn shutdown(&self) -> io::Result<()> {
        if let Some(client) = self.ipc.lock().await.take() {
            client.close().await;
        }
        let mut errors = Vec::<String>::new();

        #[cfg(windows)]
        if let Some(mut job) = self.job.lock().await.take() {
            if let Err(e) = job.terminate_and_close() {
                errors.push(e.to_string());
            }
        }

        {
            let mut child_guard = self.child.lock().await;
            #[cfg(unix)]
            let pgid_opt = self.armed_pgid();
            #[cfg(not(unix))]
            let pgid_opt: Option<u32> = None;

            if let Some(child) = child_guard.as_mut() {
                match kill_and_reap(child, pgid_opt, Duration::from_secs(2)).await {
                    Ok(()) => {
                        *child_guard = None;
                        #[cfg(unix)]
                        self.disarm_pgid();
                    }
                    Err(e) => errors.push(e.to_string()),
                }
            } else {
                #[cfg(unix)]
                if let Some(pg) = pgid_opt {
                    match signal_pgid(pg, libc::SIGKILL) {
                        Ok(()) => self.disarm_pgid(),
                        Err(e) => errors.push(e.to_string()),
                    }
                }
            }
        }

        if self.spawned_by_us.load(Ordering::Acquire) {
            #[cfg(unix)]
            if self.armed_pgid().is_none() {
                let _ = std::fs::remove_file(&self.config.socket_path);
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::Other, errors.join("; ")))
        }
    }
}

impl Drop for ManagedDesktopClient {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let pg = self.pgid.swap(0, Ordering::AcqRel);
            if pg != 0 {
                let _ = signal_pgid(pg, libc::SIGKILL);
            }
        }
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.start_kill();
            }
        }
        if self.spawned_by_us.load(Ordering::Acquire) {
            #[cfg(unix)]
            let _ = std::fs::remove_file(&self.config.socket_path);
        }
    }
}
