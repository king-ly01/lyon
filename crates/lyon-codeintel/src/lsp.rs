use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(unix)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lyon_contracts::codeintel::{
    CodeIntelAction, CodeIntelRequest, CodeIntelResponse, LspDiagnostic, LspLocation, LspPosition,
    LspRange, SymbolInfo,
};
use lyon_contracts::validate::codeintel_rules as validate_ci;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex, Notify};
use tokio::time::timeout_at;

use crate::repomap::SourceLang;
use crate::uri::{path_to_file_uri, read_confined_file_bytes, resolve_confined_path};

pub const MAX_DIAGNOSTICS_BUDGET_MS: u32 = 300;
const MAX_LSP_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_TOTAL_HEADER_BYTES: usize = 16 * 1024;

const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "GOPATH",
    "GOROOT",
    "NODE_PATH",
    "PYTHONPATH",
    "VIRTUAL_ENV",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "SystemRoot",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
];

#[derive(Debug, Clone)]
pub struct LspServerSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl LspServerSpec {
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LspPoolConfig {
    pub idle_timeout: Duration,
    pub request_timeout: Duration,
    pub initialize_timeout: Duration,
    pub default_diagnostics_budget_ms: u32,
    pub overrides: HashMap<String, LspServerSpec>,
}

impl Default for LspPoolConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(300),
            request_timeout: Duration::from_secs(5),
            initialize_timeout: Duration::from_secs(5),
            default_diagnostics_budget_ms: MAX_DIAGNOSTICS_BUDGET_MS,
            overrides: HashMap::new(),
        }
    }
}

impl LspPoolConfig {
    pub fn with_override(mut self, language_id: impl Into<String>, spec: LspServerSpec) -> Self {
        self.overrides.insert(language_id.into(), spec);
        self
    }

    pub fn spec_for_lang(&self, lang: SourceLang) -> LspServerSpec {
        if let Some(spec) = self.overrides.get(lang.lsp_language_id()) {
            return spec.clone();
        }
        match lang {
            SourceLang::Rust => LspServerSpec::new("rust-analyzer", vec![]),
            SourceLang::Go => LspServerSpec::new("gopls", vec![]),
            SourceLang::TypeScript => {
                LspServerSpec::new("typescript-language-server", vec!["--stdio".into()])
            }
            SourceLang::Python => LspServerSpec::new("pyright-langserver", vec!["--stdio".into()]),
            SourceLang::CCpp => LspServerSpec::new("clangd", vec![]),
        }
    }
}

// ===========================================================================
// Executable Trust Validation (Unix + Windows, matching P2 R5 Astra security bar)
// ===========================================================================

#[cfg(unix)]
fn check_unix_file_trust(path: &Path, require_exec: bool) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)?;
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let uid = meta.uid();
    if uid != 0 && uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("untrusted owner uid={uid} on {}", path.display()),
        ));
    }
    let mode = meta.mode();
    if (mode & 0o002) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("world-writable path rejected: {}", path.display()),
        ));
    }
    if require_exec && (mode & 0o111) == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("non-executable LSP server binary: {}", path.display()),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn verify_windows_pe(path: &Path) -> io::Result<()> {
    use std::io::Read;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    if !matches!(ext.as_deref(), Some("exe" | "cmd" | "bat")) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unsupported Windows LSP executable extension: {}", path.display()),
        ));
    }
    if ext.as_deref() == Some("exe") {
        let mut f = std::fs::File::open(path)?;
        let mut header = [0u8; 64];
        f.read_exact(&mut header)?;
        if &header[0..2] != b"MZ" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid Windows PE MZ header on LSP binary",
            ));
        }
        let pe_off = u32::from_le_bytes([header[60], header[61], header[62], header[63]]) as u64;
        use std::io::{Seek, SeekFrom};
        f.seek(SeekFrom::Start(pe_off))?;
        let mut sig = [0u8; 4];
        f.read_exact(&mut sig)?;
        if &sig != b"PE\0\0" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid Windows PE signature on LSP binary",
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn verify_windows_owner_and_dacl(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[repr(C)]
    struct AclSizeInformation {
        ace_count: u32,
        acl_bytes_in_use: u32,
        acl_bytes_free: u32,
    }
    #[repr(C)]
    struct AceHeader {
        ace_type: u8,
        ace_flags: u8,
        ace_size: u16,
    }
    #[repr(C)]
    struct AccessAllowedAce {
        header: AceHeader,
        mask: u32,
        sid_start: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        fn LocalFree(hmem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut core::ffi::c_void,
            desired_access: u32,
            token_handle: *mut *mut core::ffi::c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut core::ffi::c_void,
            token_info_class: u32,
            token_info: *mut core::ffi::c_void,
            token_info_len: u32,
            return_len: *mut u32,
        ) -> i32;
        fn GetNamedSecurityInfoW(
            object_name: *const u16,
            object_type: u32,
            security_info: u32,
            ppsid_owner: *mut *mut core::ffi::c_void,
            ppsid_group: *mut *mut core::ffi::c_void,
            pp_dacl: *mut *mut core::ffi::c_void,
            pp_sacl: *mut *mut core::ffi::c_void,
            pp_security_descriptor: *mut *mut core::ffi::c_void,
        ) -> u32;
        fn EqualSid(sid1: *mut core::ffi::c_void, sid2: *mut core::ffi::c_void) -> i32;
        fn IsWellKnownSid(sid: *mut core::ffi::c_void, well_known_sid_type: u32) -> i32;
        fn GetAclInformation(
            acl: *mut core::ffi::c_void,
            acl_info: *mut core::ffi::c_void,
            acl_info_len: u32,
            acl_info_class: u32,
        ) -> i32;
        fn GetAce(acl: *mut core::ffi::c_void, ace_index: u32, ace: *mut *mut core::ffi::c_void) -> i32;
    }

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER: u32 = 1;
    const SE_FILE_OBJECT: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const ACL_SIZE_INFORMATION: u32 = 2;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    const ACCESS_DENIED_OBJECT_ACE_TYPE: u8 = 6;
    const WIN_LOCAL_SYSTEM_SID: u32 = 22;
    const WIN_BUILTIN_ADMINISTRATORS_SID: u32 = 26;
    const WRITE_DANGEROUS_MASK: u32 = 0x0000_0002
        | 0x0000_0004
        | 0x0000_0040
        | 0x0001_0000
        | 0x0004_0000
        | 0x0008_0000
        | 0x1000_0000
        | 0x4000_0000;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let mut token: *mut core::ffi::c_void = core::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "OpenProcessToken failed while verifying Windows LSP trust",
            ));
        }
        let mut needed: u32 = 0;
        let _ = GetTokenInformation(token, TOKEN_USER, core::ptr::null_mut(), 0, &mut needed);
        let word_size = core::mem::size_of::<usize>();
        let word_len = (needed as usize).max(64).div_ceil(word_size);
        let mut buf: Vec<usize> = vec![0usize; word_len];
        let buf_bytes = u32::try_from(buf.len() * word_size).unwrap_or(u32::MAX);
        if GetTokenInformation(token, TOKEN_USER, buf.as_mut_ptr().cast(), buf_bytes, &mut needed)
            == 0
            || (needed as usize) < core::mem::size_of::<*mut core::ffi::c_void>()
        {
            let _ = CloseHandle(token);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "GetTokenInformation(TokenUser) failed",
            ));
        }
        let current_user_sid = *(buf.as_ptr() as *const *mut core::ffi::c_void);
        if current_user_sid.is_null() {
            let _ = CloseHandle(token);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "GetTokenInformation(TokenUser) returned null SID",
            ));
        }

        let mut owner_sid: *mut core::ffi::c_void = core::ptr::null_mut();
        let mut dacl: *mut core::ffi::c_void = core::ptr::null_mut();
        let mut sd: *mut core::ffi::c_void = core::ptr::null_mut();
        let status = GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner_sid,
            core::ptr::null_mut(),
            &mut dacl,
            core::ptr::null_mut(),
            &mut sd,
        );
        if status != 0 {
            let _ = CloseHandle(token);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("GetNamedSecurityInfoW failed ({status}) on {}", path.display()),
            ));
        }

        let is_trusted_sid = |sid: *mut core::ffi::c_void| -> bool {
            !sid.is_null()
                && (EqualSid(sid, current_user_sid) != 0
                    || IsWellKnownSid(sid, WIN_LOCAL_SYSTEM_SID) != 0
                    || IsWellKnownSid(sid, WIN_BUILTIN_ADMINISTRATORS_SID) != 0)
        };
        let owner_trusted = is_trusted_sid(owner_sid);
        let mut dacl_safe = !dacl.is_null();
        if dacl_safe {
            let mut size_info = AclSizeInformation {
                ace_count: 0,
                acl_bytes_in_use: 0,
                acl_bytes_free: 0,
            };
            if GetAclInformation(
                dacl,
                (&mut size_info as *mut AclSizeInformation).cast(),
                core::mem::size_of::<AclSizeInformation>() as u32,
                ACL_SIZE_INFORMATION,
            ) == 0
            {
                dacl_safe = false;
            } else {
                for idx in 0..size_info.ace_count {
                    let mut ace_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
                    if GetAce(dacl, idx, &mut ace_ptr) == 0 || ace_ptr.is_null() {
                        dacl_safe = false;
                        break;
                    }
                    let hdr = &*(ace_ptr as *const AceHeader);
                    match hdr.ace_type {
                        ACCESS_ALLOWED_ACE_TYPE => {
                            let ace = &*(ace_ptr as *const AccessAllowedAce);
                            let sid_ptr = (&ace.sid_start as *const u32) as *mut core::ffi::c_void;
                            if !is_trusted_sid(sid_ptr) && (ace.mask & WRITE_DANGEROUS_MASK) != 0 {
                                dacl_safe = false;
                                break;
                            }
                        }
                        ACCESS_DENIED_ACE_TYPE | ACCESS_DENIED_OBJECT_ACE_TYPE => {}
                        _ => {
                            dacl_safe = false;
                            break;
                        }
                    }
                }
            }
        }
        let _ = LocalFree(sd);
        let _ = CloseHandle(token);
        if !owner_trusted || !dacl_safe {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Windows LSP binary/dir trust failed on {}", path.display()),
            ));
        }
        Ok(())
    }
}

/// Resolves and validates an LSP server binary path with trusted ownership & safe permissions.
pub fn validate_lsp_binary(program: &Path) -> io::Result<PathBuf> {
    let candidate = if program.components().count() == 1 && !program.is_absolute() {
        let path_env = std::env::var_os("PATH").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("LSP server `{}` not found (PATH unset)", program.display()),
            )
        })?;
        let mut found = None;
        for dir in std::env::split_paths(&path_env) {
            let p = dir.join(program);
            if p.exists() {
                found = Some(p);
                break;
            }
            #[cfg(windows)]
            {
                let exe = dir.join(format!("{}.exe", program.display()));
                if exe.exists() {
                    found = Some(exe);
                    break;
                }
            }
        }
        found.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("LSP server `{}` not found on PATH", program.display()),
            )
        })?
    } else {
        program.to_path_buf()
    };

    // Validate symlink entry itself (if any) before canonicalization so untrusted symlinks fail closed.
    #[cfg(unix)]
    {
        check_unix_file_trust(&candidate, false)?;
        if let Some(parent) = candidate.parent() {
            check_unix_file_trust(parent, false)?;
        }
    }

    let canon = std::fs::canonicalize(&candidate)?;
    let meta = std::fs::symlink_metadata(&canon)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("LSP binary is not a regular file: {}", canon.display()),
        ));
    }

    #[cfg(unix)]
    {
        check_unix_file_trust(&canon, true)?;
        if let Some(parent) = canon.parent() {
            check_unix_file_trust(parent, false)?;
        }
    }

    #[cfg(windows)]
    {
        verify_windows_pe(&canon)?;
        verify_windows_owner_and_dacl(&canon)?;
        if let Some(parent) = canon.parent() {
            verify_windows_owner_and_dacl(parent)?;
        }
    }

    Ok(canon)
}

// ===========================================================================
// OS Process Group / Windows Job Object Cleanup
// ===========================================================================

#[cfg(unix)]
fn signal_pgid(pgid: u32, sig: i32) -> io::Result<()> {
    let p = i32::try_from(pgid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid pgid {pgid}")))?;
    if p <= 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid pgid {pgid}")));
    }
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
        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
        let proc_handle = child
            .raw_handle()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "missing Windows child handle"))?;
        unsafe {
            let job = CreateJobObjectW(core::ptr::null_mut(), core::ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info: JobObjectExtendedLimitInformation = core::mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&info as *const JobObjectExtendedLimitInformation).cast(),
                core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            ) == 0
                || AssignProcessToJobObject(job, proc_handle.cast()) == 0
            {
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
            fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut core::ffi::c_void;
            fn Thread32First(snap: *mut core::ffi::c_void, te: *mut ThreadEntry32) -> i32;
            fn Thread32Next(snap: *mut core::ffi::c_void, te: *mut ThreadEntry32) -> i32;
            fn OpenThread(access: u32, inherit: i32, tid: u32) -> *mut core::ffi::c_void;
            fn ResumeThread(thread: *mut core::ffi::c_void) -> u32;
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }
        const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
        const THREAD_SUSPEND_RESUME: u32 = 0x0002;
        const INVALID_HANDLE: *mut core::ffi::c_void = (-1isize) as *mut core::ffi::c_void;
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE || snap.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut te: ThreadEntry32 = core::mem::zeroed();
            te.dw_size = core::mem::size_of::<ThreadEntry32>() as u32;
            let mut resumed = 0usize;
            if Thread32First(snap, &mut te) != 0 {
                loop {
                    if te.th32_owner_process_id == pid {
                        let th = OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32_thread_id);
                        if !th.is_null() {
                            if ResumeThread(th) != u32::MAX {
                                resumed += 1;
                            }
                            let _ = CloseHandle(th);
                        }
                    }
                    if Thread32Next(snap, &mut te) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
            if resumed == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("failed to resume primary thread for Windows LSP pid {pid}"),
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
            unsafe {
                if TerminateJobObject(self.handle, 1) == 0 {
                    return Err(io::Error::last_os_error());
                }
                if CloseHandle(self.handle) == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            self.handle = core::ptr::null_mut();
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

async fn kill_and_reap(
    child: &mut Child,
    pgid: Option<u32>,
    reap_deadline: Instant,
) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut first_err: Option<io::Error> = None;
    #[cfg(unix)]
    if let Some(pg) = pgid.or_else(|| child.id()) {
        let _ = signal_pgid(pg, libc::SIGTERM);
        let sigterm_dl = (Instant::now() + Duration::from_millis(200)).min(reap_deadline);
        if timeout_at(tokio::time::Instant::from_std(sigterm_dl), child.wait())
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return signal_pgid(pg, libc::SIGKILL);
        }
        if let Err(e) = signal_pgid(pg, libc::SIGKILL) {
            first_err = Some(e);
        }
    }
    #[cfg(not(unix))]
    let _ = pgid;

    let _ = child.start_kill();
    match timeout_at(tokio::time::Instant::from_std(reap_deadline), child.wait()).await {
        Ok(Ok(_)) => match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        },
        Ok(Err(e)) => Err(e),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "LSP child reap timed out after SIGKILL",
        )),
    }
}

// ===========================================================================
// LSP JSON-RPC 2.0 Content-Length Transport
// ===========================================================================

async fn write_lsp_frame(stdin: &mut ChildStdin, payload: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_LSP_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "LSP frame exceeds 16 MiB cap",
        ));
    }
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    stdin.write_all(header.as_bytes()).await?;
    stdin.write_all(&body).await?;
    stdin.flush().await
}

async fn read_lsp_frame<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut saw_any_header = false;
    let mut total_header_bytes: usize = 0;
    loop {
        let mut line = Vec::new();
        let mut limited = reader.take((MAX_HEADER_LINE_BYTES + 1) as u64);
        let n = limited.read_until(b'\n', &mut line).await?;
        if n == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF mid-LSP headers",
            ));
        }
        if line.len() > MAX_HEADER_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "LSP header line exceeds 8 KiB limit",
            ));
        }
        total_header_bytes = total_header_bytes.saturating_add(n);
        if total_header_bytes > MAX_TOTAL_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "LSP aggregate headers exceed 16 KiB limit",
            ));
        }
        let s = std::str::from_utf8(&line)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 LSP header"))?;
        let trimmed = s.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_any_header {
                break;
            }
            continue;
        }
        saw_any_header = true;
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let parsed = val.trim().parse::<usize>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length")
                })?;
                if parsed > MAX_LSP_FRAME_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LSP Content-Length exceeds 16 MiB cap",
                    ));
                }
                content_length = Some(parsed);
            }
        }
    }
    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    let val: Value = serde_json::from_slice(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid LSP JSON: {e}")))?;
    Ok(Some(val))
}

#[derive(Debug, Clone)]
struct PublishedDiagnostics {
    generation: u64,
    version: Option<i32>,
    diagnostics: Vec<LspDiagnostic>,
}

struct LspClient {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<io::Result<Value>>>>>,
    diagnostics: Arc<Mutex<HashMap<String, PublishedDiagnostics>>>,
    diag_notify: Arc<Notify>,
    doc_versions: Mutex<HashMap<String, i32>>,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LspClient {
    fn start(stdin: ChildStdin, stdout: tokio::process::ChildStdout) -> Arc<Self> {
        let stdin_arc = Arc::new(Mutex::new(stdin));
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<io::Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let diagnostics: Arc<Mutex<HashMap<String, PublishedDiagnostics>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let diag_notify = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));

        let stdin_reply = Arc::clone(&stdin_arc);
        let pending_bg = Arc::clone(&pending);
        let diag_bg = Arc::clone(&diagnostics);
        let notify_bg = Arc::clone(&diag_notify);
        let closed_bg = Arc::clone(&closed);

        let handle = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut diag_gen: u64 = 0;
            loop {
                match read_lsp_frame(&mut reader).await {
                    Ok(Some(msg)) => {
                        let has_method = msg.get("method").and_then(Value::as_str);
                        let id_val = msg.get("id");
                        match (has_method, id_val) {
                            // Response to our request
                            (None, Some(id)) => {
                                if let Some(num) = id.as_u64() {
                                    if let Some(tx) = pending_bg.lock().await.remove(&num) {
                                        let _ = tx.send(Ok(msg));
                                    }
                                }
                            }
                            // Server-to-client notification
                            (Some(method), None) => {
                                if method == "textDocument/publishDiagnostics" {
                                    if let Some(params) = msg.get("params") {
                                        if let Some(uri) = params.get("uri").and_then(Value::as_str) {
                                            let parsed = parse_diagnostics_array(
                                                params.get("diagnostics"),
                                                Some(uri),
                                            );
                                            let version = params
                                                .get("version")
                                                .and_then(Value::as_i64)
                                                .map(|v| v as i32);
                                            diag_gen = diag_gen.saturating_add(1);
                                            diag_bg.lock().await.insert(
                                                uri.to_owned(),
                                                PublishedDiagnostics {
                                                    generation: diag_gen,
                                                    version,
                                                    diagnostics: parsed,
                                                },
                                            );
                                            notify_bg.notify_waiters();
                                        }
                                    }
                                }
                            }
                            // Server-to-client request: reply cleanly so server never deadlocks.
                            (Some(_method), Some(req_id)) => {
                                let reply = json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": Value::Null
                                });
                                let mut s = stdin_reply.lock().await;
                                let _ = write_lsp_frame(&mut s, &reply).await;
                            }
                            _ => {}
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            closed_bg.store(true, Ordering::Release);
            let mut map = pending_bg.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "LSP server closed stdout unexpectedly",
                )));
            }
        });

        Arc::new(Self {
            stdin: stdin_arc,
            pending,
            diagnostics,
            diag_notify,
            doc_versions: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed,
            reader_task: Mutex::new(Some(handle)),
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    async fn notify_until(&self, method: &str, params: Value, deadline: Instant) -> io::Result<()> {
        if self.is_closed() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "LSP server closed"));
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let dl = tokio::time::Instant::from_std(deadline);
        let write_fut = async {
            let mut stdin = self.stdin.lock().await;
            write_lsp_frame(&mut stdin, &msg).await
        };
        match timeout_at(dl, write_fut).await {
            Ok(res) => res,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("LSP notification `{method}` write timed out"),
            )),
        }
    }

    async fn request_until(&self, method: &str, params: Value, deadline: Instant) -> io::Result<Value> {
        if self.is_closed() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "LSP server closed"));
        }
        let dl = tokio::time::Instant::from_std(deadline);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        match timeout_at(dl, self.pending.lock()).await {
            Ok(mut pending) => {
                pending.insert(id, tx);
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("LSP request `{method}` pending lock timed out"),
                ));
            }
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let write_res = timeout_at(dl, async {
            let mut stdin = self.stdin.lock().await;
            write_lsp_frame(&mut stdin, &msg).await
        })
        .await;
        match write_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if let Ok(mut p) = self.pending.try_lock() {
                    p.remove(&id);
                }
                return Err(e);
            }
            Err(_) => {
                if let Ok(mut p) = self.pending.try_lock() {
                    p.remove(&id);
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("LSP request `{method}` write timed out"),
                ));
            }
        }
        match timeout_at(dl, rx).await {
            Ok(Ok(Ok(resp))) => {
                if let Some(err) = resp.get("error") {
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("LSP error");
                    return Err(io::Error::new(io::ErrorKind::Other, message.to_owned()));
                }
                Ok(resp.get("result").cloned().unwrap_or(Value::Null))
            }
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LSP response channel dropped",
            )),
            Err(_) => {
                if let Ok(mut p) = self.pending.try_lock() {
                    p.remove(&id);
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("LSP request `{method}` timed out"),
                ))
            }
        }
    }

    async fn request(&self, method: &str, params: Value, budget: Duration) -> io::Result<Value> {
        self.request_until(method, params, Instant::now() + budget).await
    }

    async fn sync_document_until(
        &self,
        uri: &str,
        language_id: &str,
        text: &str,
        deadline: Instant,
    ) -> io::Result<(u64, i32)> {
        let dl = tokio::time::Instant::from_std(deadline);
        let prev_gen = match timeout_at(dl, self.diagnostics.lock()).await {
            Ok(map) => map.get(uri).map(|p| p.generation).unwrap_or(0),
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "LSP diagnostics lock timed out before sync",
                ));
            }
        };
        let mut versions = timeout_at(dl, self.doc_versions.lock()).await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "LSP doc_versions lock timed out before sync",
            )
        })?;
        if let Some(ver) = versions.get_mut(uri) {
            *ver += 1;
            let next_ver = *ver;
            drop(versions);
            self.notify_until(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": next_ver },
                    "contentChanges": [{ "text": text }]
                }),
                deadline,
            )
            .await?;
            if Instant::now() < deadline {
                let _ = self
                    .notify_until(
                        "textDocument/didSave",
                        json!({ "textDocument": { "uri": uri } }),
                        deadline,
                    )
                    .await;
            }
            Ok((prev_gen, next_ver))
        } else {
            versions.insert(uri.to_owned(), 1);
            drop(versions);
            self.notify_until(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": text
                    }
                }),
                deadline,
            )
            .await?;
            Ok((prev_gen, 1))
        }
    }

    async fn wait_for_diagnostics_until(
        &self,
        uri: &str,
        prev_gen: u64,
        expected_version: i32,
        deadline: Instant,
    ) -> Vec<LspDiagnostic> {
        let dl = tokio::time::Instant::from_std(deadline);
        loop {
            match timeout_at(dl, self.diagnostics.lock()).await {
                Ok(map) => {
                    if let Some(entry) = map.get(uri) {
                        if entry.generation > prev_gen && entry.version == Some(expected_version) {
                            return entry.diagnostics.clone();
                        }
                    }
                }
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            let notified = self.diag_notify.notified();
            if timeout_at(dl, notified).await.is_err() {
                break;
            }
        }
        // Reject unversioned, older, newer, or stale cached publications when exact revision did not arrive.
        Vec::new()
    }

    async fn graceful_exit(&self, abs_deadline: Option<Instant>) {
        let cap = |ms: u64| {
            let rel = Instant::now() + Duration::from_millis(ms);
            abs_deadline.map(|dl| dl.min(rel)).unwrap_or(rel)
        };
        let _ = self.request_until("shutdown", Value::Null, cap(150)).await;
        let _ = self.notify_until("exit", Value::Null, cap(100)).await;
        self.closed.store(true, Ordering::Release);
        let lock_dl = tokio::time::Instant::from_std(cap(50));
        if let Ok(mut guard) = timeout_at(lock_dl, self.reader_task.lock()).await {
            if let Some(h) = guard.take() {
                h.abort();
            }
        }
    }
}

// ===========================================================================
// Unified Per-Language Server Slot & Lazy LspPool
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SlotKey {
    workspace_root: PathBuf,
    lang: &'static str,
}

struct ServerSlot {
    generation: u64,
    client: Option<Arc<LspClient>>,
    initialized: bool,
    child: Option<Child>,
    #[cfg(unix)]
    pgid: AtomicU32,
    #[cfg(windows)]
    job: Option<WinJobGuard>,
    cleanup_pending: bool,
    last_used: Instant,
}

impl Default for ServerSlot {
    fn default() -> Self {
        Self {
            generation: 0,
            client: None,
            initialized: false,
            child: None,
            #[cfg(unix)]
            pgid: AtomicU32::new(0),
            #[cfg(windows)]
            job: None,
            cleanup_pending: false,
            last_used: Instant::now(),
        }
    }
}

impl ServerSlot {
    #[cfg(unix)]
    fn armed_pgid(&self) -> Option<u32> {
        let v = self.pgid.load(Ordering::Acquire);
        (v != 0).then_some(v)
    }

    #[cfg(unix)]
    fn disarm_pgid(&self) {
        self.pgid.store(0, Ordering::Release);
    }

    fn has_unreaped_process(&self) -> bool {
        #[cfg(unix)]
        let pg = self.armed_pgid().is_some();
        #[cfg(not(unix))]
        let pg = false;
        #[cfg(windows)]
        let jb = self.job.is_some();
        #[cfg(not(windows))]
        let jb = false;
        self.cleanup_pending || self.child.is_some() || pg || jb
    }

    /// Runs cleanup ONLY if `self.generation == expected_gen` so an asynchronous background reap
    /// can never clobber a newer server generation.
    async fn cleanup_if_generation(
        &mut self,
        expected_gen: u64,
        abs_deadline: Option<Instant>,
    ) -> io::Result<()> {
        if self.generation != expected_gen {
            return Ok(());
        }
        self.cleanup(abs_deadline).await
    }

    async fn cleanup(&mut self, abs_deadline: Option<Instant>) -> io::Result<()> {
        self.initialized = false;
        if let Some(client) = self.client.take() {
            client.graceful_exit(abs_deadline).await;
        }
        let mut errors = Vec::<String>::new();

        #[cfg(windows)]
        if let Some(job) = self.job.as_mut() {
            match job.terminate_and_close() {
                Ok(()) => self.job = None,
                Err(e) => errors.push(e.to_string()),
            }
        }

        #[cfg(unix)]
        let pgid_opt = self.armed_pgid();
        #[cfg(not(unix))]
        let pgid_opt: Option<u32> = None;

        let default_reap_dl = Instant::now() + Duration::from_secs(2);
        let reap_dl = abs_deadline
            .map(|dl| dl.min(default_reap_dl))
            .unwrap_or(default_reap_dl);

        if let Some(child) = self.child.as_mut() {
            match kill_and_reap(child, pgid_opt, reap_dl).await {
                Ok(()) => {
                    self.child = None;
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

        if errors.is_empty() {
            self.cleanup_pending = false;
            Ok(())
        } else {
            self.cleanup_pending = true;
            Err(io::Error::new(io::ErrorKind::Other, errors.join("; ")))
        }
    }
}

impl Drop for ServerSlot {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let pg = self.pgid.swap(0, Ordering::AcqRel);
            if pg != 0 {
                let _ = signal_pgid(pg, libc::SIGKILL);
            }
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }
}

/// Process-isolated lazy LSP pool. Allocates zero subprocesses at construction; spawns
/// per-(workspace, language) LSP servers strictly on demand, reaps idle servers, and
/// isolates crashes & timeouts.
pub struct LspPool {
    config: LspPoolConfig,
    slots: Mutex<HashMap<SlotKey, Arc<Mutex<ServerSlot>>>>,
    spawn_count: AtomicU64,
}

impl LspPool {
    /// Creates an empty lazy pool with ZERO startup I/O or subprocesses.
    pub fn new(config: LspPoolConfig) -> Self {
        Self {
            config,
            slots: Mutex::new(HashMap::new()),
            spawn_count: AtomicU64::new(0),
        }
    }

    pub fn config(&self) -> &LspPoolConfig {
        &self.config
    }

    /// Total number of LSP server spawns performed by this pool so far (0 until first query).
    pub fn total_spawns(&self) -> u64 {
        self.spawn_count.load(Ordering::Acquire)
    }

    /// Count of currently active (running) LSP server slots.
    pub async fn active_server_count(&self) -> usize {
        let slots: Vec<Arc<Mutex<ServerSlot>>> = self.slots.lock().await.values().cloned().collect();
        let mut active = 0usize;
        for slot in slots {
            let guard = slot.lock().await;
            if guard.initialized && guard.client.as_ref().is_some_and(|c| !c.is_closed()) {
                active += 1;
            }
        }
        active
    }

    /// Returns PID of an active LSP server for `(workspace_root, lang)` if spawned.
    pub async fn server_pid(&self, workspace_root: &Path, lang: SourceLang) -> Option<u32> {
        let canon = std::fs::canonicalize(workspace_root).ok()?;
        let key = SlotKey {
            workspace_root: canon,
            lang: lang.lsp_language_id(),
        };
        let slot = self.slots.lock().await.get(&key).cloned()?;
        let guard = slot.lock().await;
        guard.child.as_ref().and_then(|c| c.id())
    }

    /// Reaps any LSP servers that have been idle longer than `config.idle_timeout`.
    pub async fn reap_idle(&self) -> usize {
        let slots: Vec<Arc<Mutex<ServerSlot>>> = self.slots.lock().await.values().cloned().collect();
        let now = Instant::now();
        let mut reaped = 0usize;
        for slot in slots {
            let mut guard = slot.lock().await;
            if guard.client.is_some()
                && now.saturating_duration_since(guard.last_used) >= self.config.idle_timeout
            {
                if guard.cleanup(None).await.is_ok() {
                    reaped += 1;
                }
            }
        }
        reaped
    }

    /// Cleanly shuts down and reaps all managed LSP server processes. Safe to retry.
    pub async fn shutdown(&self) -> io::Result<()> {
        let slots: Vec<Arc<Mutex<ServerSlot>>> = self.slots.lock().await.values().cloned().collect();
        let mut errs = Vec::new();
        for slot in slots {
            let mut guard = slot.lock().await;
            if let Err(e) = guard.cleanup(None).await {
                errs.push(e.to_string());
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::Other, errs.join("; ")))
        }
    }

    async fn get_or_spawn_client(
        &self,
        workspace_root: &Path,
        lang: SourceLang,
        abs_deadline: Option<Instant>,
    ) -> io::Result<Arc<LspClient>> {
        let rem_or_timeout = |dl: Option<Instant>, stage: &str| -> io::Result<Duration> {
            match dl {
                Some(d) => {
                    let rem = d.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("LSP budget exhausted before {stage}"),
                        ))
                    } else {
                        Ok(rem)
                    }
                }
                None => Ok(self.config.initialize_timeout),
            }
        };

        let _ = rem_or_timeout(abs_deadline, "slot lookup")?;
        let canon_root = std::fs::canonicalize(workspace_root)?;
        let key = SlotKey {
            workspace_root: canon_root.clone(),
            lang: lang.lsp_language_id(),
        };
        let slot_arc = {
            let mut map = if let Some(dl) = abs_deadline {
                let _ = rem_or_timeout(Some(dl), "slots map lock")?;
                timeout_at(tokio::time::Instant::from_std(dl), self.slots.lock())
                    .await
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            "LSP budget exhausted waiting for pool lock",
                        )
                    })?
            } else {
                self.slots.lock().await
            };
            map.entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(ServerSlot::default())))
                .clone()
        };

        let mut slot = if let Some(dl) = abs_deadline {
            let _ = rem_or_timeout(Some(dl), "slot lock")?;
            timeout_at(tokio::time::Instant::from_std(dl), slot_arc.lock())
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "LSP budget exhausted waiting for language slot lock",
                    )
                })?
        } else {
            slot_arc.lock().await
        };

        if slot.initialized {
            if let Some(client) = slot.client.as_ref().cloned() {
                if !client.is_closed() {
                    slot.last_used = Instant::now();
                    return Ok(client);
                }
            }
        }
        // Automatically complete cleanup for any crashed, cancelled-init, or pending-cleanup slot
        // before permitting a fresh spawn — strictly bounded by `timeout_at(dl, ...)` when set!
        if slot.client.is_some() || slot.has_unreaped_process() {
            if let Some(dl) = abs_deadline {
                let _ = rem_or_timeout(Some(dl), "pending cleanup")?;
                let res =
                    timeout_at(tokio::time::Instant::from_std(dl), slot.cleanup(Some(dl))).await;
                if !matches!(res, Ok(Ok(()))) {
                    let dying_gen = slot.generation;
                    slot.cleanup_pending = true;
                    drop(slot);
                    let bg = Arc::clone(&slot_arc);
                    tokio::spawn(async move {
                        let mut g = bg.lock().await;
                        let _ = g.cleanup_if_generation(dying_gen, None).await;
                    });
                    return match res {
                        Ok(Err(e)) => Err(e),
                        _ => Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "LSP budget exhausted during pending slot cleanup",
                        )),
                    };
                }
            } else {
                slot.cleanup(None).await?;
            }
        }
        if slot.has_unreaped_process() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LSP server slot still has unreaped process after cleanup",
            ));
        }
        let _ = rem_or_timeout(abs_deadline, "spawn")?;

        let spec = self.config.spec_for_lang(lang);
        let bin = validate_lsp_binary(&spec.program)?;

        let mut cmd = Command::new(&bin);
        cmd.args(&spec.args)
            .current_dir(&canon_root)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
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
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_SUSPENDED: u32 = 0x0000_0004;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }

        let mut child = cmd.spawn()?;
        #[cfg(unix)]
        let spawned_pid = child.id().unwrap_or(0);

        #[cfg(windows)]
        let win_job = {
            let attach_res: io::Result<WinJobGuard> = match child.id() {
                Some(pid) => match WinJobGuard::attach(&child) {
                    Ok(job) => match WinJobGuard::resume_process_threads(pid) {
                        Ok(()) => Ok(job),
                        Err(e) => {
                            slot.job = Some(job);
                            Err(e)
                        }
                    },
                    Err(e) => Err(e),
                },
                None => Err(io::Error::new(io::ErrorKind::Other, "missing Windows LSP pid")),
            };
            match attach_res {
                Ok(job) => job,
                Err(e) => {
                    slot.generation = slot.generation.wrapping_add(1);
                    slot.child = Some(child);
                    if let Some(dl) = abs_deadline {
                        let tok_dl = tokio::time::Instant::from_std(dl);
                        if Instant::now() >= dl
                            || !matches!(
                                timeout_at(tok_dl, slot.cleanup(Some(dl))).await,
                                Ok(Ok(()))
                            )
                        {
                            let dying_gen = slot.generation;
                            slot.cleanup_pending = true;
                            drop(slot);
                            let bg = Arc::clone(&slot_arc);
                            tokio::spawn(async move {
                                let mut g = bg.lock().await;
                                let _ = g.cleanup_if_generation(dying_gen, None).await;
                            });
                            return Err(e);
                        }
                        return Err(e);
                    }
                    if let Err(ce) = slot.cleanup(None).await {
                        return Err(io::Error::new(
                            e.kind(),
                            format!("{e}; Windows LSP cleanup failed: {ce}"),
                        ));
                    }
                    return Err(e);
                }
            }
        };

        let stdin = child.stdin.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "missing LSP child stdin")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "missing LSP child stdout")
        })?;

        slot.generation = slot.generation.wrapping_add(1);
        slot.child = Some(child);
        #[cfg(unix)]
        slot.pgid.store(spawned_pid, Ordering::Release);
        #[cfg(windows)]
        {
            slot.job = Some(win_job);
        }
        self.spawn_count.fetch_add(1, Ordering::AcqRel);

        let client = LspClient::start(stdin, stdout);
        // Register client with `initialized = false` BEFORE awaiting so even an external future
        // cancellation leaves cleanup fully equipped to abort reader + reap child on next entry.
        slot.client = Some(Arc::clone(&client));
        slot.initialized = false;

        let max_init_deadline = Instant::now() + self.config.initialize_timeout;
        let init_deadline = match abs_deadline {
            Some(dl) => dl.min(max_init_deadline),
            None => max_init_deadline,
        };
        let root_uri = path_to_file_uri(&canon_root)?;
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": canon_root.file_name().and_then(|s| s.to_str()).unwrap_or("workspace") }],
            "capabilities": {
                "textDocument": {
                    "synchronization": { "didSave": true },
                    "publishDiagnostics": { "relatedInformation": true },
                    "diagnostic": { "dynamicRegistration": false },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "references": {},
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true }
                }
            }
        });

        match client
            .request_until("initialize", init_params, init_deadline)
            .await
        {
            Ok(_) => {
                if let Err(e) = client
                    .notify_until("initialized", json!({}), init_deadline)
                    .await
                {
                    if let Some(dl) = abs_deadline {
                        let tok_dl = tokio::time::Instant::from_std(dl);
                        if Instant::now() >= dl
                            || !matches!(
                                timeout_at(tok_dl, slot.cleanup(Some(dl))).await,
                                Ok(Ok(()))
                            )
                        {
                            let dying_gen = slot.generation;
                            slot.cleanup_pending = true;
                            drop(slot);
                            let bg = Arc::clone(&slot_arc);
                            tokio::spawn(async move {
                                let mut g = bg.lock().await;
                                let _ = g.cleanup_if_generation(dying_gen, None).await;
                            });
                            return Err(e);
                        }
                    } else if let Err(ce) = slot.cleanup(None).await {
                        return Err(io::Error::new(
                            e.kind(),
                            format!("{e}; LSP cleanup failed: {ce}"),
                        ));
                    }
                    return Err(e);
                }
                slot.initialized = true;
                slot.last_used = Instant::now();
                Ok(client)
            }
            Err(e) => {
                if let Some(dl) = abs_deadline {
                    let tok_dl = tokio::time::Instant::from_std(dl);
                    if Instant::now() >= dl {
                        let dying_gen = slot.generation;
                        slot.cleanup_pending = true;
                        drop(slot);
                        let bg = Arc::clone(&slot_arc);
                        tokio::spawn(async move {
                            let mut g = bg.lock().await;
                            let _ = g.cleanup_if_generation(dying_gen, None).await;
                        });
                        return Err(e);
                    }
                    let res = timeout_at(tok_dl, slot.cleanup(Some(dl))).await;
                    if !matches!(res, Ok(Ok(()))) {
                        let dying_gen = slot.generation;
                        slot.cleanup_pending = true;
                        drop(slot);
                        let bg = Arc::clone(&slot_arc);
                        tokio::spawn(async move {
                            let mut g = bg.lock().await;
                            let _ = g.cleanup_if_generation(dying_gen, None).await;
                        });
                    }
                    match res {
                        Ok(Err(ce)) => Err(io::Error::new(
                            e.kind(),
                            format!("{e}; LSP cleanup failed: {ce}"),
                        )),
                        _ => Err(e),
                    }
                } else {
                    let cleanup_res = slot.cleanup(None).await;
                    if let Err(ce) = cleanup_res {
                        Err(io::Error::new(
                            e.kind(),
                            format!("{e}; LSP cleanup failed: {ce}"),
                        ))
                    } else {
                        Err(e)
                    }
                }
            }
        }
    }

    /// Executes a contract-validated `CodeIntelRequest` (`definition`, `references`, `symbols`,
    /// `hover`, `diagnostics`) against the lazy LSP pool and returns a validated `CodeIntelResponse`.
    pub async fn execute(
        &self,
        workspace_root: &Path,
        req: &CodeIntelRequest,
    ) -> io::Result<CodeIntelResponse> {
        validate_ci::request(req).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("invalid CodeIntelRequest: {e}"))
        })?;

        let started = Instant::now();
        let budget_ms = req
            .diagnostics_budget_ms
            .unwrap_or(self.config.default_diagnostics_budget_ms)
            .clamp(1, MAX_DIAGNOSTICS_BUDGET_MS);

        let file_path = match resolve_confined_path(workspace_root, &req.location.uri) {
            Ok(p) => p,
            Err(e) => {
                return validated_error_response(req.action, started, budget_ms, e.to_string());
            }
        };
        let Some(lang) = SourceLang::from_path(&file_path) else {
            return validated_error_response(
                req.action,
                started,
                budget_ms,
                format!("unsupported source language for {}", file_path.display()),
            );
        };
        let canonical_uri = path_to_file_uri(&file_path)?;

        let diag_deadline = (req.action == CodeIntelAction::Diagnostics)
            .then(|| started + Duration::from_millis(u64::from(budget_ms)));
        let client = match self
            .get_or_spawn_client(workspace_root, lang, diag_deadline)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                return validated_error_response(req.action, started, budget_ms, e.to_string());
            }
        };

        // Ensure current disk content is read via directory-handle confinement (`O_NOFOLLOW`) and synced.
        let content = match read_confined_file_bytes(workspace_root, &req.location.uri, 2 * 1024 * 1024)
            .and_then(|(b, _)| {
                String::from_utf8(b)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "file is not UTF-8"))
            }) {
            Ok(s) => s,
            Err(e) => {
                return validated_error_response(req.action, started, budget_ms, e.to_string());
            }
        };
        let sync_deadline = diag_deadline.unwrap_or_else(|| Instant::now() + self.config.request_timeout);
        let (prev_gen, doc_ver) = match client
            .sync_document_until(&canonical_uri, lang.lsp_language_id(), &content, sync_deadline)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return validated_error_response(req.action, started, budget_ms, e.to_string());
            }
        };

        let pos = json!({
            "line": req.location.range.start.line,
            "character": req.location.range.start.character,
        });
        let doc = json!({ "uri": canonical_uri });

        let resp = match req.action {
            CodeIntelAction::Definition => {
                match client
                    .request(
                        "textDocument/definition",
                        json!({ "textDocument": doc, "position": pos }),
                        self.config.request_timeout,
                    )
                    .await
                {
                    Ok(val) => CodeIntelResponse {
                        action: req.action,
                        ok: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                        diagnostics_budget_ms: budget_ms,
                        locations: Some(parse_locations_value(&val)),
                        symbols: None,
                        hover_markdown: None,
                        diagnostics: None,
                        error: None,
                    },
                    Err(e) => return validated_error_response(req.action, started, budget_ms, e.to_string()),
                }
            }
            CodeIntelAction::References => {
                let include_decl = req.include_declarations.unwrap_or(true);
                match client
                    .request(
                        "textDocument/references",
                        json!({
                            "textDocument": doc,
                            "position": pos,
                            "context": { "includeDeclaration": include_decl }
                        }),
                        self.config.request_timeout,
                    )
                    .await
                {
                    Ok(val) => CodeIntelResponse {
                        action: req.action,
                        ok: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                        diagnostics_budget_ms: budget_ms,
                        locations: Some(parse_locations_value(&val)),
                        symbols: None,
                        hover_markdown: None,
                        diagnostics: None,
                        error: None,
                    },
                    Err(e) => return validated_error_response(req.action, started, budget_ms, e.to_string()),
                }
            }
            CodeIntelAction::Symbols => {
                let (method, params) = if let Some(q) = &req.query {
                    ("workspace/symbol", json!({ "query": q }))
                } else {
                    ("textDocument/documentSymbol", json!({ "textDocument": doc }))
                };
                match client.request(method, params, self.config.request_timeout).await {
                    Ok(val) => CodeIntelResponse {
                        action: req.action,
                        ok: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                        diagnostics_budget_ms: budget_ms,
                        locations: None,
                        symbols: Some(parse_symbols_value(&val, &canonical_uri)),
                        hover_markdown: None,
                        diagnostics: None,
                        error: None,
                    },
                    Err(e) => return validated_error_response(req.action, started, budget_ms, e.to_string()),
                }
            }
            CodeIntelAction::Hover => {
                match client
                    .request(
                        "textDocument/hover",
                        json!({ "textDocument": doc, "position": pos }),
                        self.config.request_timeout,
                    )
                    .await
                {
                    Ok(val) => CodeIntelResponse {
                        action: req.action,
                        ok: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                        diagnostics_budget_ms: budget_ms,
                        locations: None,
                        symbols: None,
                        hover_markdown: parse_hover_markdown(&val),
                        diagnostics: None,
                        error: None,
                    },
                    Err(e) => return validated_error_response(req.action, started, budget_ms, e.to_string()),
                }
            }
            CodeIntelAction::Diagnostics => {
                let dl = diag_deadline.unwrap_or_else(|| started + Duration::from_millis(u64::from(budget_ms)));
                let diags = if Instant::now() >= dl {
                    Vec::new()
                } else {
                    client
                        .wait_for_diagnostics_until(&canonical_uri, prev_gen, doc_ver, dl)
                        .await
                };
                CodeIntelResponse {
                    action: req.action,
                    ok: true,
                    elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                    diagnostics_budget_ms: budget_ms,
                    locations: None,
                    symbols: None,
                    hover_markdown: None,
                    diagnostics: Some(diags),
                    error: None,
                }
            }
        };

        validate_ci::response(&resp)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(resp)
    }

    /// Syncs an edited file with its lazy LSP server and collects Error/Warning diagnostics
    /// strictly within `budget_ms.clamp(1, 300)` ms.
    pub async fn post_edit_diagnostics(
        &self,
        workspace_root: &Path,
        file_path: &Path,
        content: &str,
        budget_ms: u32,
    ) -> io::Result<CodeIntelResponse> {
        let clamped = budget_ms.clamp(1, MAX_DIAGNOSTICS_BUDGET_MS);
        let deadline = Instant::now() + Duration::from_millis(u64::from(clamped));
        self.post_edit_diagnostics_until(workspace_root, file_path, content, clamped, deadline)
            .await
    }

    /// Syncs an edited file and collects Error/Warning diagnostics strictly bounded by a single
    /// caller-supplied absolute `deadline` across slot lock, cleanup, init, sync, and wait.
    pub async fn post_edit_diagnostics_until(
        &self,
        workspace_root: &Path,
        file_path: &Path,
        content: &str,
        budget_ms: u32,
        deadline: Instant,
    ) -> io::Result<CodeIntelResponse> {
        let started = Instant::now();
        let clamped_budget = budget_ms.clamp(1, MAX_DIAGNOSTICS_BUDGET_MS);
        let effective_deadline =
            deadline.min(started + Duration::from_millis(u64::from(clamped_budget)));
        if Instant::now() >= effective_deadline {
            return validated_error_response(
                CodeIntelAction::Diagnostics,
                started,
                clamped_budget,
                format!("post-edit diagnostics deadline ({clamped_budget}ms) already exhausted"),
            );
        }
        let canon = resolve_confined_path(workspace_root, &file_path.to_string_lossy())?;
        let Some(lang) = SourceLang::from_path(&canon) else {
            return validated_error_response(
                CodeIntelAction::Diagnostics,
                started,
                clamped_budget,
                format!("unsupported source language for {}", canon.display()),
            );
        };
        let uri = path_to_file_uri(&canon)?;
        let deadline = effective_deadline;
        let client = match self
            .get_or_spawn_client(workspace_root, lang, Some(deadline))
            .await
        {
            Ok(c) => c,
            Err(e) => {
                return validated_error_response(
                    CodeIntelAction::Diagnostics,
                    started,
                    clamped_budget,
                    e.to_string(),
                );
            }
        };
        if Instant::now() >= deadline {
            return validated_error_response(
                CodeIntelAction::Diagnostics,
                started,
                clamped_budget,
                format!("post-edit diagnostics exceeded {clamped_budget}ms budget before sync"),
            );
        }
        let (prev_gen, doc_ver) = match client
            .sync_document_until(&uri, lang.lsp_language_id(), content, deadline)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return validated_error_response(
                    CodeIntelAction::Diagnostics,
                    started,
                    clamped_budget,
                    e.to_string(),
                );
            }
        };

        let mut diags = if Instant::now() >= deadline {
            Vec::new()
        } else {
            client
                .wait_for_diagnostics_until(&uri, prev_gen, doc_ver, deadline)
                .await
        };
        // Keep Error (1) and Warning (2) diagnostics for concise post-edit feedback.
        diags.retain(|d| (1..=2).contains(&d.severity));

        let resp = CodeIntelResponse {
            action: CodeIntelAction::Diagnostics,
            ok: true,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            diagnostics_budget_ms: clamped_budget,
            locations: None,
            symbols: None,
            hover_markdown: None,
            diagnostics: Some(diags),
            error: None,
        };
        validate_ci::response(&resp)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(resp)
    }
}

fn validated_error_response(
    action: CodeIntelAction,
    started: Instant,
    budget_ms: u32,
    err_msg: String,
) -> io::Result<CodeIntelResponse> {
    let msg = if err_msg.trim().is_empty() {
        "codeintel operation failed".to_owned()
    } else {
        err_msg
    };
    let resp = CodeIntelResponse {
        action,
        ok: false,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        diagnostics_budget_ms: budget_ms.clamp(1, MAX_DIAGNOSTICS_BUDGET_MS),
        locations: None,
        symbols: None,
        hover_markdown: None,
        diagnostics: None,
        error: Some(msg),
    };
    validate_ci::response(&resp)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(resp)
}

// ===========================================================================
// LSP Payload Parsers -> Contract Types
// ===========================================================================

fn parse_position(v: &Value) -> Option<LspPosition> {
    Some(LspPosition {
        line: v.get("line")?.as_u64()? as u32,
        character: v.get("character")?.as_u64()? as u32,
    })
}

fn parse_range(v: &Value) -> Option<LspRange> {
    let start = parse_position(v.get("start")?)?;
    let end = parse_position(v.get("end")?)?;
    if (start.line, start.character) > (end.line, end.character) {
        return None;
    }
    Some(LspRange { start, end })
}

fn parse_location(v: &Value) -> Option<LspLocation> {
    // Support both LSP Location (`uri`, `range`) and LocationLink (`targetUri`, `targetRange`).
    let uri = v
        .get("uri")
        .or_else(|| v.get("targetUri"))
        .and_then(Value::as_str)?;
    if !uri.starts_with("file://") {
        return None;
    }
    let range = parse_range(
        v.get("range")
            .or_else(|| v.get("targetSelectionRange"))
            .or_else(|| v.get("targetRange"))?,
    )?;
    Some(LspLocation {
        uri: uri.to_owned(),
        range,
    })
}

fn parse_locations_value(v: &Value) -> Vec<LspLocation> {
    if let Some(arr) = v.as_array() {
        arr.iter().filter_map(parse_location).collect()
    } else if let Some(loc) = parse_location(v) {
        vec![loc]
    } else {
        Vec::new()
    }
}

fn parse_diagnostics_array(v: Option<&Value>, uri: Option<&str>) -> Vec<LspDiagnostic> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(range) = item.get("range").and_then(parse_range) else {
            continue;
        };
        let severity = item
            .get("severity")
            .and_then(Value::as_i64)
            .map(|s| s as i32)
            .unwrap_or(1)
            .clamp(1, 4);
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if message.is_empty() {
            continue;
        }
        let code = item.get("code").cloned().unwrap_or(Value::Null);
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let code_description_href = item
            .get("codeDescription")
            .and_then(|cd| cd.get("href"))
            .and_then(Value::as_str)
            .filter(|u| u.starts_with("file://"))
            .map(str::to_owned);
        out.push(LspDiagnostic {
            range,
            severity,
            code,
            code_description_href,
            message: message.to_owned(),
            source,
            uri: uri.filter(|u| u.starts_with("file://")).map(str::to_owned),
        });
    }
    out
}

fn parse_symbols_value(v: &Value, default_uri: &str) -> Vec<SymbolInfo> {
    let mut out = Vec::new();
    fn visit(item: &Value, default_uri: &str, container: Option<&str>, out: &mut Vec<SymbolInfo>) {
        let Some(name) = item.get("name").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let kind = item
            .get("kind")
            .and_then(Value::as_u64)
            .unwrap_or(12)
            .clamp(1, 26) as u32;
        let location = if let Some(loc) = item.get("location").and_then(parse_location) {
            loc
        } else if let Some(range) = item
            .get("selectionRange")
            .or_else(|| item.get("range"))
            .and_then(parse_range)
        {
            LspLocation {
                uri: default_uri.to_owned(),
                range,
            }
        } else {
            return;
        };
        let detail = item
            .get("detail")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let container_name = item
            .get("containerName")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| container.map(str::to_owned));
        out.push(SymbolInfo {
            name: name.to_owned(),
            kind,
            detail,
            location,
            container_name,
            signature: None,
        });
        if let Some(children) = item.get("children").and_then(Value::as_array) {
            for child in children {
                visit(child, default_uri, Some(name), out);
            }
        }
    }
    if let Some(arr) = v.as_array() {
        for item in arr {
            visit(item, default_uri, None, &mut out);
        }
    }
    out
}

fn parse_hover_markdown(v: &Value) -> Option<String> {
    let contents = v.get("contents")?;
    if let Some(s) = contents.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_owned());
    }
    if let Some(val) = contents.get("value").and_then(Value::as_str) {
        return (!val.trim().is_empty()).then(|| val.to_owned());
    }
    if let Some(arr) = contents.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.trim().is_empty() {
                    parts.push(s.to_owned());
                }
            } else if let Some(s) = item.get("value").and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    parts.push(s.to_owned());
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
    }
    None
}


#[cfg(test)]
mod r2_hardening_tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn bounded_lsp_header_rejects_oversized_line_and_aggregate_headers() {
        // 1. Oversized single header line (> 8 KiB) rejected immediately.
        let huge_line = format!("X-Long: {}\r\nContent-Length: 2\r\n\r\n{{}}", "a".repeat(MAX_HEADER_LINE_BYTES + 256));
        let mut r1 = BufReader::new(huge_line.as_bytes());
        let e1 = read_lsp_frame(&mut r1).await.expect_err("oversized header line must fail");
        assert_eq!(e1.kind(), io::ErrorKind::InvalidData);
        assert!(e1.to_string().contains("8 KiB"), "{e1}");

        // 2. Oversized aggregate headers (> 16 KiB across many valid lines) rejected immediately.
        let mut many = String::new();
        for i in 0..40 {
            many.push_str(&format!("X-H{i}: {}\r\n", "b".repeat(500)));
        }
        many.push_str("Content-Length: 2\r\n\r\n{}");
        let mut r2 = BufReader::new(many.as_bytes());
        let e2 = read_lsp_frame(&mut r2).await.expect_err("oversized aggregate headers must fail");
        assert_eq!(e2.kind(), io::ErrorKind::InvalidData);
        assert!(e2.to_string().contains("16 KiB"), "{e2}");
    }

    #[tokio::test]
    async fn generation_guarded_cleanup_never_clobbers_newer_server_generation() {
        let mut slot = ServerSlot::default();
        slot.generation = 2;
        slot.initialized = true;
        // Stale background cleanup task for generation 1 MUST be a strict no-op!
        slot.cleanup_if_generation(1, None).await.unwrap();
        assert_eq!(slot.generation, 2);
        assert!(slot.initialized, "stale-generation cleanup must never reset a newer slot");
        // Exact matching generation 2 cleans up cleanly.
        slot.cleanup_if_generation(2, None).await.unwrap();
        assert!(!slot.initialized);
    }
}
