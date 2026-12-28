//! Owner-verified Unix Domain Socket (Linux/macOS) and local-only Windows Named Pipe client.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::timeout;

use crate::wire::{read_frame, write_frame, DesktopRpcRequest, DesktopRpcResponse};

/// Default per-user local IPC endpoint matching `lyon-desktopd`.
pub fn default_ipc_path() -> PathBuf {
    #[cfg(unix)]
    {
        if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
            if !runtime.is_empty() {
                return PathBuf::from(runtime).join("lyon-desktopd.sock");
            }
        }
        let uid = current_uid();
        PathBuf::from(format!("/tmp/lyon-desktopd-{uid}/daemon.sock"))
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"\\.\pipe\lyon-desktopd")
    }
}

#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and always returns the calling process's effective UID.
    unsafe { libc::geteuid() }
}

/// Verifies that a Unix socket path and its parent directory are non-symlinks, owned by the
/// current effective UID, and strictly owner-only (`mode & 0o077 == 0`).
#[cfg(unix)]
pub fn verify_unix_socket_endpoint(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let me = current_uid();
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "socket path has no parent directory")
    })?;
    let pmeta = std::fs::symlink_metadata(parent)?;
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing symlink or non-directory socket parent: {}", parent.display()),
        ));
    }
    if pmeta.uid() != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing foreign-owned socket parent {} (owner={}, euid={me})",
                parent.display(),
                pmeta.uid()
            ),
        ));
    }
    if (pmeta.permissions().mode() & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing non-private socket parent {} (mode {:o})",
                parent.display(),
                pmeta.permissions().mode() & 0o777
            ),
        ));
    }

    let smeta = std::fs::symlink_metadata(path)?;
    if smeta.file_type().is_symlink() || !smeta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing non-socket or symlink IPC endpoint: {}", path.display()),
        ));
    }
    if smeta.uid() != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing foreign-owned IPC socket {} (owner={}, euid={me})",
                path.display(),
                smeta.uid()
            ),
        ));
    }
    if (smeta.permissions().mode() & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing non-private IPC socket {} (mode {:o})",
                path.display(),
                smeta.permissions().mode() & 0o777
            ),
        ));
    }
    Ok(())
}

/// Verifies via kernel peer credentials (`SO_PEERCRED` on Linux / `getpeereid` on macOS) that the
/// remote daemon process runs under the exact same effective UID as this client.
#[cfg(unix)]
fn verify_peer_credentials(stream: &tokio::net::UnixStream) -> io::Result<()> {
    let me = current_uid();
    #[cfg(target_os = "linux")]
    {
        let cred = stream.peer_cred()?;
        if cred.uid() != me {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("peer UID mismatch: peer={}, euid={me}", cred.uid()),
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        // SAFETY: `getpeereid` writes to valid stack pointers for an open Unix domain socket fd.
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if euid != me {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("peer UID mismatch: peer={euid}, euid={me}"),
            ));
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (stream, me);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer credential verification unavailable on this Unix platform",
        ))
    }
}

/// Normalizes and validates a local-only Windows Named Pipe path (`\\.\pipe\<name>`),
/// rejecting remote UNC pipes (`\\server\pipe\...`), `..` traversal, drive prefixes, and any
/// path separators BEFORE normalization.
#[cfg(any(windows, test))]
pub fn normalize_local_windows_pipe_name(path: &Path) -> io::Result<String> {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty Windows pipe name"));
    }
    if trimmed.contains("..") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing traversal in Windows pipe name: {trimmed}"),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix(r"\\.\pipe\") {
        if rest.is_empty()
            || rest == "."
            || rest.contains('\\')
            || rest.contains('/')
            || rest.contains(':')
            || rest.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid Windows local pipe name: {trimmed}"),
            ));
        }
        return Ok(trimmed.to_owned());
    }
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing remote UNC named pipe: {trimmed}"),
        ));
    }
    if trimmed == "."
        || trimmed.contains('\\')
        || trimmed.contains('/')
        || trimmed.contains(':')
        || trimmed.contains('\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing separator/traversal in bare Windows pipe name: {trimmed}"),
        ));
    }
    Ok(format!(r"\\.\pipe\{trimmed}"))
}

#[cfg(unix)]
struct IpcConn(tokio::net::UnixStream);

#[cfg(windows)]
struct IpcConn(tokio::net::windows::named_pipe::NamedPipeClient);

/// Persistent, serialized local IPC client speaking `[u32 BE len][JSON]` to `lyon-desktopd`.
pub struct DesktopIpcClient {
    path: PathBuf,
    conn: Mutex<Option<IpcConn>>,
    next_id: AtomicU64,
}

impl DesktopIpcClient {
    /// Connects immediately and verifies Unix endpoint + peer UID (or Windows local pipe).
    pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let conn = Self::dial(&path).await?;
        Ok(Self {
            path,
            conn: Mutex::new(Some(conn)),
            next_id: AtomicU64::new(1),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn dial(path: &Path) -> io::Result<IpcConn> {
        #[cfg(unix)]
        {
            verify_unix_socket_endpoint(path)?;
            let stream = tokio::net::UnixStream::connect(path).await?;
            verify_peer_credentials(&stream)?;
            Ok(IpcConn(stream))
        }
        #[cfg(windows)]
        {
            let name = normalize_local_windows_pipe_name(path)?;
            let pipe = tokio::net::windows::named_pipe::ClientOptions::new().open(&name)?;
            Ok(IpcConn(pipe))
        }
    }

    /// Sends one serialized RPC request and reads its matching response under `deadline`.
    /// Drops the broken connection if I/O or timeout fails so stale bytes never desync callers.
    pub async fn call_timeout(
        &self,
        req: &DesktopRpcRequest,
        deadline: Duration,
    ) -> io::Result<DesktopRpcResponse> {
        let mut guard = self.conn.lock().await;
        if guard.is_none() {
            *guard = Some(Self::dial(&self.path).await?);
        }
        let res = timeout(deadline, async {
            let conn = guard.as_mut().expect("connection present");
            #[cfg(unix)]
            let (mut rd, mut wr) = conn.0.split();
            #[cfg(windows)]
            let (mut rd, mut wr) = tokio::io::split(&mut conn.0);

            write_frame(&mut wr, req).await?;
            let resp: DesktopRpcResponse = read_frame(&mut rd).await?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "lyon-desktopd closed the local IPC connection",
                )
            })?;
            if resp.id != req.id {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "lyon-desktopd response id mismatch: expected {}, got {}",
                        req.id, resp.id
                    ),
                ));
            }
            Ok(resp)
        })
        .await;

        match res {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(e)) => {
                *guard = None;
                Err(e)
            }
            Err(_) => {
                *guard = None;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "lyon-desktopd local IPC RPC timed out",
                ))
            }
        }
    }

    pub async fn close(&self) {
        *self.conn.lock().await = None;
    }
}
