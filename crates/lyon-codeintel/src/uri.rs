use std::io;
use std::path::{Component, Path, PathBuf};

/// Percent-decodes a URI path segment, rejecting NUL bytes (`%00`) and malformed escapes.
pub fn percent_decode(input: &str) -> io::Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "truncated percent-escape in file URI",
                ));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid hex escape in file URI")
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid hex escape in file URI")
            })?;
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL byte forbidden in file URI",
                ));
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL byte forbidden in file URI",
                ));
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "file URI path is not valid UTF-8",
        )
    })
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-encodes a normalized POSIX-style URI path (preserving `/`, `:` on drive letters, and RFC 3986 unreserved chars).
pub fn percent_encode_path(path_str: &str) -> String {
    let mut out = String::with_capacity(path_str.len());
    for b in path_str.bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Pure cross-platform formatter converting a POSIX or Windows path string to a canonical `file://` URI.
pub fn format_file_uri_str(raw: &str) -> io::Result<String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot format empty or NUL-containing path as file URI",
        ));
    }
    if raw.starts_with(r"\\") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "UNC network paths are rejected for local file URIs",
        ));
    }
    let normalized = raw.replace('\\', "/");
    let bytes = normalized.as_bytes();
    // Windows drive letter path `C:/...` -> `file:///C:/...`
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = &normalized[2..];
        let tail = if rest.is_empty() {
            "/"
        } else if rest.starts_with('/') {
            rest
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows drive-relative path is not absolute",
            ));
        };
        return Ok(format!(
            "file:///{drive}:{}",
            percent_encode_path(tail)
        ));
    }
    if !normalized.starts_with('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path must be absolute to format as file URI: {raw}"),
        ));
    }
    Ok(format!("file://{}", percent_encode_path(&normalized)))
}

/// Pure cross-platform parser converting a `file://` URI into a normalized local path string.
/// Rejects non-`file://` schemes, remote hosts (anything other than empty or `localhost`),
/// query/fragment suffixes, NUL bytes, and `..` traversal components.
pub fn parse_file_uri_str(uri: &str, target_windows: bool) -> io::Result<String> {
    let rest = uri.strip_prefix("file://").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("only local file:// URIs are allowed, got: {uri}"),
        )
    })?;
    if rest.contains('?') || rest.contains('#') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "query or fragment forbidden in file URI",
        ));
    }
    let path_part = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
        format!("/{after_localhost}")
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("remote host authority forbidden in file URI: {uri}"),
        ));
    };

    let decoded = percent_decode(&path_part)?;
    for seg in decoded.split(['/', '\\']) {
        if seg == ".." {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("path traversal '..' forbidden in file URI: {uri}"),
            ));
        }
    }

    let bytes = decoded.as_bytes();
    // `/C:/...` or `/c:/...` Windows drive form inside URI
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        if bytes.len() > 3 && bytes[3] != b'/' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("malformed Windows drive URI: {uri}"),
            ));
        }
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let tail = if bytes.len() == 3 { "/" } else { &decoded[3..] };
        if target_windows {
            return Ok(format!("{drive}:{}", tail.replace('/', "\\")));
        }
        return Ok(format!("{drive}:{tail}"));
    }

    if target_windows {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Windows file URI must include drive letter (e.g. file:///C:/...): {uri}"),
        ));
    }
    Ok(decoded)
}

/// Converts a local filesystem path to a canonical `file://` URI.
pub fn path_to_file_uri(path: &Path) -> io::Result<String> {
    let s = path.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
    })?;
    format_file_uri_str(s)
}

/// Converts a local `file://` URI to a host `PathBuf`.
pub fn file_uri_to_path(uri: &str) -> io::Result<PathBuf> {
    let s = parse_file_uri_str(uri, cfg!(windows))?;
    Ok(PathBuf::from(s))
}

/// Resolves a `file://` URI or workspace-relative path strictly inside `workspace_root`.
/// Fails closed on `..` traversal, non-`file://` schemes, or symlinks escaping `workspace_root`.
pub fn resolve_confined_path(workspace_root: &Path, uri_or_path: &str) -> io::Result<PathBuf> {
    let canon_root = std::fs::canonicalize(workspace_root)?;
    let raw_path = if uri_or_path.contains("://") {
        file_uri_to_path(uri_or_path)?
    } else {
        let p = PathBuf::from(uri_or_path);
        if p.is_absolute() {
            p
        } else {
            canon_root.join(p)
        }
    };

    for comp in raw_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("path traversal '..' rejected: {uri_or_path}"),
            ));
        }
    }

    if raw_path.exists() {
        let canon = std::fs::canonicalize(&raw_path)?;
        if !canon.starts_with(&canon_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "path escapes workspace root {}: {}",
                    canon_root.display(),
                    raw_path.display()
                ),
            ));
        }
        return Ok(canon);
    }

    // For a not-yet-existing file, canonicalize the nearest existing ancestor and verify confinement.
    let mut ancestor = raw_path.as_path();
    let mut tail_parts = Vec::new();
    while !ancestor.exists() {
        let name = ancestor.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "path has no existing ancestor")
        })?;
        tail_parts.push(name.to_os_string());
        ancestor = ancestor.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "path has no parent")
        })?;
    }
    let canon_ancestor = std::fs::canonicalize(ancestor)?;
    if !canon_ancestor.starts_with(&canon_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "path ancestor escapes workspace root {}: {}",
                canon_root.display(),
                raw_path.display()
            ),
        ));
    }
    let mut resolved = canon_ancestor;
    for part in tail_parts.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}



/// Directory-handle-anchored confinement inside a trusted workspace root.
/// On Unix, walks every component from the workspace root fd via `openat(..., O_NOFOLLOW | O_DIRECTORY)`
/// so reads, exclusive temp creation, `fchmod`, and `renameat` are immune to ancestor symlink swaps.
pub struct ConfinedDir {
    #[cfg(unix)]
    fd: std::os::unix::io::OwnedFd,
    #[cfg(not(unix))]
    path: PathBuf,
    display_dir: PathBuf,
}

impl ConfinedDir {
    /// Opens the parent directory of `uri_or_path` strictly inside `workspace_root` using
    /// per-component `O_NOFOLLOW | O_DIRECTORY` handle traversal on Unix (or reparse-checked
    /// per-component traversal on Windows). Returns `(parent_dir, file_name, display_path)`.
    pub fn open_parent_for(
        workspace_root: &Path,
        uri_or_path: &str,
    ) -> io::Result<(Self, String, PathBuf)> {
        let canon_root = std::fs::canonicalize(workspace_root)?;
        let raw_path = if uri_or_path.contains("://") {
            file_uri_to_path(uri_or_path)?
        } else {
            let p = PathBuf::from(uri_or_path);
            if p.is_absolute() {
                p
            } else {
                canon_root.join(p)
            }
        };

        for comp in raw_path.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("path traversal '..' rejected: {uri_or_path}"),
                ));
            }
        }

        let rel = raw_path.strip_prefix(&canon_root).map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "path escapes workspace root {}: {}",
                    canon_root.display(),
                    raw_path.display()
                ),
            )
        })?;

        let mut parts: Vec<String> = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(os) => {
                    let s = os.to_str().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 path component")
                    })?;
                    if s.contains('\0') {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "NUL byte forbidden in path component",
                        ));
                    }
                    parts.push(s.to_owned());
                }
                Component::CurDir => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("unsupported path component in confined path: {uri_or_path}"),
                    ));
                }
            }
        }
        let file_name = parts.pop().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "confined file path cannot point to workspace root directory itself",
            )
        })?;

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

            let root_c = CString::new(canon_root.to_string_lossy().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in workspace root")
            })?;
            // SAFETY: `root_c` is a valid NUL-terminated path string.
            let root_raw = unsafe {
                libc::open(
                    root_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if root_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut cur_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };
            let mut cur_display = canon_root.clone();

            for seg in &parts {
                let c_seg = CString::new(seg.as_bytes()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in directory name")
                })?;
                // SAFETY: `cur_fd` is an open directory fd; `O_NOFOLLOW | O_DIRECTORY` blocks symlink traversal.
                let next_raw = unsafe {
                    libc::openat(
                        cur_fd.as_raw_fd(),
                        c_seg.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if next_raw < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::ELOOP) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("symlink directory refused during confined walk: {seg}"),
                        ));
                    }
                    return Err(err);
                }
                cur_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
                cur_display.push(seg);
            }
            let display_path = cur_display.join(&file_name);
            Ok((
                Self {
                    fd: cur_fd,
                    display_dir: cur_display,
                },
                file_name,
                display_path,
            ))
        }

        #[cfg(not(unix))]
        {
            let mut cur = canon_root.clone();
            for seg in &parts {
                cur.push(seg);
                let meta = std::fs::symlink_metadata(&cur)?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("reparse/non-dir component refused: {}", cur.display()),
                    ));
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("Windows reparse point directory refused: {}", cur.display()),
                        ));
                    }
                }
            }
            let display_path = cur.join(&file_name);
            Ok((
                Self {
                    path: cur.clone(),
                    display_dir: cur,
                },
                file_name,
                display_path,
            ))
        }
    }

    pub fn display_dir(&self) -> &Path {
        &self.display_dir
    }

    /// Reads a regular non-symlink file directly relative to this open directory handle.
    /// Returns `(bytes, unix_mode_bits)`.
    pub fn read_file_bytes(&self, name: &str, max_bytes: usize) -> io::Result<(Vec<u8>, u32)> {
        use std::io::Read;
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::io::{AsRawFd, FromRawFd};

            let c_name = CString::new(name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in file name")
            })?;
            // SAFETY: `self.fd` is an open directory fd; `O_NOFOLLOW` refuses final-component symlinks.
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ELOOP) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("refusing symlink file: {name}"),
                    ));
                }
                return Err(err);
            }
            let mut file = unsafe { std::fs::File::from_raw_fd(raw) };
            let mut st: libc::stat = unsafe { core::mem::zeroed() };
            if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing non-regular file: {name}"),
                ));
            }
            if st.st_size < 0 || (st.st_size as u64) > (max_bytes as u64) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("file exceeds {max_bytes}-byte limit: {name}"),
                ));
            }
            let mut buf = Vec::with_capacity(st.st_size as usize);
            file.by_ref().take((max_bytes as u64) + 1).read_to_end(&mut buf)?;
            if buf.len() > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("file exceeds {max_bytes}-byte limit: {name}"),
                ));
            }
            Ok((buf, (st.st_mode as u32) & 0o777))
        }

        #[cfg(not(unix))]
        {
            let target = self.path.join(name);
            let meta = std::fs::symlink_metadata(&target)?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing symlink or non-regular file: {}", target.display()),
                ));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("refusing Windows reparse point file: {}", target.display()),
                    ));
                }
            }
            if meta.len() > max_bytes as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("file exceeds {max_bytes}-byte limit: {name}"),
                ));
            }
            let mut f = std::fs::File::open(&target)?;
            let mut buf = Vec::with_capacity(meta.len() as usize);
            f.by_ref().take((max_bytes as u64) + 1).read_to_end(&mut buf)?;
            if buf.len() > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("file exceeds {max_bytes}-byte limit: {name}"),
                ));
            }
            Ok((buf, 0o644))
        }
    }

    /// Atomically replaces regular file `name` relative to this open directory handle using
    /// `openat(O_CREAT|O_EXCL|O_NOFOLLOW)` + `fchmod` + `fsync` + `renameat` on Unix.
    pub fn atomic_write_file(&self, name: &str, bytes: &[u8], mode: u32, tmp_name: &str) -> io::Result<()> {
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::io::{AsRawFd, FromRawFd};

            let c_name = CString::new(name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in file name")
            })?;
            let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in temp name")
            })?;

            // Verify existing target via `fstatat(..., AT_SYMLINK_NOFOLLOW)` on our open dir fd.
            let mut st: libc::stat = unsafe { core::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing atomic replace on symlink/non-regular target: {name}"),
                ));
            }

            // Create exclusive temp file anchored to `self.fd` with `O_CREAT|O_EXCL|O_NOFOLLOW`.
            let tmp_raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if tmp_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut tmp_file = unsafe { std::fs::File::from_raw_fd(tmp_raw) };

            let write_res = (|| -> io::Result<()> {
                tmp_file.write_all(bytes)?;
                if unsafe { libc::fchmod(tmp_file.as_raw_fd(), (mode & 0o777) as libc::mode_t) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                tmp_file.sync_all()?;
                Ok(())
            })();
            drop(tmp_file);
            if let Err(e) = write_res {
                unsafe {
                    libc::unlinkat(self.fd.as_raw_fd(), c_tmp.as_ptr(), 0);
                }
                return Err(e);
            }

            // Re-verify target non-symlink on open dir fd immediately before `renameat`.
            let mut post_st: libc::stat = unsafe { core::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    &mut post_st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
                || (post_st.st_mode & libc::S_IFMT) != libc::S_IFREG
            {
                unsafe {
                    libc::unlinkat(self.fd.as_raw_fd(), c_tmp.as_ptr(), 0);
                }
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("target became symlink/non-regular before renameat: {name}"),
                ));
            }

            if unsafe {
                libc::renameat(
                    self.fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                )
            } != 0
            {
                let err = io::Error::last_os_error();
                unsafe {
                    libc::unlinkat(self.fd.as_raw_fd(), c_tmp.as_ptr(), 0);
                }
                return Err(err);
            }
            Ok(())
        }

        #[cfg(not(unix))]
        {
            let _ = mode;
            let target = self.path.join(name);
            let tmp = self.path.join(tmp_name);
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
                drop(f);
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            drop(f);
            let post_meta = std::fs::symlink_metadata(&target)?;
            if post_meta.file_type().is_symlink() || !post_meta.file_type().is_file() {
                let _ = std::fs::remove_file(&tmp);
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "target became symlink/non-regular before replace",
                ));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if (post_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "target became Windows reparse point before replace",
                    ));
                }
            }
            if let Err(e) = std::fs::rename(&tmp, &target) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            Ok(())
        }
    }
}

/// Convenience helper reading a workspace-confined file via directory-handle traversal (`O_NOFOLLOW`).
pub fn read_confined_file_bytes(
    workspace_root: &Path,
    uri_or_path: &str,
    max_bytes: usize,
) -> io::Result<(Vec<u8>, PathBuf)> {
    let (dir, name, display) = ConfinedDir::open_parent_for(workspace_root, uri_or_path)?;
    let (bytes, _mode) = dir.read_file_bytes(&name, max_bytes)?;
    Ok((bytes, display))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_platform_file_uri_round_trips_posix_and_windows() {
        assert_eq!(
            format_file_uri_str("/home/linyang/my proj/src/lib.rs").unwrap(),
            "file:///home/linyang/my%20proj/src/lib.rs"
        );
        assert_eq!(
            parse_file_uri_str("file:///home/linyang/my%20proj/src/lib.rs", false).unwrap(),
            "/home/linyang/my proj/src/lib.rs"
        );
        assert_eq!(
            format_file_uri_str(r"C:\Users\dev\my proj\src\main.rs").unwrap(),
            "file:///C:/Users/dev/my%20proj/src/main.rs"
        );
        assert_eq!(
            parse_file_uri_str("file:///c:/Users/dev/my%20proj/src/main.rs", true).unwrap(),
            r"C:\Users\dev\my proj\src\main.rs"
        );
    }

    #[test]
    fn rejects_non_file_remote_unc_nul_and_traversal_uris() {
        assert!(parse_file_uri_str("https://example.com/a.rs", false).is_err());
        assert!(parse_file_uri_str("file://evil.host/etc/passwd", false).is_err());
        assert!(parse_file_uri_str("file:///home/a/../etc/passwd", false).is_err());
        assert!(parse_file_uri_str("file:///home/a%00b.rs", false).is_err());
        assert!(format_file_uri_str(r"\\server\share\a.rs").is_err());
    }
}
