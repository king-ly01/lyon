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
#[cfg(windows)]
struct WinDirHandle(*mut core::ffi::c_void);

#[cfg(windows)]
unsafe impl Send for WinDirHandle {}
#[cfg(windows)]
unsafe impl Sync for WinDirHandle {}

#[cfg(windows)]
impl Drop for WinDirHandle {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }
        if !self.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = core::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
mod win_nt {
    use std::io;

    #[repr(C)]
    pub struct UnicodeString {
        pub length: u16,
        pub maximum_length: u16,
        pub buffer: *mut u16,
    }

    #[repr(C)]
    pub struct ObjectAttributes {
        pub length: u32,
        pub root_directory: *mut core::ffi::c_void,
        pub object_name: *mut UnicodeString,
        pub attributes: u32,
        pub security_descriptor: *mut core::ffi::c_void,
        pub security_quality_of_service: *mut core::ffi::c_void,
    }

    #[repr(C)]
    pub struct IoStatusBlock {
        pub status: i32,
        pub information: usize,
    }

    #[repr(C)]
    pub struct ByHandleFileInformation {
        pub file_attributes: u32,
        pub creation_time_lo: u32,
        pub creation_time_hi: u32,
        pub last_access_time_lo: u32,
        pub last_access_time_hi: u32,
        pub last_write_time_lo: u32,
        pub last_write_time_hi: u32,
        pub volume_serial_number: u32,
        pub file_size_high: u32,
        pub file_size_low: u32,
        pub number_of_links: u32,
        pub file_index_high: u32,
        pub file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attrs: *mut core::ffi::c_void,
            creation_disposition: u32,
            flags_and_attrs: u32,
            template_file: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        pub fn GetFileInformationByHandle(
            file: *mut core::ffi::c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
        pub fn FlushFileBuffers(file: *mut core::ffi::c_void) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        pub fn NtCreateFile(
            file_handle: *mut *mut core::ffi::c_void,
            desired_access: u32,
            object_attributes: *mut ObjectAttributes,
            io_status_block: *mut IoStatusBlock,
            allocation_size: *mut i64,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            ea_buffer: *mut core::ffi::c_void,
            ea_length: u32,
        ) -> i32;
        pub fn NtSetInformationFile(
            file_handle: *mut core::ffi::c_void,
            io_status_block: *mut IoStatusBlock,
            file_information: *const core::ffi::c_void,
            length: u32,
            file_information_class: u32,
        ) -> i32;
    }

    pub const INVALID_HANDLE: *mut core::ffi::c_void = (-1isize) as *mut core::ffi::c_void;
    pub const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
    pub const OPEN_EXISTING: u32 = 3;
    pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
    pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x0080;
    pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    pub const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    pub const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    pub const SYNCHRONIZE: u32 = 0x0010_0000;
    pub const DELETE: u32 = 0x0001_0000;
    pub const FILE_LIST_DIRECTORY: u32 = 0x0001;
    pub const FILE_TRAVERSE: u32 = 0x0020;
    pub const FILE_READ_DATA: u32 = 0x0001;
    pub const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    pub const FILE_WRITE_DATA: u32 = 0x0002;
    pub const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    pub const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
    pub const FILE_OPEN: u32 = 1;
    pub const FILE_CREATE: u32 = 2;
    pub const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
    pub const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    pub const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    pub const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    pub const FILE_RENAME_INFORMATION: u32 = 10;
    pub const FILE_DISPOSITION_INFORMATION: u32 = 13;

    pub fn nt_open_relative(
        root_dir: *mut core::ffi::c_void,
        rel_name: &str,
        desired_access: u32,
        create_disposition: u32,
        create_options: u32,
    ) -> io::Result<*mut core::ffi::c_void> {
        let mut utf16: Vec<u16> = rel_name.encode_utf16().collect();
        let byte_len = u16::try_from(utf16.len().saturating_mul(2)).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "relative name too long for NT UnicodeString")
        })?;
        let mut ustr = UnicodeString {
            length: byte_len,
            maximum_length: byte_len,
            buffer: utf16.as_mut_ptr(),
        };
        let mut oa = ObjectAttributes {
            length: core::mem::size_of::<ObjectAttributes>() as u32,
            root_directory: root_dir,
            object_name: &mut ustr,
            attributes: OBJ_CASE_INSENSITIVE,
            security_descriptor: core::ptr::null_mut(),
            security_quality_of_service: core::ptr::null_mut(),
        };
        let mut iosb = IoStatusBlock { status: 0, information: 0 };
        let mut handle: *mut core::ffi::c_void = core::ptr::null_mut();
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                desired_access,
                &mut oa,
                &mut iosb,
                core::ptr::null_mut(),
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_ALL,
                create_disposition,
                create_options,
                core::ptr::null_mut(),
                0,
            )
        };
        if status < 0 || handle.is_null() {
            let code = status as u32;
            let kind = if code == 0xC000_0034 || code == 0xC000_003A {
                // STATUS_OBJECT_NAME_NOT_FOUND / STATUS_OBJECT_PATH_NOT_FOUND
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::PermissionDenied
            };
            return Err(io::Error::new(
                kind,
                format!("NtCreateFile failed (NTSTATUS=0x{code:08x}) on {rel_name}"),
            ));
        }
        Ok(handle)
    }

    pub fn query_handle_info(handle: *mut core::ffi::c_void) -> io::Result<ByHandleFileInformation> {
        let mut info: ByHandleFileInformation = unsafe { core::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    pub fn nt_mark_delete(handle: *mut core::ffi::c_void) -> io::Result<()> {
        let disp: u8 = 1;
        let mut iosb = IoStatusBlock { status: 0, information: 0 };
        let status = unsafe {
            NtSetInformationFile(
                handle,
                &mut iosb,
                (&disp as *const u8).cast(),
                1,
                FILE_DISPOSITION_INFORMATION,
            )
        };
        if status < 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("NtSetInformationFile(DELETE) failed (NTSTATUS=0x{:08x})", status as u32),
            ));
        }
        Ok(())
    }

    pub fn nt_rename_relative(
        file_handle: *mut core::ffi::c_void,
        root_dir: *mut core::ffi::c_void,
        target_name: &str,
    ) -> io::Result<()> {
        // Layout of FILE_RENAME_INFORMATION:
        //   ReplaceIfExists: u8 (+ padding to pointer alignment)
        //   RootDirectory: HANDLE (usize)
        //   FileNameLength: u32 (bytes, no NUL)
        //   FileName: [u16; ...]
        let utf16: Vec<u16> = target_name.encode_utf16().collect();
        let name_bytes = u32::try_from(utf16.len().saturating_mul(2)).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "target file name too long")
        })?;
        let ptr_size = core::mem::size_of::<usize>();
        let header_len = ptr_size + ptr_size + 4;
        let total_len = header_len + (name_bytes as usize);
        let word_len = total_len.div_ceil(ptr_size);
        let mut buf: Vec<usize> = vec![0usize; word_len];
        let raw = buf.as_mut_ptr() as *mut u8;
        unsafe {
            *raw = 1u8; // ReplaceIfExists = TRUE
            *(raw.add(ptr_size) as *mut *mut core::ffi::c_void) = root_dir;
            *(raw.add(ptr_size * 2) as *mut u32) = name_bytes;
            core::ptr::copy_nonoverlapping(
                utf16.as_ptr() as *const u8,
                raw.add(header_len),
                name_bytes as usize,
            );
        }
        let mut iosb = IoStatusBlock { status: 0, information: 0 };
        let status = unsafe {
            NtSetInformationFile(
                file_handle,
                &mut iosb,
                raw.cast(),
                total_len as u32,
                FILE_RENAME_INFORMATION,
            )
        };
        if status < 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "NtSetInformationFile(FileRenameInformation) failed (NTSTATUS=0x{:08x})",
                    status as u32
                ),
            ));
        }
        Ok(())
    }
}

/// Enforces that `name` is strictly a single normal filename component (non-empty, not `.` or `..`,
/// containing no path separators `/`, `\`, NUL `\0`, or Windows drive/ADS separator `:`).
fn validate_single_component(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains(':')
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("confined path component must be a single normal name: {name:?}"),
        ));
    }
    Ok(())
}

pub struct ConfinedDir {
    #[cfg(unix)]
    fd: std::os::unix::io::OwnedFd,
    #[cfg(windows)]
    handle: WinDirHandle,
    #[cfg(all(not(unix), not(windows)))]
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
                    validate_single_component(s)?;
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

            use std::os::unix::ffi::OsStrExt;
            let root_c = CString::new(canon_root.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in workspace root")
            })?;
            // SAFETY: `root_c` holds the exact raw canonical root bytes; `O_NOFOLLOW | O_DIRECTORY`
            // rejects symlink replacement at the root itself.
            let root_raw = unsafe {
                libc::open(
                    root_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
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

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            let root_wide: Vec<u16> = canon_root.as_os_str().encode_wide().chain(Some(0)).collect();
            let root_raw = unsafe {
                win_nt::CreateFileW(
                    root_wide.as_ptr(),
                    win_nt::FILE_LIST_DIRECTORY | win_nt::FILE_TRAVERSE | win_nt::SYNCHRONIZE,
                    win_nt::FILE_SHARE_ALL,
                    core::ptr::null_mut(),
                    win_nt::OPEN_EXISTING,
                    win_nt::FILE_FLAG_BACKUP_SEMANTICS | win_nt::FILE_FLAG_OPEN_REPARSE_POINT,
                    core::ptr::null_mut(),
                )
            };
            if root_raw.is_null() || root_raw == win_nt::INVALID_HANDLE {
                return Err(io::Error::last_os_error());
            }
            let mut cur_handle = WinDirHandle(root_raw);
            let root_info = win_nt::query_handle_info(cur_handle.0)?;
            if (root_info.file_attributes & win_nt::FILE_ATTRIBUTE_DIRECTORY) == 0
                || (root_info.file_attributes & win_nt::FILE_ATTRIBUTE_REPARSE_POINT) != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Windows workspace root is a reparse point or non-directory",
                ));
            }
            let mut cur_display = canon_root.clone();
            for seg in &parts {
                let next_raw = win_nt::nt_open_relative(
                    cur_handle.0,
                    seg,
                    win_nt::FILE_LIST_DIRECTORY | win_nt::FILE_TRAVERSE | win_nt::SYNCHRONIZE,
                    win_nt::FILE_OPEN,
                    win_nt::FILE_DIRECTORY_FILE
                        | win_nt::FILE_OPEN_REPARSE_POINT
                        | win_nt::FILE_SYNCHRONOUS_IO_NONALERT,
                )?;
                let next_handle = WinDirHandle(next_raw);
                let info = win_nt::query_handle_info(next_handle.0)?;
                if (info.file_attributes & win_nt::FILE_ATTRIBUTE_DIRECTORY) == 0
                    || (info.file_attributes & win_nt::FILE_ATTRIBUTE_REPARSE_POINT) != 0
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("Windows reparse/non-dir directory refused: {seg}"),
                    ));
                }
                cur_handle = next_handle;
                cur_display.push(seg);
            }
            let display_path = cur_display.join(&file_name);
            Ok((
                Self {
                    handle: cur_handle,
                    display_dir: cur_display,
                },
                file_name,
                display_path,
            ))
        }

        #[cfg(all(not(unix), not(windows)))]
        {
            let mut cur = canon_root.clone();
            for seg in &parts {
                cur.push(seg);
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
        validate_single_component(name)?;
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

        #[cfg(windows)]
        {
            use std::os::windows::io::FromRawHandle;
            let raw = win_nt::nt_open_relative(
                self.handle.0,
                name,
                win_nt::FILE_READ_DATA | win_nt::FILE_READ_ATTRIBUTES | win_nt::SYNCHRONIZE,
                win_nt::FILE_OPEN,
                win_nt::FILE_NON_DIRECTORY_FILE
                    | win_nt::FILE_OPEN_REPARSE_POINT
                    | win_nt::FILE_SYNCHRONOUS_IO_NONALERT,
            )?;
            let mut file = unsafe { std::fs::File::from_raw_handle(raw) };
            let info = win_nt::query_handle_info(raw)?;
            if (info.file_attributes & win_nt::FILE_ATTRIBUTE_DIRECTORY) != 0
                || (info.file_attributes & win_nt::FILE_ATTRIBUTE_REPARSE_POINT) != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing Windows reparse/directory file: {name}"),
                ));
            }
            let size = ((info.file_size_high as u64) << 32) | (info.file_size_low as u64);
            if size > max_bytes as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("file exceeds {max_bytes}-byte limit: {name}"),
                ));
            }
            let mut buf = Vec::with_capacity(size as usize);
            file.by_ref().take((max_bytes as u64) + 1).read_to_end(&mut buf)?;
            if buf.len() > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("file exceeds {max_bytes}-byte limit: {name}"),
                ));
            }
            Ok((buf, 0o644))
        }

        #[cfg(all(not(unix), not(windows)))]
        {
            let target = self.path.join(name);
            let mut f = std::fs::File::open(&target)?;
            let mut buf = Vec::new();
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
        validate_single_component(name)?;
        validate_single_component(tmp_name)?;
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

        #[cfg(windows)]
        {
            use std::os::windows::io::{AsRawHandle, FromRawHandle};
            let _ = mode;
            // 1. Verify existing target relative to `self.handle` is a regular non-reparse file.
            {
                let t_raw = win_nt::nt_open_relative(
                    self.handle.0,
                    name,
                    win_nt::FILE_READ_ATTRIBUTES | win_nt::SYNCHRONIZE,
                    win_nt::FILE_OPEN,
                    win_nt::FILE_NON_DIRECTORY_FILE
                        | win_nt::FILE_OPEN_REPARSE_POINT
                        | win_nt::FILE_SYNCHRONOUS_IO_NONALERT,
                )?;
                let _t_file = unsafe { std::fs::File::from_raw_handle(t_raw) };
                let info = win_nt::query_handle_info(t_raw)?;
                if (info.file_attributes & win_nt::FILE_ATTRIBUTE_DIRECTORY) != 0
                    || (info.file_attributes & win_nt::FILE_ATTRIBUTE_REPARSE_POINT) != 0
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("refusing atomic replace on Windows reparse/dir target: {name}"),
                    ));
                }
            }
            // 2. Create exclusive temp file relative to `self.handle` via `NtCreateFile(FILE_CREATE)`.
            let tmp_raw = win_nt::nt_open_relative(
                self.handle.0,
                tmp_name,
                win_nt::FILE_WRITE_DATA
                    | win_nt::FILE_WRITE_ATTRIBUTES
                    | win_nt::DELETE
                    | win_nt::SYNCHRONIZE,
                win_nt::FILE_CREATE,
                win_nt::FILE_NON_DIRECTORY_FILE
                    | win_nt::FILE_OPEN_REPARSE_POINT
                    | win_nt::FILE_SYNCHRONOUS_IO_NONALERT,
            )?;
            let mut tmp_file = unsafe { std::fs::File::from_raw_handle(tmp_raw) };
            let res = (|| -> io::Result<()> {
                tmp_file.write_all(bytes)?;
                if unsafe { win_nt::FlushFileBuffers(tmp_file.as_raw_handle()) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                // 3. Re-verify target non-reparse immediately before handle-relative rename.
                {
                    let chk_raw = win_nt::nt_open_relative(
                        self.handle.0,
                        name,
                        win_nt::FILE_READ_ATTRIBUTES | win_nt::SYNCHRONIZE,
                        win_nt::FILE_OPEN,
                        win_nt::FILE_NON_DIRECTORY_FILE
                            | win_nt::FILE_OPEN_REPARSE_POINT
                            | win_nt::FILE_SYNCHRONOUS_IO_NONALERT,
                    )?;
                    let _chk = unsafe { std::fs::File::from_raw_handle(chk_raw) };
                    let info = win_nt::query_handle_info(chk_raw)?;
                    if (info.file_attributes & win_nt::FILE_ATTRIBUTE_DIRECTORY) != 0
                        || (info.file_attributes & win_nt::FILE_ATTRIBUTE_REPARSE_POINT) != 0
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "target became Windows reparse point before handle-relative rename",
                        ));
                    }
                }
                // 4. Kernel handle-relative atomic rename via NtSetInformationFile(FileRenameInformation=10).
                win_nt::nt_rename_relative(tmp_file.as_raw_handle(), self.handle.0, name)?;
                Ok(())
            })();
            if let Err(e) = res {
                let _ = win_nt::nt_mark_delete(tmp_file.as_raw_handle());
                drop(tmp_file);
                return Err(e);
            }
            drop(tmp_file);
            Ok(())
        }

        #[cfg(all(not(unix), not(windows)))]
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
            std::fs::rename(&tmp, &target)
        }
    }

    /// Creates a brand-new regular file relative to this open directory handle (`O_CREAT|O_EXCL|O_NOFOLLOW`
    /// on Unix; `NtCreateFile(FILE_CREATE | FILE_OPEN_REPARSE_POINT)` on Windows) and syncs it.
    pub fn create_new_file(&self, name: &str, bytes: &[u8], mode: u32) -> io::Result<()> {
        validate_single_component(name)?;
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::io::{AsRawFd, FromRawFd};
            let c_name = CString::new(name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in file name")
            })?;
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut file = unsafe { std::fs::File::from_raw_fd(raw) };
            let res = (|| -> io::Result<()> {
                file.write_all(bytes)?;
                if unsafe { libc::fchmod(file.as_raw_fd(), (mode & 0o777) as libc::mode_t) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                file.sync_all()
            })();
            drop(file);
            if let Err(e) = res {
                unsafe {
                    libc::unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), 0);
                }
                return Err(e);
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::{AsRawHandle, FromRawHandle};
            let _ = mode;
            let raw = win_nt::nt_open_relative(
                self.handle.0,
                name,
                win_nt::FILE_WRITE_DATA
                    | win_nt::FILE_WRITE_ATTRIBUTES
                    | win_nt::DELETE
                    | win_nt::SYNCHRONIZE,
                win_nt::FILE_CREATE,
                win_nt::FILE_NON_DIRECTORY_FILE
                    | win_nt::FILE_OPEN_REPARSE_POINT
                    | win_nt::FILE_SYNCHRONOUS_IO_NONALERT,
            )?;
            let mut file = unsafe { std::fs::File::from_raw_handle(raw) };
            let res = (|| -> io::Result<()> {
                file.write_all(bytes)?;
                if unsafe { win_nt::FlushFileBuffers(file.as_raw_handle()) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            })();
            if let Err(e) = res {
                let _ = win_nt::nt_mark_delete(file.as_raw_handle());
                drop(file);
                return Err(e);
            }
            drop(file);
            Ok(())
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = mode;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.path.join(name))?;
            f.write_all(bytes)?;
            f.sync_all()
        }
    }

    /// Unlinks a regular non-symlink file relative to this open directory handle
    /// (`fstatat(AT_SYMLINK_NOFOLLOW)` + `unlinkat` on Unix; `NtCreateFile(DELETE|FILE_OPEN_REPARSE_POINT)` + `FILE_DISPOSITION_INFORMATION` on Windows).
    pub fn unlink_regular_file(&self, name: &str) -> io::Result<()> {
        validate_single_component(name)?;
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::io::AsRawFd;
            let c_name = CString::new(name.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in file name")
            })?;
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
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(());
                }
                return Err(err);
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing confined unlink on symlink/non-regular file: {name}"),
                ));
            }
            if unsafe { libc::unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), 0) } != 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(());
                }
                return Err(err);
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::{AsRawHandle, FromRawHandle};
            let raw = match win_nt::nt_open_relative(
                self.handle.0,
                name,
                win_nt::FILE_READ_ATTRIBUTES | win_nt::DELETE | win_nt::SYNCHRONIZE,
                win_nt::FILE_OPEN,
                win_nt::FILE_NON_DIRECTORY_FILE
                    | win_nt::FILE_OPEN_REPARSE_POINT
                    | win_nt::FILE_SYNCHRONOUS_IO_NONALERT,
            ) {
                Ok(h) => h,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            };
            let file = unsafe { std::fs::File::from_raw_handle(raw) };
            let info = win_nt::query_handle_info(file.as_raw_handle())?;
            if (info.file_attributes & win_nt::FILE_ATTRIBUTE_DIRECTORY) != 0
                || (info.file_attributes & win_nt::FILE_ATTRIBUTE_REPARSE_POINT) != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing confined unlink on Windows reparse/dir: {name}"),
                ));
            }
            win_nt::nt_mark_delete(file.as_raw_handle())?;
            drop(file);
            Ok(())
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let target = self.path.join(name);
            match std::fs::remove_file(target) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
    }

    /// Creates all missing subdirectories along `rel_dirs` anchored strictly from `workspace_root`
    /// using `mkdirat` + `openat(..., O_NOFOLLOW | O_DIRECTORY)` on Unix (never following symlinks!).
    pub fn ensure_confined_dirs(workspace_root: &Path, rel_dirs: &[String]) -> io::Result<()> {
        for seg in rel_dirs {
            validate_single_component(seg)?;
        }
        let canon_root = std::fs::canonicalize(workspace_root)?;
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
            let root_c = CString::new(canon_root.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in workspace root")
            })?;
            let raw = unsafe {
                libc::open(
                    root_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut cur_fd = unsafe { OwnedFd::from_raw_fd(raw) };
            for seg in rel_dirs {
                let c_seg = CString::new(seg.as_bytes()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in dir segment")
                })?;
                let mk = unsafe { libc::mkdirat(cur_fd.as_raw_fd(), c_seg.as_ptr(), 0o755) };
                if mk != 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EEXIST) {
                        return Err(err);
                    }
                }
                let next = unsafe {
                    libc::openat(
                        cur_fd.as_raw_fd(),
                        c_seg.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if next < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::ELOOP) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("symlink directory refused during confined mkdir: {seg}"),
                        ));
                    }
                    return Err(err);
                }
                cur_fd = unsafe { OwnedFd::from_raw_fd(next) };
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            const FILE_OPEN_IF: u32 = 3;
            let root_wide: Vec<u16> = canon_root.as_os_str().encode_wide().chain(Some(0)).collect();
            let root_raw = unsafe {
                win_nt::CreateFileW(
                    root_wide.as_ptr(),
                    win_nt::FILE_LIST_DIRECTORY | win_nt::FILE_TRAVERSE | win_nt::SYNCHRONIZE,
                    win_nt::FILE_SHARE_ALL,
                    core::ptr::null_mut(),
                    win_nt::OPEN_EXISTING,
                    win_nt::FILE_FLAG_BACKUP_SEMANTICS | win_nt::FILE_FLAG_OPEN_REPARSE_POINT,
                    core::ptr::null_mut(),
                )
            };
            if root_raw.is_null() || root_raw == win_nt::INVALID_HANDLE {
                return Err(io::Error::last_os_error());
            }
            let mut cur = WinDirHandle(root_raw);
            for seg in rel_dirs {
                let next_raw = win_nt::nt_open_relative(
                    cur.0,
                    seg,
                    win_nt::FILE_LIST_DIRECTORY | win_nt::FILE_TRAVERSE | win_nt::SYNCHRONIZE,
                    FILE_OPEN_IF,
                    win_nt::FILE_DIRECTORY_FILE
                        | win_nt::FILE_OPEN_REPARSE_POINT
                        | win_nt::FILE_SYNCHRONOUS_IO_NONALERT,
                )?;
                let next = WinDirHandle(next_raw);
                let info = win_nt::query_handle_info(next.0)?;
                if (info.file_attributes & win_nt::FILE_ATTRIBUTE_DIRECTORY) == 0
                    || (info.file_attributes & win_nt::FILE_ATTRIBUTE_REPARSE_POINT) != 0
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("Windows reparse/non-dir refused during mkdir: {seg}"),
                    ));
                }
                cur = next;
            }
            Ok(())
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let mut cur = canon_root;
            for seg in rel_dirs {
                cur.push(seg);
                let _ = std::fs::create_dir(&cur);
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

    #[test]
    fn confined_dir_rejects_traversal_separators_dot_nul_and_colon() {
        let dir = PathBuf::from(format!(
            "/home/linyang/lyon-local/run/.test_xdg_apex_rs/p3_r4_single_comp_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ok.rs"), "fn ok() {}\n").unwrap();
        let (cdir, fname, _) = ConfinedDir::open_parent_for(&dir, "ok.rs").unwrap();
        assert_eq!(fname, "ok.rs");

        for bad in ["", ".", "..", "../escape", "a/b", r"a\b", "a\0b", "C:evil", "a:stream"] {
            assert!(
                cdir.read_file_bytes(bad, 1024).is_err(),
                "read_file_bytes must reject {bad:?}"
            );
            assert!(
                cdir.atomic_write_file(bad, b"x", 0o644, "ok.tmp").is_err(),
                "atomic_write_file must reject bad target {bad:?}"
            );
            assert!(
                cdir.atomic_write_file("ok.rs", b"x", 0o644, bad).is_err(),
                "atomic_write_file must reject bad tmp_name {bad:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
