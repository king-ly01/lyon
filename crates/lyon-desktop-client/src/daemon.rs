//! Lazy `lyon-desktopd` lifecycle manager: zero startup cost, hardened binary/ACL trust checks,
//! unified serialized lifecycle lock (zero connect/shutdown races), `(dev, ino)`-verified Unix
//! socket unlink, Unix `-pgid` + Windows `CREATE_SUSPENDED` Job Object containment, and retryable reap.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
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
    /// Whether to lazily auto-spawn `lyon-desktopd` on recoverable connect errors (`NotFound`/`ConnectionRefused`).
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
    if !(64..=16 * 1024 * 1024).contains(&off) || f.seek(SeekFrom::Start(off)).is_err() {
        return false;
    }
    let mut sig = [0u8; 4];
    f.read_exact(&mut sig).is_ok() && &sig == b"PE\0\0"
}

/// Validates owner SID (current user, LocalSystem, or Administrators) AND verifies no ACE in the
/// DACL grants write/modify/take-ownership rights to `Everyone` (`WinWorldSid`) or `Authenticated Users`.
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
        fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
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
    const WRITE_DANGEROUS_MASK: u32 = 0x0000_0002 // FILE_WRITE_DATA / FILE_ADD_FILE
        | 0x0000_0004 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
        | 0x0000_0040 // FILE_DELETE_CHILD
        | 0x0001_0000 // DELETE
        | 0x0004_0000 // WRITE_DAC
        | 0x0008_0000 // WRITE_OWNER
        | 0x1000_0000 // GENERIC_ALL
        | 0x4000_0000; // GENERIC_WRITE

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let mut token: *mut core::ffi::c_void = core::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "OpenProcessToken failed while verifying Windows binary trust",
            ));
        }
        let mut needed: u32 = 0;
        let _ = GetTokenInformation(token, TOKEN_USER, core::ptr::null_mut(), 0, &mut needed);
        let word_size = core::mem::size_of::<usize>();
        let byte_len = (needed as usize).max(64);
        let word_len = byte_len.div_ceil(word_size);
        let mut buf: Vec<usize> = vec![0usize; word_len];
        let buf_bytes = u32::try_from(buf.len() * word_size).unwrap_or(u32::MAX);
        if GetTokenInformation(
            token,
            TOKEN_USER,
            buf.as_mut_ptr().cast(),
            buf_bytes,
            &mut needed,
        ) == 0
            || (needed as usize) < core::mem::size_of::<*mut core::ffi::c_void>()
        {
            let _ = CloseHandle(token);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "GetTokenInformation(TokenUser) failed",
            ));
        }
        // `buf` is `Vec<usize>`, guaranteeing pointer alignment for the leading `TOKEN_USER.User.Sid`.
        let current_user_sid: *mut core::ffi::c_void =
            *(buf.as_ptr() as *const *mut core::ffi::c_void);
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
                            // Reject write/delete/ACL-mutation allow-ACEs for ANY non-trusted principal
                            // (including Everyone, Authenticated Users, BUILTIN\Users, or other users).
                            if !is_trusted_sid(sid_ptr) && (ace.mask & WRITE_DANGEROUS_MASK) != 0 {
                                dacl_safe = false;
                                break;
                            }
                        }
                        ACCESS_DENIED_ACE_TYPE | ACCESS_DENIED_OBJECT_ACE_TYPE => {}
                        _ => {
                            // Fail closed on conditional, callback, object-allow, or unknown ACE types.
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
                format!(
                    "Windows binary/directory trust check failed (owner_trusted={owner_trusted}, dacl_safe={dacl_safe}) on {}",
                    path.display()
                ),
            ));
        }
        Ok(())
    }
}

/// Validates that `path` is a canonical non-symlink executable regular file with trusted ownership
/// and safe permissions on BOTH the binary and its parent directory.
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
    let parent = canon.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::PermissionDenied, "lyon-desktopd binary has no parent directory")
    })?;
    let pmeta = std::fs::symlink_metadata(parent)?;
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing symlink or non-directory binary parent: {}", parent.display()),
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
                format!(
                    "unsafe lyon-desktopd ownership/permissions (uid={}, mode={:o}) on {}",
                    meta.uid(),
                    mode & 0o777,
                    canon.display()
                ),
            ));
        }
        let pmode = pmeta.permissions().mode();
        let p_owner_ok = pmeta.uid() == me || pmeta.uid() == 0;
        let p_group_write_unsafe = (pmode & 0o020) != 0 && pmeta.gid() != my_gid;
        if !p_owner_ok || (pmode & 0o002) != 0 || p_group_write_unsafe {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "unsafe lyon-desktopd parent directory ownership/permissions (uid={}, mode={:o}) on {}",
                    pmeta.uid(),
                    pmode & 0o777,
                    parent.display()
                ),
            ));
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x0100;
        if (meta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_TEMPORARY)) != 0
            || (pmeta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_TEMPORARY)) != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing reparse-point or temporary lyon-desktopd binary/parent: {}", canon.display()),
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
        // Fail closed unless BOTH binary and parent directory have trusted owner SID and non-world-writable DACL.
        verify_windows_owner_and_dacl(&canon)?;
        verify_windows_owner_and_dacl(parent)?;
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
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            candidates.push(dir.join(desktopd_bin_name()));
        }
    candidates.extend(well_known_desktopd_paths());
    candidates
        .into_iter()
        .find_map(|cand| validate_desktopd_binary(&cand).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "lyon-desktopd binary not found (set LYON_DESKTOPD_BIN or install next to lyon)",
            )
        })
}

/// Portable discovery for tests and tooling: `LYON_DESKTOPD_BIN`, the sibling of `current_exe()`,
/// every absolute `PATH` entry, then the well-known install paths. Every candidate still passes
/// `validate_desktopd_binary`; a missing daemon answers `None` instead of an error.
pub fn discover_desktopd_binary() -> Option<PathBuf> {
    let mut candidates = Vec::<PathBuf>::new();
    if let Some(env) = std::env::var_os("LYON_DESKTOPD_BIN").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(env));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            candidates.push(dir.join(desktopd_bin_name()));
        }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(desktopd_bin_name())),
        );
    }
    candidates.extend(well_known_desktopd_paths());
    candidates.into_iter().find_map(|cand| validate_desktopd_binary(&cand).ok())
}

fn desktopd_bin_name() -> &'static str {
    if cfg!(windows) {
        "lyon-desktopd.exe"
    } else {
        "lyon-desktopd"
    }
}

fn well_known_desktopd_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty() {
            out.push(PathBuf::from(&home).join(".local/bin").join(desktopd_bin_name()));
        }
    #[cfg(unix)]
    {
        out.push(PathBuf::from("/usr/local/bin").join(desktopd_bin_name()));
    }
    out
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

#[cfg(unix)]
#[derive(Debug, Clone)]
struct OwnedSocketIdentity {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn capture_socket_identity(path: &Path) -> Option<OwnedSocketIdentity> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return None;
    }
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return None;
    }
    Some(OwnedSocketIdentity {
        path: path.to_path_buf(),
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn unix_stream_peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<(u32, u32)> {
    use std::os::unix::io::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = core::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream` holds a valid connected Unix domain socket fd and `cred`/`len` match `SO_PEERCRED`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc == 0 && len as usize == core::mem::size_of::<libc::ucred>() && cred.pid > 0 {
        Some((cred.pid as u32, cred.uid))
    } else {
        None
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn unix_stream_peer_pid(_stream: &std::os::unix::net::UnixStream) -> Option<(u32, u32)> {
    None
}

/// Positively proves that `socket_path` is actively served by our spawned daemon (`expected_pid`)
/// with our effective UID via kernel peer credentials (`SO_PEERCRED`) and unchanged `(dev, ino)`
/// across the probe before arming `owned_socket` for cleanup unlink.
#[cfg(unix)]
fn verify_and_capture_owned_socket(
    socket_path: &Path,
    expected_pid: u32,
) -> Option<OwnedSocketIdentity> {
    if expected_pid == 0 {
        return None;
    }
    let before = capture_socket_identity(socket_path)?;
    let stream = std::os::unix::net::UnixStream::connect(socket_path).ok()?;
    let (peer_pid, peer_uid) = unix_stream_peer_pid(&stream)?;
    drop(stream);
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if peer_pid != expected_pid || peer_uid != euid {
        return None;
    }
    let after = capture_socket_identity(socket_path)?;
    if after.dev == before.dev && after.ino == before.ino {
        Some(after)
    } else {
        None
    }
}

/// Unlinks a Unix socket ONLY if the current inode on disk matches the exact `(dev, ino)` created
/// by our spawned daemon and is still a non-symlink Unix socket.
#[cfg(unix)]
fn unlink_verified_owned_socket(owned: &OwnedSocketIdentity) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = match std::fs::symlink_metadata(&owned.path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink()
        || !meta.file_type().is_socket()
        || meta.dev() != owned.dev
        || meta.ino() != owned.ino
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to unlink socket {} whose identity changed or was replaced (expected dev={} ino={})",
                owned.path.display(),
                owned.dev,
                owned.ino
            ),
        ));
    }
    match std::fs::remove_file(&owned.path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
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
    #[allow(unused_mut)]
    let mut first_err: Option<io::Error> = None;
    #[cfg(unix)]
    if let Some(pg) = pgid.or_else(|| child.id()) {
        let _ = signal_pgid(pg, libc::SIGTERM);
        if timeout(Duration::from_millis(250), child.wait())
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

#[derive(Default)]
struct DaemonLifecycle {
    ipc: Option<Arc<DesktopIpcClient>>,
    child: Option<Child>,
    #[cfg(windows)]
    job: Option<WinJobGuard>,
    shutting_down: bool,
    cleanup_pending: bool,
}

/// Lazy-connecting, lazy-spawning client to `lyon-desktopd` with a unified serialized lifecycle lock.
pub struct ManagedDesktopClient {
    config: DesktopClientConfig,
    lifecycle: Mutex<DaemonLifecycle>,
    #[cfg(unix)]
    pgid: AtomicU32,
    #[cfg(unix)]
    owned_socket: std::sync::Mutex<Option<OwnedSocketIdentity>>,
    spawned_by_us: AtomicBool,
}

impl ManagedDesktopClient {
    /// Creates a lazy handle. Performs ZERO I/O and spawns ZERO processes until the first RPC.
    pub fn new(config: DesktopClientConfig) -> Self {
        Self {
            config,
            lifecycle: Mutex::new(DaemonLifecycle::default()),
            #[cfg(unix)]
            pgid: AtomicU32::new(0),
            #[cfg(unix)]
            owned_socket: std::sync::Mutex::new(None),
            spawned_by_us: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> &DesktopClientConfig {
        &self.config
    }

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
        self.lifecycle.lock().await.child.as_ref().and_then(|c| c.id())
    }

    async fn cleanup_locked(&self, state: &mut DaemonLifecycle) -> io::Result<()> {
        if let Some(client) = state.ipc.take() {
            client.close().await;
        }
        let mut errors = Vec::<String>::new();

        #[cfg(windows)]
        if let Some(job) = state.job.as_mut() {
            match job.terminate_and_close() {
                Ok(()) => {
                    state.job = None;
                }
                Err(e) => {
                    errors.push(e.to_string());
                }
            }
        }

        #[cfg(unix)]
        let pgid_opt = self.armed_pgid();
        #[cfg(not(unix))]
        let pgid_opt: Option<u32> = None;

        if let Some(child) = state.child.as_mut() {
            match kill_and_reap(child, pgid_opt, Duration::from_secs(2)).await {
                Ok(()) => {
                    state.child = None;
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

        #[cfg(unix)]
        if self.armed_pgid().is_none() && state.child.is_none() {
            let mut owned_guard = self
                .owned_socket
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ident) = owned_guard.as_ref() {
                match unlink_verified_owned_socket(ident) {
                    Ok(()) => {
                        *owned_guard = None;
                    }
                    Err(e) => {
                        errors.push(e.to_string());
                    }
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            state.cleanup_pending = true;
            Err(io::Error::other(errors.join("; ")))
        }
    }

    async fn ensure_connected_arc(&self) -> io::Result<Arc<DesktopIpcClient>> {
        let mut state = self.lifecycle.lock().await;
        #[cfg(unix)]
        let has_armed_pgid = self.armed_pgid().is_some();
        #[cfg(not(unix))]
        let has_armed_pgid = false;
        if state.shutting_down || state.cleanup_pending {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "lyon-desktopd client is shutting down or has pending daemon cleanup",
            ));
        }
        if let Some(client) = &state.ipc {
            return Ok(Arc::clone(client));
        }
        #[cfg(windows)]
        let has_live_job = state.job.is_some();
        #[cfg(not(windows))]
        let has_live_job = false;
        if state.child.is_some() || has_armed_pgid || has_live_job {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "lyon-desktopd has an unreaped managed daemon; retry shutdown() before reconnecting",
            ));
        }

        // Only auto-spawn on recoverable connect errors (`NotFound`/`ConnectionRefused`).
        // Security/permission errors (`PermissionDenied`, bad peer_cred, symlink) fail closed immediately!
        match DesktopIpcClient::connect(&self.config.socket_path).await {
            Ok(client) => {
                let arc = Arc::new(client);
                state.ipc = Some(Arc::clone(&arc));
                return Ok(arc);
            }
            Err(e)
                if self.config.auto_spawn
                    && matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) => {}
            Err(e) => return Err(e),
        }

        // Lazy spawn `lyon-desktopd --socket <path> [--simulate]` under the unified lifecycle lock.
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
            let pid = match child.id() {
                Some(p) => p,
                None => {
                    let e = io::Error::new(io::ErrorKind::Other, "missing Windows daemon pid");
                    if let Err(reap_err) =
                        kill_and_reap(&mut child, None, Duration::from_secs(2)).await
                    {
                        state.child = Some(child);
                        state.cleanup_pending = true;
                        return Err(io::Error::new(
                            e.kind(),
                            format!("{e}; daemon reap failed: {reap_err}"),
                        ));
                    }
                    return Err(e);
                }
            };
            let mut job = match WinJobGuard::attach(&child) {
                Ok(j) => j,
                Err(e) => {
                    if let Err(reap_err) =
                        kill_and_reap(&mut child, None, Duration::from_secs(2)).await
                    {
                        state.child = Some(child);
                        state.cleanup_pending = true;
                        return Err(io::Error::new(
                            e.kind(),
                            format!("{e}; daemon reap failed: {reap_err}"),
                        ));
                    }
                    return Err(e);
                }
            };
            if let Err(e) = WinJobGuard::resume_process_threads(pid) {
                let job_err = job.terminate_and_close().err();
                let reap_err = kill_and_reap(&mut child, None, Duration::from_secs(2))
                    .await
                    .err();
                if job_err.is_some() || reap_err.is_some() {
                    if job_err.is_some() {
                        state.job = Some(job);
                    }
                    if reap_err.is_some() {
                        state.child = Some(child);
                    }
                    state.cleanup_pending = true;
                    return Err(io::Error::new(
                        e.kind(),
                        format!(
                            "{e}; daemon cleanup failed (job={job_err:?}, reap={reap_err:?})"
                        ),
                    ));
                }
                return Err(e);
            }
            job
        };

        state.child = Some(child);
        #[cfg(unix)]
        self.pgid.store(spawned_pid, Ordering::Release);
        #[cfg(windows)]
        {
            state.job = Some(win_job);
        }
        self.spawned_by_us.store(true, Ordering::Release);

        let deadline = Instant::now() + self.config.spawn_timeout;
        let mut last_err =
            io::Error::new(io::ErrorKind::TimedOut, "lyon-desktopd did not become ready");
        while Instant::now() < deadline {
            if let Some(ch) = state.child.as_mut()
                && let Ok(Some(st)) = ch.try_wait() {
                    last_err = io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("lyon-desktopd exited prematurely ({st})"),
                    );
                    break;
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
                            #[cfg(unix)]
                            {
                                *self
                                    .owned_socket
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) =
                                    verify_and_capture_owned_socket(
                                        &self.config.socket_path,
                                        spawned_pid,
                                    );
                            }
                            let arc = Arc::new(client);
                            state.ipc = Some(Arc::clone(&arc));
                            return Ok(arc);
                        }
                        Ok(resp) => {
                            last_err = io::Error::other(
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

        // Cleanup while STILL holding the unified lifecycle lock so no concurrent spawn/shutdown can interleave!
        // Only arm `owned_socket` if positive peer-credential proof confirms our spawned PID owns the socket.
        #[cfg(unix)]
        {
            let mut guard = self
                .owned_socket
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = verify_and_capture_owned_socket(&self.config.socket_path, spawned_pid);
            }
        }
        let cleanup_res = self.cleanup_locked(&mut state).await;
        if let Err(ce) = cleanup_res {
            state.cleanup_pending = true;
            Err(io::Error::new(
                last_err.kind(),
                format!("{last_err}; daemon cleanup failed: {ce}"),
            ))
        } else {
            state.cleanup_pending = false;
            Err(last_err)
        }
    }

    pub async fn ensure_connected(&self) -> io::Result<()> {
        let _ = self.ensure_connected_arc().await?;
        Ok(())
    }

    /// Executes a raw RPC against `lyon-desktopd` (lazily connecting/spawning under unified lock).
    pub async fn call_raw(
        &self,
        method: DesktopMethod,
        params: serde_json::Value,
        safety_context: SafetyContext,
    ) -> io::Result<DesktopRpcResponse> {
        let client = self.ensure_connected_arc().await?;
        let req = DesktopRpcRequest::new(client.alloc_id(), method, params, safety_context);
        client.call_timeout(&req, self.config.rpc_timeout).await
    }

    /// Cleanly terminates any managed `lyon-desktopd` daemon, confirms reap before disarming
    /// `child`/`pgid`, and unlinks ONLY our `(dev, ino)`-verified Unix socket. Safe to retry.
    pub async fn shutdown(&self) -> io::Result<()> {
        let mut state = self.lifecycle.lock().await;
        state.shutting_down = true;
        let res = self.cleanup_locked(&mut state).await;
        if res.is_ok() {
            state.shutting_down = false;
            state.cleanup_pending = false;
        } else {
            state.cleanup_pending = true;
        }
        res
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
        if let Ok(mut guard) = self.lifecycle.try_lock()
            && let Some(child) = guard.child.as_mut() {
                let _ = child.start_kill();
            }
        #[cfg(unix)]
        {
            let owned = self
                .owned_socket
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(ident) = owned {
                let _ = unlink_verified_owned_socket(&ident);
            }
        }
    }
}


#[cfg(all(test, unix))]
mod r3_hardening_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    #[test]
    fn peercred_positive_ownership_only_arms_for_matching_pid() {
        let dir = std::env::temp_dir().join(format!(
            "lyon_p2_r3_peercred_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.join("test.sock");
        let _listener = UnixListener::bind(&sock).unwrap();

        let my_pid = std::process::id();
        // Wrong PID must NEVER arm socket ownership!
        assert!(
            verify_and_capture_owned_socket(&sock, my_pid.saturating_add(999_999)).is_none(),
            "socket owned by another PID must never be armed for unlink"
        );
        // Exact matching PID positively proves ownership!
        let ident = verify_and_capture_owned_socket(&sock, my_pid)
            .expect("matching peer PID must prove socket ownership");
        assert_eq!(ident.path, sock);

        drop(_listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_unlink_retains_owned_socket_and_blocks_reconnect_until_retry_succeeds() {
        let dir = std::env::temp_dir().join(format!(
            "lyon_p2_r3_retry_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.join("owned.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let ident = verify_and_capture_owned_socket(&sock, std::process::id())
            .expect("positive socket ownership");
        drop(listener);

        let cfg = DesktopClientConfig {
            socket_path: sock.clone(),
            auto_spawn: false,
            ..DesktopClientConfig::default()
        };
        let client = ManagedDesktopClient::new(cfg);
        *client
            .owned_socket
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ident);

        // Make parent dir read-only (`0o500`) so unlink fails with EACCES.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let err = client
            .shutdown()
            .await
            .expect_err("unlink in read-only dir must return error");
        assert!(
            err.to_string().contains("Permission denied") || err.kind() == io::ErrorKind::Other,
            "unexpected err: {err}"
        );
        // Owned socket MUST still be retained for retry!
        assert!(
            client
                .owned_socket
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some(),
            "owned_socket must be retained when unlink fails"
        );
        // Pending cleanup MUST block reconnect/respawn!
        let blocked = client
            .ensure_connected()
            .await
            .expect_err("pending cleanup must block reconnect/respawn");
        assert_eq!(blocked.kind(), io::ErrorKind::BrokenPipe);

        // Restore write permission on dir and retry shutdown: unlink now succeeds & clears owned_socket!
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        client
            .shutdown()
            .await
            .expect("retry shutdown must succeed once dir is writable");
        assert!(
            client
                .owned_socket
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none(),
            "owned_socket must clear after confirmed unlink"
        );
        assert!(!sock.exists(), "owned socket must be unlinked on retry");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn armed_pgid_blocks_reconnect_and_respawn() {
        let cfg = DesktopClientConfig {
            socket_path: std::env::temp_dir().join("lyon_p2_nonexistent_r3.sock"),
            auto_spawn: false,
            ..DesktopClientConfig::default()
        };
        let client = ManagedDesktopClient::new(cfg);
        client.pgid.store(999_999, Ordering::Release);
        let err = client
            .ensure_connected()
            .await
            .expect_err("armed unreaped pgid must block reconnect/respawn");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        client.pgid.store(0, Ordering::Release);
    }

    #[tokio::test]
    async fn foreign_socket_replacement_returns_error_and_keeps_fail_closed_state() {
        let dir = std::env::temp_dir().join(format!(
            "lyon_p2_r4_foreign_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.join("owned.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let ident = verify_and_capture_owned_socket(&sock, std::process::id())
            .expect("positive socket ownership");
        drop(listener);
        std::fs::remove_file(&sock).unwrap();

        // Replace path with a foreign regular file (different inode & file type).
        std::fs::write(&sock, b"foreign").unwrap();

        let cfg = DesktopClientConfig {
            socket_path: sock.clone(),
            auto_spawn: false,
            ..DesktopClientConfig::default()
        };
        let client = ManagedDesktopClient::new(cfg);
        *client
            .owned_socket
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ident);

        let err = client
            .shutdown()
            .await
            .expect_err("foreign replacement at owned socket path must fail closed");
        assert!(
            err.to_string().contains("identity changed or was replaced"),
            "unexpected err: {err}"
        );
        // Foreign file must remain untouched, owned_socket retained, and reconnect blocked!
        assert_eq!(std::fs::read(&sock).unwrap(), b"foreign");
        assert!(
            client
                .owned_socket
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        );
        assert_eq!(
            client
                .ensure_connected()
                .await
                .expect_err("fail-closed cleanup state must block reconnect")
                .kind(),
            io::ErrorKind::BrokenPipe
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
