//! Out-of-process JSON-RPC 2.0 plugin host with TOCTOU-free SHA-256 lock enforcement.
//!
//! Security & reliability guarantees:
//! - Blocker 1: Trusted launcher only (direct executable or exact `[trusted_interpreter, staged_path]`,
//!   ZERO arbitrary interpreter flags like `-c`/`-e`), plus `env_clear()` with minimal safe allowlist.
//! - Blocker 2: `O_NOFOLLOW` fd open + fstat regular-file check + hash opened fd directly + unique
//!   `create_dir` (`0700`) + `create_new` (`O_EXCL`, `0500`) + re-hash + RAII cleanup.
//! - Blocker 4: Single async mutex serializing full RPC transaction (lock + write + read) under one deadline.
//! - Blocker 5: Bounded shutdown notification, Unix `-pgid` `SIGKILL` + Windows Job Object
//!   (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), confirmed reap, and cleanup error propagation.

use lyon_contracts::{validate, Violation};
use lyon_protocol::plugins::{
    PluginLockEntry, PluginLockfile, PluginManifest, PluginRpcHandshake, PluginRuntime,
    PluginToolInvoke,
};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

/// JSON-RPC plugin host protocol version.
pub const PROTOCOL_VERSION: u32 = 1;
/// Default spawn/initialize handshake timeout (ms).
pub const DEFAULT_SPAWN_TIMEOUT_MS: u64 = 5_000;
/// Default RPC call timeout (ms).
pub const DEFAULT_CALL_TIMEOUT_MS: u64 = 30_000;
/// Canonical hook methods supported by plugins.
pub const HOOK_BEFORE_TOOL: &str = "hooks/before_tool";
pub const HOOK_AFTER_TOOL: &str = "hooks/after_tool";
pub const HOOK_ON_STEER: &str = "hooks/on_steer";
pub const HOOKS: &[&str] = &[HOOK_BEFORE_TOOL, HOOK_AFTER_TOOL, HOOK_ON_STEER];
/// Maximum JSON-RPC response frame accepted from a plugin (4 MiB).
pub const MAX_RPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
const STDERR_TAIL_MAX: usize = 8 * 1024;
const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SYSTEMROOT",
    "COMSPEC",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginError {
    Lock(Violation),
    ShaMismatch {
        expected: String,
        actual: String,
        path: PathBuf,
    },
    Io(String),
    Timeout(String),
    Crashed {
        status: String,
        stderr: String,
    },
    Protocol(String),
    InvalidResponse(Violation),
    Cleanup(String),
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lock(v) => write!(f, "invalid plugin lock entry: {} ({})", v.detail, v.code),
            Self::ShaMismatch { expected, actual, path } => {
                write!(f, "sha256 mismatch for {}: expected {expected}, got {actual}", path.display())
            }
            Self::Io(msg) => write!(f, "plugin i/o error: {msg}"),
            Self::Timeout(msg) => write!(f, "plugin timed out: {msg}"),
            Self::Crashed { status, stderr } => {
                if stderr.is_empty() {
                    write!(f, "plugin exited unexpectedly ({status})")
                } else {
                    write!(f, "plugin exited unexpectedly ({status}): {stderr}")
                }
            }
            Self::Protocol(msg) => write!(f, "plugin protocol error: {msg}"),
            Self::InvalidResponse(v) => write!(f, "plugin response violates contract: {} ({})", v.detail, v.code),
            Self::Cleanup(msg) => write!(f, "plugin cleanup failed: {msg}"),
        }
    }
}

impl std::error::Error for PluginError {}

fn io_err(e: impl std::fmt::Display) -> PluginError {
    PluginError::Io(e.to_string())
}

fn json_of<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("contract type serializes")
}

/// Opens a regular non-symlink file via `O_NOFOLLOW` (Unix) and reads all bytes + computes SHA-256
/// directly from the opened file descriptor (zero pathname TOCTOU).
const DEFAULT_MAX_PLUGIN_FILE_BYTES: usize = 32 * 1024 * 1024;

#[cfg(windows)]
fn verify_windows_handle_regular_non_reparse(file: &std::fs::File, path: &Path) -> Result<(), PluginError> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut core::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let mut info: ByHandleFileInformation = unsafe { core::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(PluginError::Io(format!(
            "GetFileInformationByHandle failed on {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    if (info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0
    {
        return Err(PluginError::Io(format!(
            "refusing Windows reparse/directory plugin entrypoint: {}",
            path.display()
        )));
    }
    Ok(())
}

fn read_regular_nofollow_and_hash(path: &Path) -> Result<(Vec<u8>, String), PluginError> {
    read_regular_nofollow_and_hash_bounded(path, DEFAULT_MAX_PLUGIN_FILE_BYTES)
}

fn read_regular_nofollow_and_hash_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<(Vec<u8>, String), PluginError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW | O_NONBLOCK so symlinks fail atomically and FIFOs cannot block before fstat!
        #[cfg(target_os = "linux")]
        const NOFOLLOW_NONBLOCK: i32 = 0o400_000 | 0o4_000;
        #[cfg(target_os = "macos")]
        const NOFOLLOW_NONBLOCK: i32 = 0x0100 | 0x0004;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return Err(PluginError::Io(
            "unsupported Unix OS without verified O_NOFOLLOW|O_NONBLOCK".into(),
        ));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        opts.custom_flags(NOFOLLOW_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT (0x00200000): zero pre-open symlink_metadata TOCTOU!
        opts.custom_flags(0x0020_0000);
    }
    #[cfg(all(not(unix), not(windows)))]
    return Err(PluginError::Io(
        "unsupported platform for no-follow plugin entrypoint verification".into(),
    ));

    let file = opts
        .open(path)
        .map_err(|e| PluginError::Io(format!("{}: {e}", path.display())))?;
    #[cfg(windows)]
    verify_windows_handle_regular_non_reparse(&file, path)?;

    let meta = file
        .metadata()
        .map_err(|e| PluginError::Io(format!("{}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(PluginError::Io(format!(
            "refusing non-regular plugin entrypoint: {}",
            path.display()
        )));
    }
    if meta.len() > max_bytes as u64 {
        return Err(PluginError::Protocol(format!(
            "plugin entrypoint exceeds max_bytes ({} > {max_bytes}): {}",
            meta.len(),
            path.display()
        )));
    }
    let cap = (meta.len() as usize).min(max_bytes);
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(cap)
        .map_err(|e| PluginError::Io(format!("allocation failed: {e}")))?;
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| PluginError::Io(format!("{}: {e}", path.display())))?;
    if bytes.len() > max_bytes {
        return Err(PluginError::Protocol(format!(
            "plugin entrypoint grew past max_bytes ({} > {max_bytes}): {}",
            bytes.len(),
            path.display()
        )));
    }
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let hex: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((bytes, hex))
}

/// Computes lowercase 64-char SHA-256 hex digest of a regular non-symlink file.
pub fn compute_file_sha256(path: &Path) -> std::io::Result<String> {
    let (_, hex) = read_regular_nofollow_and_hash(path)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(hex)
}

/// Verifies `entry` against the contract and compares its pinned SHA-256 to bytes read directly
/// from an `O_NOFOLLOW`-opened regular file descriptor.
pub fn verify_plugin_lock_bytes(entry: &PluginLockEntry, entrypoint: &Path) -> Result<Vec<u8>, PluginError> {
    verify_plugin_lock_bytes_bounded(entry, entrypoint, DEFAULT_MAX_PLUGIN_FILE_BYTES)
}

pub fn verify_plugin_lock_bytes_bounded(
    entry: &PluginLockEntry,
    entrypoint: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, PluginError> {
    validate("plugins", "PluginLockEntry", &json_of(entry)).map_err(PluginError::Lock)?;
    let (bytes, actual) = read_regular_nofollow_and_hash_bounded(entrypoint, max_bytes)?;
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

pub fn verify_lockfile(lock: &PluginLockfile) -> Result<(), PluginError> {
    validate("plugins", "PluginLockfile", &json_of(lock)).map_err(PluginError::Lock)
}

pub fn pin_entry(
    name: &str,
    version: &str,
    git_commit: &str,
    runtime: PluginRuntime,
    permissions: &[String],
    entrypoint: &Path,
) -> Result<PluginLockEntry, PluginError> {
    let (_, sha256) = read_regular_nofollow_and_hash(entrypoint)?;
    let entry = PluginLockEntry {
        name: name.into(),
        version: version.into(),
        sha256,
        git_commit: git_commit.into(),
        permissions: permissions.to_vec(),
        runtime: Some(runtime),
        source_url: None,
    };
    verify_plugin_lock(&entry, entrypoint)?;
    Ok(entry)
}

/// Creates a unique private `0700` directory via exclusive `create_dir` (never `create_dir_all`),
/// writes verified bytes via `create_new(true)` (`O_EXCL`), sets `0500` on Unix, and re-verifies
/// the staged file via fd-backed SHA-256.
fn stage_verified_entrypoint(
    entry: &PluginLockEntry,
    entrypoint: &Path,
    bytes: &[u8],
) -> Result<(PathBuf, PathBuf), PluginError> {
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);
    let mut stage_dir = None;
    for attempt in 0..32u64 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = std::env::temp_dir().join(format!(
            "lyon-plugin-{}-{seq}-{nanos:x}-{attempt}",
            std::process::id()
        ));
        #[allow(unused_mut)]
        let mut dir_builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir_builder.mode(0o700);
        }
        match dir_builder.create(&candidate) {
            Ok(()) => {
                stage_dir = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_err(e)),
        }
    }
    let stage_dir = stage_dir.ok_or_else(|| PluginError::Io("unable to allocate unique staging dir".into()))?;
    let fname = entrypoint
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains('\\') && *n != "." && *n != "..")
        .unwrap_or("plugin.bin");
    let staged_path = stage_dir.join(fname);

    let write_res = (|| -> Result<(), PluginError> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Create atomically with mode 0o500: POSIX allows writing through the already-open
            // O_WRONLY fd while guaranteeing no post-create writable window ever exists on disk.
            opts.mode(0o500);
        }
        let mut f = opts.open(&staged_path).map_err(io_err)?;
        use std::io::Write;
        f.write_all(bytes).map_err(io_err)?;
        f.sync_all().map_err(io_err)?;
        drop(f);
        let (_, rechecked) = read_regular_nofollow_and_hash(&staged_path)?;
        if rechecked != entry.sha256 {
            return Err(PluginError::ShaMismatch {
                expected: entry.sha256.clone(),
                actual: rechecked,
                path: staged_path.clone(),
            });
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = remove_staging_dir(&stage_dir);
        return Err(e);
    }
    Ok((stage_dir, staged_path))
}

fn remove_staging_dir(dir: &Path) -> Result<(), PluginError> {
    if !dir.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        if let Ok(rd) = std::fs::read_dir(dir) {
            for ent in rd.flatten() {
                let _ = std::fs::set_permissions(ent.path(), std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for ent in rd.flatten() {
                if let Ok(meta) = std::fs::metadata(ent.path()) {
                    let mut p = meta.permissions();
                    p.set_readonly(false);
                    let _ = std::fs::set_permissions(ent.path(), p);
                }
            }
        }
    }
    std::fs::remove_dir_all(dir).map_err(|e| PluginError::Cleanup(format!("remove {}: {e}", dir.display())))
}

/// Strictly validates and constructs the launch argv:
/// - Direct executable: `[entrypoint]` -> `[staged_path]`
/// - Trusted interpreter: `[trusted_interpreter, entrypoint]` -> `[trusted_interpreter, staged_path]`
/// Any extra interpreter flags (e.g. `python3 -c evil <entrypoint>`) are REJECTED fail-closed.
fn build_trusted_launch_argv(
    cmd_args: &[String],
    entrypoint: &Path,
    staged_path: &Path,
) -> Result<(String, Vec<String>), PluginError> {
    let ep_str = entrypoint.to_string_lossy();
    let staged_str = staged_path.to_string_lossy().into_owned();
    match cmd_args {
        [only] if only == ep_str.as_ref() => Ok((staged_str, Vec::new())),
        [interp, target] if target == ep_str.as_ref() => {
            let resolved = resolve_trusted_interpreter(interp)?;
            Ok((resolved.to_string_lossy().into_owned(), vec![staged_str]))
        }
        _ => Err(PluginError::Protocol(
            "cmd_args must be strictly [entrypoint] or [trusted_interpreter, entrypoint] with no extra flags".into(),
        )),
    }
}

/// Normalizes Windows verbatim (`\\?\` / `\\?\UNC\`) prefixes and path separators for reliable
/// trusted-directory comparisons after `std::fs::canonicalize`.
#[cfg(any(windows, test))]
fn normalize_windows_dir(raw: &str) -> String {
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    stripped.replace('/', r"\").trim_end_matches('\\').to_ascii_lowercase()
}

fn is_trusted_interpreter_dir(parent: &Path) -> bool {
    let s = parent.to_string_lossy();
    #[cfg(unix)]
    {
        matches!(
            s.as_ref(),
            "/usr/bin" | "/bin" | "/usr/local/bin" | "/opt/homebrew/bin"
        )
    }
    #[cfg(windows)]
    {
        let lower = normalize_windows_dir(&s);
        lower == r"c:\windows\system32"
            || lower == r"c:\windows\syswow64"
            || lower.starts_with(r"c:\program files\python")
            || lower == r"c:\program files\nodejs"
            || lower.starts_with(r"c:\program files\nodejs\")
            || lower == r"c:\program files\git\usr\bin"
            || lower == r"c:\program files\git\bin"
    }
}

/// Validates the *canonical* executable filename (after symlink resolution) against approved
/// interpreter identities so a symlink named `python3` pointing to `/usr/bin/cat` is rejected.
fn is_approved_canonical_interpreter_name(canon_base: &str) -> bool {
    let lower = canon_base.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "python" | "python3" | "python.exe" | "python3.exe" | "node" | "node.exe" | "sh" | "bash" | "dash"
    ) {
        return true;
    }
    // Versioned Python executables resolved from `/usr/bin/python3` (e.g. `python3.12`, `python3.14`, `python3.12.exe`).
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    if let Some(rest) = stem.strip_prefix("python3.") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Verifies that `bytes` (or a file) begins with a valid Windows PE (`MZ` + `PE\0\0`) header.
#[cfg(any(windows, test))]
fn is_valid_windows_pe_file(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut dos = [0u8; 64];
    if f.read_exact(&mut dos).is_err() || &dos[0..2] != b"MZ" {
        return false;
    }
    let pe_offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]) as u64;
    if pe_offset < 64 || pe_offset > 16 * 1024 * 1024 {
        return false;
    }
    if f.seek(SeekFrom::Start(pe_offset)).is_err() {
        return false;
    }
    let mut sig = [0u8; 4];
    f.read_exact(&mut sig).is_ok() && &sig == b"PE\0\0"
}

fn is_executable_regular_file(path: &Path) -> bool {
    let Ok(lmeta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if lmeta.file_type().is_symlink() || !lmeta.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (lmeta.permissions().mode() & 0o111) != 0 && (lmeta.permissions().mode() & 0o022) == 0
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x0100;
        let attrs = lmeta.file_attributes();
        if (attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_TEMPORARY)) != 0 {
            return false;
        }
        let has_exe_ext = path
            .extension()
            .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("exe"));
        if !has_exe_ext {
            return false;
        }
        // Require canonical parent under an admin-protected Windows system root AND valid MZ/PE header.
        let Ok(canon) = std::fs::canonicalize(path) else {
            return false;
        };
        if !canon.parent().is_some_and(is_trusted_interpreter_dir) {
            return false;
        }
        // Refuse if non-privileged open-for-write succeeds (catches world-writable executables).
        if std::fs::OpenOptions::new().write(true).open(&canon).is_ok() {
            return false;
        }
        is_valid_windows_pe_file(&canon)
    }
}

fn validate_canonical_interpreter(canon: &Path) -> Result<PathBuf, PluginError> {
    if !canon.parent().is_some_and(is_trusted_interpreter_dir) {
        return Err(PluginError::Protocol(format!(
            "plugin interpreter '{}' resolved outside trusted system directories",
            canon.display()
        )));
    }
    let canon_base = canon
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !is_approved_canonical_interpreter_name(&canon_base) {
        return Err(PluginError::Protocol(format!(
            "plugin interpreter '{}' resolved to unapproved canonical executable '{canon_base}'",
            canon.display()
        )));
    }
    if !is_executable_regular_file(canon) {
        return Err(PluginError::Protocol(format!(
            "plugin interpreter '{}' is not a safe executable regular file",
            canon.display()
        )));
    }
    Ok(canon.to_path_buf())
}

/// Resolves an interpreter strictly inside trusted system directories (NEVER consulting `PATH`),
/// validating BOTH the requested name AND the canonical executable identity after symlink resolution.
pub(crate) fn resolve_trusted_interpreter(program: &str) -> Result<PathBuf, PluginError> {
    const ALLOWED: &[&str] = &["python3", "python", "python.exe", "node", "node.exe", "sh", "bash"];
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return Err(PluginError::Protocol("empty plugin interpreter".into()));
    }
    let p = Path::new(trimmed);
    let base = p
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !ALLOWED.contains(&base.as_str()) {
        return Err(PluginError::Protocol(format!(
            "untrusted plugin interpreter: {trimmed}"
        )));
    }

    if !trimmed.contains('/') && !trimmed.contains('\\') {
        #[cfg(unix)]
        let search_dirs: &[&str] = &["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin"];
        #[cfg(windows)]
        let search_dirs: &[&str] = &[
            r"C:\Windows\System32",
            r"C:\Program Files\Python313",
            r"C:\Program Files\Python312",
            r"C:\Program Files\Python311",
            r"C:\Program Files\nodejs",
            r"C:\Program Files\Git\usr\bin",
        ];
        for dir in search_dirs {
            let candidate = Path::new(dir).join(trimmed);
            if let Ok(canon) = std::fs::canonicalize(&candidate) {
                if let Ok(valid) = validate_canonical_interpreter(&canon) {
                    return Ok(valid);
                }
            }
        }
        return Err(PluginError::Protocol(format!(
            "trusted interpreter '{trimmed}' not found in trusted system directories"
        )));
    }

    if !p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(PluginError::Protocol(format!(
            "untrusted non-absolute plugin interpreter: {trimmed}"
        )));
    }
    let canon = std::fs::canonicalize(p).map_err(|e| {
        PluginError::Protocol(format!("unresolvable plugin interpreter '{trimmed}': {e}"))
    })?;
    validate_canonical_interpreter(&canon)
}

// --------------------------------------------------------------------------- Windows Job Object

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
    fn attach(child: &Child) -> Result<Self, PluginError> {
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
        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
        let Some(raw_proc) = child.raw_handle() else {
            return Err(PluginError::Io("child has no Windows process handle".into()));
        };
        unsafe {
            let job = CreateJobObjectW(core::ptr::null_mut(), core::ptr::null());
            if job.is_null() {
                return Err(PluginError::Io("CreateJobObjectW failed".into()));
            }
            let mut info: JobObjectExtendedLimitInformation = core::mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&info as *const JobObjectExtendedLimitInformation).cast(),
                core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            ) == 0
            {
                let _ = CloseHandle(job);
                return Err(PluginError::Io("SetInformationJobObject failed".into()));
            }
            if AssignProcessToJobObject(job, raw_proc) == 0 {
                let _ = CloseHandle(job);
                return Err(PluginError::Io("AssignProcessToJobObject failed".into()));
            }
            Ok(Self { handle: job })
        }
    }

    /// Resumes all suspended threads belonging to `pid` (spawned with `CREATE_SUSPENDED`)
    /// after the process has been safely bound to this Job Object.
    fn resume_process_threads(pid: u32) -> Result<(), PluginError> {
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
                return Err(PluginError::Io("CreateToolhelp32Snapshot failed".into()));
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
                return Err(PluginError::Io(format!("no suspended primary thread resumed for pid {pid}")));
            }
            Ok(())
        }
    }

    fn terminate_and_close(&mut self) -> Result<(), PluginError> {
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
                    return Err(PluginError::Cleanup("CloseHandle(JobObject) failed".into()));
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

// --------------------------------------------------------------------------- host

struct PluginIo {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// A live, SHA-256 verified, process-isolated JSON-RPC 2.0 plugin host.
pub struct OutOfProcPluginHost {
    manifest: PluginManifest,
    protocol_version: u32,
    plugin_name: String,
    entrypoint: PathBuf,
    /// Single mutex serializing every full RPC transaction (write + read) so concurrent callers
    /// never steal or drop each other's responses.
    io: Mutex<Option<PluginIo>>,
    child: Mutex<Option<Child>>,
    #[cfg(unix)]
    pgid: AtomicU32,
    #[cfg(windows)]
    job: Mutex<Option<WinJobGuard>>,
    next_id: AtomicU64,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    stderr_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stage_dir: std::sync::Mutex<Option<PathBuf>>,
    closed: AtomicBool,
}

impl OutOfProcPluginHost {
    pub async fn spawn_verified(
        entry: &PluginLockEntry,
        entrypoint: &Path,
        cmd_args: &[String],
        timeout_ms: u32,
    ) -> Result<Self, PluginError> {
        let verified_bytes = verify_plugin_lock_bytes(entry, entrypoint)?;
        let (stage_dir, staged_path) = stage_verified_entrypoint(entry, entrypoint, &verified_bytes)?;
        let (program, args) = match build_trusted_launch_argv(cmd_args, entrypoint, &staged_path) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = remove_staging_dir(&stage_dir);
                return Err(e);
            }
        };
        let deadline = Duration::from_millis(timeout_ms.max(1) as u64);

        let (stdin, stdout, stderr, child) = match spawn_child(&program, &args).await {
            Ok(parts) => parts,
            Err(e) => {
                let _ = remove_staging_dir(&stage_dir);
                return Err(e);
            }
        };
        #[cfg(unix)]
        let pgid = child.id();

        #[cfg(windows)]
        let job = {
            let pid = child.id().ok_or_else(|| PluginError::Io("spawned Windows child missing pid".into()))?;
            match WinJobGuard::attach(&child) {
                Ok(mut j) => {
                    if let Err(e) = WinJobGuard::resume_process_threads(pid) {
                        let _ = j.terminate_and_close();
                        let mut c = child;
                        let _ = kill_and_reap(&mut c, None).await;
                        let _ = remove_staging_dir(&stage_dir);
                        return Err(e);
                    }
                    Some(j)
                }
                Err(e) => {
                    let mut c = child;
                    let _ = kill_and_reap(&mut c, None).await;
                    let _ = remove_staging_dir(&stage_dir);
                    return Err(e);
                }
            }
        };

        let stderr_tail: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let stderr_task = stderr.map(|mut err| {
            let tail = Arc::clone(&stderr_tail);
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
            io: Mutex::new(Some(PluginIo { stdin, stdout })),
            child: Mutex::new(Some(child)),
            #[cfg(unix)]
            pgid: AtomicU32::new(pgid.unwrap_or(0)),
            #[cfg(windows)]
            job: Mutex::new(job),
            next_id: AtomicU64::new(1),
            stderr_tail,
            stderr_task: Mutex::new(stderr_task),
            stage_dir: std::sync::Mutex::new(Some(stage_dir)),
            closed: AtomicBool::new(false),
        };

        match host.handshake(deadline).await {
            Ok(()) => Ok(host),
            Err(e) => {
                let cleanup_res = host.force_kill_and_cleanup().await;
                Err(attach_cleanup_error(e, cleanup_res))
            }
        }
    }

    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    pub fn plugin_name(&self) -> &str {
        &self.plugin_name
    }

    pub fn entrypoint(&self) -> &Path {
        &self.entrypoint
    }

    fn alloc_id(&self) -> String {
        format!("rpc-{}", self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    async fn handshake(&mut self, deadline: Duration) -> Result<(), PluginError> {
        let params = json!({
            "protocol_version": 1,
            "host_pid": std::process::id(),
        });
        let result = self.call_raw("initialize", Some(params), deadline).await?;
        let hs: PluginRpcHandshake = serde_json::from_value(result)
            .map_err(|e| PluginError::Protocol(format!("initialize decode: {e}")))?;
        validate("plugins", "PluginRpcHandshake", &json_of(&hs))
            .map_err(PluginError::InvalidResponse)?;
        self.protocol_version = hs.protocol_version;
        self.manifest = hs.manifest;
        Ok(())
    }

    #[cfg(unix)]
    fn armed_pgid(&self) -> Option<u32> {
        let v = self.pgid.load(Ordering::Acquire);
        (v != 0).then_some(v)
    }

    #[cfg(unix)]
    fn disarm_pgid(&self) {
        self.pgid.store(0, Ordering::Release);
    }

    async fn force_kill_and_cleanup(&self) -> Result<(), PluginError> {
        self.closed.store(true, Ordering::SeqCst);
        let mut errors = Vec::new();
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
                // Borrow `&mut child` so if bounded reap fails, BOTH `child` and `pgid` remain armed.
                match kill_and_reap(child, pgid_opt).await {
                    Ok(()) => {
                        *child_guard = None;
                        #[cfg(unix)]
                        self.disarm_pgid();
                    }
                    Err(e) => {
                        errors.push(e.to_string());
                    }
                }
            } else {
                #[cfg(unix)]
                if let Some(pg) = pgid_opt {
                    match signal_pgid_kill(pg) {
                        Ok(()) => self.disarm_pgid(),
                        Err(e) => errors.push(e.to_string()),
                    }
                }
            }
        }
        self.io.lock().await.take();
        if let Some(handle) = self.stderr_task.lock().await.take() {
            handle.abort();
        }
        if let Err(e) = self.cleanup_stage_dir() {
            errors.push(e.to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(PluginError::Cleanup(errors.join("; ")))
        }
    }

    fn cleanup_stage_dir(&self) -> Result<(), PluginError> {
        let mut guard = self
            .stage_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(dir) = guard.as_ref() else {
            return Ok(());
        };
        // Retain ownership in `self.stage_dir` if removal fails so caller/Drop can retry.
        remove_staging_dir(dir)?;
        *guard = None;
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    async fn write_frame(stdin: &mut ChildStdin, msg: &Value) -> Result<(), PluginError> {
        let mut bytes = serde_json::to_vec(msg).map_err(|e| PluginError::Protocol(e.to_string()))?;
        bytes.push(b'\n');
        stdin.write_all(&bytes).await.map_err(io_err)?;
        stdin.flush().await.map_err(io_err)
    }

    async fn read_bounded_line(reader: &mut BufReader<ChildStdout>) -> Result<Option<String>, PluginError> {
        let mut buf = Vec::new();
        loop {
            let available = reader.fill_buf().await.map_err(io_err)?;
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

    /// Serializes the full RPC transaction (mutex acquisition + write + read) under one single deadline.
    async fn call_raw(&self, method: &str, params: Option<Value>, deadline: Duration) -> Result<Value, PluginError> {
        if self.is_closed() {
            return Err(PluginError::Protocol("plugin host is closed".into()));
        }
        let id = self.alloc_id();
        let mut req = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(p) = params {
            req["params"] = p;
        }
        let tx_future = async {
            let mut guard = self.io.lock().await;
            let io = guard
                .as_mut()
                .ok_or_else(|| PluginError::Protocol("plugin host is closed".into()))?;
            Self::write_frame(&mut io.stdin, &req).await?;
            loop {
                let Some(line) = Self::read_bounded_line(&mut io.stdout).await? else {
                    return Ok(None);
                };
                let value: Value = serde_json::from_str(line.trim())
                    .map_err(|e| PluginError::Protocol(format!("non-JSON line from plugin: {e}")))?;
                match value.get("id").and_then(Value::as_str) {
                    Some(i) if i == id => {
                        if let Some(err) = value.get("error") && !err.is_null() {
                            return Err(PluginError::Protocol(format!("{method} error: {err}")));
                        }
                        let res = value
                            .get("result")
                            .cloned()
                            .ok_or_else(|| PluginError::Protocol(format!("{method} response lacks result")))?;
                        return Ok(Some(res));
                    }
                    None => continue, // notification
                    Some(other) => {
                        return Err(PluginError::Protocol(format!(
                            "out-of-order response id {other} (expected {id})"
                        )));
                    }
                }
            }
        };

        match timeout(deadline, tx_future).await {
            Err(_) => {
                let cleanup_res = self.force_kill_and_cleanup().await;
                let stderr = self.stderr_snapshot().await;
                Err(attach_cleanup_error(
                    PluginError::Timeout(format!("{method} ({})", truncate(&stderr, 200))),
                    cleanup_res,
                ))
            }
            Ok(Ok(Some(res))) => Ok(res),
            Ok(Ok(None)) => {
                let (status, stderr) = self.exit_status_and_stderr().await;
                let cleanup_res = self.force_kill_and_cleanup().await;
                Err(attach_cleanup_error(
                    PluginError::Crashed { status, stderr },
                    cleanup_res,
                ))
            }
            Ok(Err(e)) => {
                let cleanup_res = self.force_kill_and_cleanup().await;
                Err(attach_cleanup_error(e, cleanup_res))
            }
        }
    }

    pub async fn invoke_tool(
        &self,
        request_id: &str,
        tool_name: &str,
        arguments: Value,
        turn_id: Option<&str>,
        timeout_ms: u32,
    ) -> Result<PluginToolInvoke, PluginError> {
        let deadline = Duration::from_millis(timeout_ms.clamp(1, 600_000) as u64);
        let params = json!({
            "request_id": request_id,
            "tool_name": tool_name,
            "arguments": arguments,
            "turn_id": turn_id,
            "timeout_ms": timeout_ms,
        });
        let result = self.call_raw("tools/call", Some(params), deadline).await?;
        let invoke: PluginToolInvoke = serde_json::from_value(result)
            .map_err(|e| PluginError::Protocol(format!("tools/call decode: {e}")))?;
        validate("plugins", "PluginToolInvoke", &json_of(&invoke))
            .map_err(PluginError::InvalidResponse)?;
        if invoke.request_id != request_id || invoke.tool_name != tool_name {
            return Err(PluginError::Protocol("tools/call response does not match request".into()));
        }
        Ok(invoke)
    }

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

    /// Bounded graceful shutdown: sends `shutdown` notification under a 500ms timeout, waits up to
    /// 1.5s, kills entire process group / Windows Job Object if still alive, confirms reap, and
    /// removes staging directory — propagating any reap or cleanup error.
    pub async fn shutdown(&self) -> Result<(), PluginError> {
        self.shutdown_with_budgets(
            Duration::from_millis(500),
            Duration::from_millis(1_500),
            Duration::from_secs(2),
        )
        .await
    }

    async fn shutdown_with_budgets(
        &self,
        notify_budget: Duration,
        wait_budget: Duration,
        reap_budget: Duration,
    ) -> Result<(), PluginError> {
        let already_closed = self.is_closed();
        let has_child = self.child.lock().await.is_some();
        #[cfg(unix)]
        let has_pgid = self.armed_pgid().is_some();
        #[cfg(not(unix))]
        let has_pgid = false;
        // Only short-circuit when BOTH closed AND no child/pgid remains armed; otherwise retry
        // termination and reap to guarantee zero leaked descendants/zombies.
        if already_closed && !has_child && !has_pgid {
            return self.cleanup_stage_dir();
        }

        let notified = if already_closed {
            true
        } else {
            timeout(notify_budget, async {
                let mut guard = self.io.lock().await;
                if let Some(io) = guard.as_mut() {
                    let n = json!({"jsonrpc": "2.0", "method": "shutdown"});
                    Self::write_frame(&mut io.stdin, &n).await.is_ok()
                } else {
                    false
                }
            })
            .await
            .unwrap_or(false)
        };

        let mut errors = Vec::new();
        let mut child_guard = self.child.lock().await;
        #[cfg(unix)]
        let pgid_opt = self.armed_pgid();
        #[cfg(not(unix))]
        let pgid_opt: Option<u32> = None;

        if let Some(child) = child_guard.as_mut() {
            let waited = if already_closed {
                Err(())
            } else {
                timeout(wait_budget, child.wait()).await.map_err(|_| ())
            };
            match waited {
                Ok(Ok(_)) => {
                    // Leader is confirmed reaped; clear `child` handle, then sweep process group
                    // using spawn-time `pgid` and disarm ONLY if signaling succeeds.
                    *child_guard = None;
                    #[cfg(unix)]
                    if let Some(pg) = pgid_opt {
                        match signal_pgid_kill(pg) {
                            Ok(()) => self.disarm_pgid(),
                            Err(e) => errors.push(e.to_string()),
                        }
                    }
                }
                Ok(Err(e)) => {
                    errors.push(format!("wait failed: {e}"));
                    match kill_and_reap_with_timeout(child, pgid_opt, reap_budget).await {
                        Ok(()) => {
                            *child_guard = None;
                            #[cfg(unix)]
                            self.disarm_pgid();
                        }
                        Err(ke) => errors.push(ke.to_string()),
                    }
                }
                Err(()) => {
                    match kill_and_reap_with_timeout(child, pgid_opt, reap_budget).await {
                        Ok(()) => {
                            *child_guard = None;
                            #[cfg(unix)]
                            self.disarm_pgid();
                        }
                        Err(ke) => errors.push(ke.to_string()),
                    }
                }
            }
        } else {
            #[cfg(unix)]
            if let Some(pg) = pgid_opt {
                match signal_pgid_kill(pg) {
                    Ok(()) => self.disarm_pgid(),
                    Err(e) => errors.push(e.to_string()),
                }
            }
        }
        drop(child_guard);

        #[cfg(windows)]
        if let Some(mut job) = self.job.lock().await.take() {
            if let Err(e) = job.terminate_and_close() {
                errors.push(e.to_string());
            }
        }

        self.io.lock().await.take();
        self.closed.store(true, Ordering::SeqCst);
        if let Some(handle) = self.stderr_task.lock().await.take() {
            handle.abort();
        }
        if let Err(e) = self.cleanup_stage_dir() {
            errors.push(e.to_string());
        }
        if !errors.is_empty() {
            return Err(PluginError::Cleanup(errors.join("; ")));
        }
        if !notified {
            return Err(PluginError::Protocol(
                "shutdown notification timed out or failed; process group terminated".into(),
            ));
        }
        Ok(())
    }

    pub async fn child_pid(&self) -> Option<u32> {
        self.child.lock().await.as_ref().and_then(|c| c.id())
    }
}

fn attach_cleanup_error(primary: PluginError, cleanup: Result<(), PluginError>) -> PluginError {
    let Err(ce) = cleanup else {
        return primary;
    };
    match primary {
        PluginError::Timeout(msg) => PluginError::Timeout(format!("{msg}; cleanup failed: {ce}")),
        PluginError::Protocol(msg) => PluginError::Protocol(format!("{msg}; cleanup failed: {ce}")),
        PluginError::Io(msg) => PluginError::Io(format!("{msg}; cleanup failed: {ce}")),
        PluginError::Crashed { status, stderr } => PluginError::Crashed {
            status,
            stderr: format!("{stderr}; cleanup failed: {ce}"),
        },
        other => PluginError::Cleanup(format!("{other}; cleanup failed: {ce}")),
    }
}

impl Drop for OutOfProcPluginHost {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        {
            let pg = self.pgid.swap(0, Ordering::AcqRel);
            if pg != 0 {
                let _ = signal_pgid_kill(pg);
            }
        }
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.start_kill();
            }
        }
        let _ = self.cleanup_stage_dir();
    }
}

#[cfg(unix)]
fn signal_pgid_kill(pgid: u32) -> Result<(), PluginError> {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    const ESRCH: i32 = 3;
    let p = i32::try_from(pgid).map_err(|_| PluginError::Cleanup(format!("invalid pgid {pgid}")))?;
    if p <= 0 {
        return Err(PluginError::Cleanup(format!("invalid pgid {pgid}")));
    }
    // SAFETY: negative pid targets the isolated process group created by process_group(0).
    let rc = unsafe { kill(-p, SIGKILL) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(ESRCH) {
        Ok(())
    } else {
        Err(PluginError::Cleanup(format!("kill(-{p}, SIGKILL) failed: {err}")))
    }
}

async fn kill_and_reap(child: &mut Child, pgid: Option<u32>) -> Result<(), PluginError> {
    kill_and_reap_with_timeout(child, pgid, Duration::from_secs(2)).await
}

async fn kill_and_reap_with_timeout(
    child: &mut Child,
    pgid: Option<u32>,
    reap_timeout: Duration,
) -> Result<(), PluginError> {
    let mut errs = Vec::new();
    #[cfg(unix)]
    if let Some(pg) = pgid.or_else(|| child.id()) {
        if let Err(e) = signal_pgid_kill(pg) {
            errs.push(e.to_string());
        }
    }
    #[cfg(not(unix))]
    let _ = pgid;
    let _ = child.start_kill();
    if reap_timeout.is_zero() {
        errs.push("reap timed out after SIGKILL".into());
    } else {
        match timeout(reap_timeout, child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => errs.push(format!("reap failed: {e}")),
            Err(_) => errs.push("reap timed out after SIGKILL".into()),
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(PluginError::Cleanup(errs.join("; ")))
    }
}

async fn spawn_child(
    program: &str,
    args: &[String],
) -> Result<(ChildStdin, BufReader<ChildStdout>, Option<tokio::process::ChildStderr>, Child), PluginError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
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
    let mut child = cmd
        .spawn()
        .map_err(|e| PluginError::Io(format!("spawn {program}: {e}")))?;
    let stdin = child.stdin.take().ok_or_else(|| PluginError::Protocol("stdin not piped".into()))?;
    let stdout = child.stdout.take().ok_or_else(|| PluginError::Protocol("stdout not piped".into()))?;
    let stderr = child.stderr.take();
    Ok((stdin, BufReader::new(stdout), stderr, child))
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_owned()
    } else {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

#[cfg(test)]
mod tests {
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

}
