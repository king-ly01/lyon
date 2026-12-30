// Part roots of `platform.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

#[cfg(unix)]
fn trusted_anchor_with_candidates(path: &Path, mut candidates: Vec<PathBuf>) -> Result<(Dir, Vec<String>)> {
    use std::os::unix::fs::MetadataExt;
    candidates.retain(|root| root.is_absolute() && path.starts_with(root));
    candidates.sort_by_key(|root| usize::MAX - root.components().count());
    for root in candidates {
        let Ok(stripped) = path.strip_prefix(&root) else { continue };
        let Ok(relative) = absolute_relative(stripped) else { continue };
        let canonical = match root.canonicalize() {
            Ok(canonical) if canonical.is_absolute() => canonical,
            _ => continue,
        };
        let canonical_parts = absolute(&canonical)?;
        let mut dir = root_dir()?;
        let allowed = |meta: &std::fs::Metadata| -> bool {
            let uid = meta.uid();
            (uid == 0 || uid == rustix::process::geteuid().as_raw())
                && (meta.mode() & 0o022 == 0 || (uid == 0 && meta.mode() & 0o1000 != 0))
        };
        if !allowed(&dir.file.metadata()?) {
            return Err("untrusted home anchor ancestor".into());
        }
        for part in &canonical_parts {
            dir = dir.child(part)?;
            let meta = dir.file.metadata()?;
            if !meta.is_dir() || !allowed(&meta) {
                return Err("untrusted home anchor".into());
            }
        }
        let home_uid = dir.file.metadata()?.uid();
        if home_uid != 0 && home_uid != rustix::process::geteuid().as_raw() {
            return Err("home anchor is not owned by the current user".into());
        }
        return Ok((dir, relative));
    }
    Err("no trusted anchor".into())
}

#[cfg(unix)]
fn absolute_relative(path: &Path) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                parts.push(part.to_str().ok_or("path must be UTF-8")?.to_owned())
            }
            Component::CurDir => (),
            _ => return Err("path cannot traverse parents".into()),
        }
    }
    Ok(parts)
}

#[cfg(unix)]
fn root_dir() -> Result<Dir> {
    Ok(Dir {
        file: File::from(openat(CWD, "/", dir_flags(), Mode::empty())?),
    })
}

#[cfg(any(windows, test))]
fn is_supported_cloud_reparse_tag(tag: u32) -> bool {
    tag & !IO_REPARSE_TAG_CLOUD_MASK == IO_REPARSE_TAG_CLOUD
}

#[cfg(any(windows, test))]
fn cloud_reparse_allowed(attributes: u32, tag: Option<std::io::Result<u32>>) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
        || matches!(tag, Some(Ok(tag)) if is_supported_cloud_reparse_tag(tag))
}

#[cfg(any(windows, test))]
fn expected_directory(directory: bool, is_dir: bool) -> bool {
    !directory || is_dir
}

/// Opens an entry by path without following a link: the handle is to the entry itself,
/// and it says whether that is a supported Cloud Files placeholder. A directory is
/// required when `directory` is set; the error is then the one the system gives for a
/// file used as a directory.
#[cfg(windows)]
fn open_checked(path: &Path, directory: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = file.metadata()?;
    let attributes = metadata.file_attributes();
    let tag = (attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        .then(|| raw::reparse_tag(&file));
    if !cloud_reparse_allowed(attributes, tag) {
        return Err(Reparse.into());
    }
    if !expected_directory(directory, metadata.is_dir()) {
        return Err(std::io::Error::from_raw_os_error(ERROR_DIRECTORY).into());
    }
    Ok(file)
}

// CreateProcess can pass the caller's original pipes alongside the child's
// redirected stdio. Detached windows would then keep the caller waiting for EOF.
#[cfg(windows)]
pub fn keep_host_pipes_private() -> std::io::Result<()> {
    use std::os::windows::io::RawHandle;
    unsafe extern "system" {
        fn GetStdHandle(id: u32) -> RawHandle;
        fn GetFileType(handle: RawHandle) -> u32;
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    const FILE_TYPE_PIPE: u32 = 3;
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for id in [-10i32, -11, -12] {
        let handle = unsafe { GetStdHandle(id as u32) };
        if !handle.is_null() && handle as usize != usize::MAX
            && unsafe { GetFileType(handle) } == FILE_TYPE_PIPE
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

// Directory handles require BACKUP_SEMANTICS. An elevated host can otherwise
// pass us backup/restore privileges that override the user's file ACLs.
#[cfg(windows)]
pub fn drop_backup_privileges() -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    #[repr(C)]
    struct Privilege {
        low: u32,
        high: i32,
        attributes: u32,
    }
    #[repr(C)]
    struct Changes {
        count: u32,
        privileges: [Privilege; 2],
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
        fn AdjustTokenPrivileges(token: RawHandle, all: i32, changes: *const Changes,
            size: u32, previous: *mut Changes, returned: *mut u32) -> i32;
    }
    const TOKEN_ADJUST_PRIVILEGES: u32 = 0x20;
    const SE_PRIVILEGE_REMOVED: u32 = 4;
    const SE_BACKUP_PRIVILEGE: u32 = 17;
    const SE_RESTORE_PRIVILEGE: u32 = 18;
    let mut handle = std::ptr::null_mut();
    if unsafe { OpenProcessToken(std::ptr::without_provenance_mut(usize::MAX), TOKEN_ADJUST_PRIVILEGES, &mut handle) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let changes = Changes {
        count: 2,
        privileges: [SE_BACKUP_PRIVILEGE, SE_RESTORE_PRIVILEGE].map(|low| Privilege {
            low, high: 0, attributes: SE_PRIVILEGE_REMOVED,
        }),
    };
    // ERROR_NOT_ALL_ASSIGNED on success means a requested privilege was already absent.
    if unsafe { AdjustTokenPrivileges(token.as_raw_handle(), 0, &changes, 0, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn audit_principal() -> Option<String> {
    Some(crate::engine::short_prefix_hash(&format!("uid:{}", rustix::process::geteuid().as_raw())))
}

#[cfg(windows)]
pub(crate) fn audit_principal() -> Option<String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
        fn GetTokenInformation(token: RawHandle, class: u32, data: RawHandle, len: u32, used: *mut u32) -> i32;
        fn GetLengthSid(sid: RawHandle) -> u32;
    }
    let mut handle = std::ptr::null_mut();
    if unsafe { OpenProcessToken(std::ptr::without_provenance_mut(usize::MAX), 8, &mut handle) } == 0 {
        return None;
    }
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    // TokenUser returns SID_AND_ATTRIBUTES followed by the SID in the same aligned buffer.
    let mut data = [0usize; 32];
    let mut used = 0;
    if unsafe { GetTokenInformation(token.as_raw_handle(), 1, data.as_mut_ptr().cast(),
        std::mem::size_of_val(&data) as u32, &mut used) } == 0 { return None; }
    let sid = unsafe { data.as_ptr().cast::<RawHandle>().read() };
    let len = unsafe { GetLengthSid(sid) } as usize;
    let bytes = unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), len) };
    Some(crate::engine::short_prefix_hash(&format!("sid:{bytes:x?}")))
}

/// A single-link regular file at the absolute `path`, reached through plain directories
/// only. `None` when the path or the file does not exist.
pub(crate) fn open_config(path: &Path) -> Result<Option<File>> {
    let (root, mut parts) = root_and_parts(path)?;
    let name = parts.pop().unwrap_or_else(|| ".".to_owned());
    let dir = match descend(root, &parts, false) {
        Ok(dir) => dir,
        Err(error) if missing(error.as_ref()) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(dir.open_file(&name)?.map(|(file, _)| file))
}

/// A single-link regular file at the absolute `path`, reached through plain directories
/// only; a missing file is an error.
pub fn open_absolute(path: &Path) -> Result<File> {
    open_config(path)?.ok_or_else(|| "file does not exist".into())
}

/// What identifies a file on its volume: device and inode on Unix, volume serial and file
/// index on Windows. Two handles name the same file exactly when these agree.
pub(crate) fn file_key(file: &File) -> Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let meta = file.metadata()?;
        usable_identity((meta.dev(), meta.ino()))
            .ok_or_else(|| "filesystem does not expose a usable file identity".into())
    }
    #[cfg(windows)]
    {
        identity_query(raw::lock_key(file))?
            .ok_or_else(|| "filesystem does not expose a usable file identity".into())
    }
}

/// `name` below `dir` must still be the file `opened` refers to: reached again without
/// following a link, a regular file with its single name, private to its owner on Unix,
/// and the same file on its volume. Anything else is an error, so a log that was opened
/// up, unlinked or replaced since it was opened is not appended to any further.
pub(crate) fn same_private_file(dir: &Dir, name: &str, opened: &File) -> Result<()> {
    let (current, mode) = dir
        .open_file(name)?
        .ok_or_else(|| format!("{name} was removed since it was opened"))?;
    if file_key(&current)? != file_key(opened)? {
        return Err(format!("{name} was replaced since it was opened").into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if mode.mode() & 0o777 != 0o600 {
            return Err(format!("{name} must be private to the current user").into());
        }
    }
    #[cfg(windows)]
    let _ = mode;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn strict_private_dir(parent: &Dir, name: &str, create: bool) -> Result<Dir> {
    let created = create && match mkdirat(parent.file(), name, Mode::RWXU) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(error) => return Err(error.into()),
    };
    let dir = parent.child(name)?;
    if created {
        fchmod(dir.file(), Mode::RWXU)?;
    }
    let meta = dir.file().metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o700 {
        return Err(format!("{name} directory must be private to the current user").into());
    }
    Ok(dir)
}

/// The directory at the absolute `path`, reached through plain directories only.
pub fn open_absolute_dir(path: &Path) -> Result<Dir> {
    let (root, parts) = root_and_parts(path)?;
    descend(root, &parts, false)
}

pub fn create_absolute_dir(path: &Path) -> Result<Dir> {
    let (root, parts) = root_and_parts(path)?;
    descend(root, &parts, true)
}

/// The directory the file at `path` belongs in, created private to the user where it is
/// missing, and the file name; a directory that already exists keeps its own mode, as
/// it may be shared on purpose and is not Lyon's to close.
#[cfg(unix)]
fn private_dir(path: &Path) -> Result<(Dir, String)> {
    let mut parts = absolute(path)?;
    let name = parts
        .pop()
        .filter(|name| !name.is_empty())
        .ok_or("path must name a file")?
        .to_owned();
    let mut dir = root_dir()?;
    for part in parts.iter() {
        dir = match dir.child(part) {
            Ok(dir) => dir,
            Err(error) if missing(error.as_ref()) => {
                // Close only the directory this call creates; one another process
                // created first keeps its own mode.
                let created = match mkdirat(dir.file(), part, Mode::RWXU) {
                    Ok(()) => true,
                    Err(Errno::EXIST) => false,
                    Err(error) => return Err(error.into()),
                };
                let next = dir.child(part)?;
                if created { fchmod(next.file(), Mode::RWXU)?; }
                next
            }
            Err(error) => return Err(error),
        };
    }
    Ok((dir, name))
}

/// The directory the file at `path` belongs in, created where it is missing. Only the
/// user's profile makes a directory private on Windows; there is no mode to set.
#[cfg(windows)]
fn private_dir(path: &Path) -> Result<(Dir, String)> {
    let (root, mut parts) = root_and_parts(path)?;
    let name = parts
        .pop()
        .filter(|name| !name.is_empty())
        .ok_or("path must name a file")?
        .to_owned();
    Ok((descend(root, &parts, true)?, name))
}

/// Replaces the file at the absolute `path` by `data`, private to the user, in one
/// rename: never through a link, never over a file with other names.
pub(crate) fn atomic_config(path: &Path, data: &[u8]) -> Result<()> {
    let (dir, name) = private_dir(path)?;
    #[cfg(unix)]
    let private = Some(PermissionsExt::from_mode(0o600));
    #[cfg(windows)]
    let private: Option<Permissions> = None;
    #[cfg(unix)]
    match statat(dir.file(), name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
            return Err("refusing to replace a symbolic link".into());
        }
        Ok(stat)
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
                || stat.st_nlink != 1 =>
        {
            return Err(Irregular("refusing to replace a non-regular or hardlinked file").into());
        }
        Ok(_) => (),
        Err(Errno::NOENT) => (),
        Err(error) => return Err(error.into()),
    }
    #[cfg(windows)]
    match open_checked(&dir.below(name.as_str())?, false) {
        Err(error) if missing(error.as_ref()) => (),
        Err(error) if refusal(error.as_ref()) == Some(Refusal::Link) => {
            return Err("refusing to replace a symbolic link".into());
        }
        Err(error) => return Err(error),
        Ok(file) => {
            let stat = file.metadata()?;
            if !stat.is_file() || raw::links(&file)? != 1 {
                return Err(
                    Irregular("refusing to replace a non-regular or hardlinked file").into(),
                );
            }
        }
    }
    dir.write(&name, data, private)?;
    dir.sync_all()?;
    Ok(())
}

/// Locks the directory the file at the absolute `path` belongs in, creating it the way
/// [`atomic_config`] does; the lock lasts as long as the guard does.
pub fn config_lock(path: &Path) -> Result<LockGuard> {
    private_dir(path)?.0.lock()
}

/// The `SKILL.md` of the skill folder `folder` below `dir`. A file elsewhere, a folder
/// name that is not one component, or a missing `SKILL.md` is an error.
pub fn skill_file(dir: &Dir, folder: &str) -> Result<File> {
    if folder.contains('/') || matches!(folder, "." | "..") {
        return Err("invalid skill folder".into());
    }
    dir.child(folder)?
        .open_file("SKILL.md")?
        .map(|(file, _)| file)
        .ok_or_else(|| "missing SKILL.md".into())
}

/// A regular file directly below `dir`, opened without following a link at its own name.
/// `None` when it is missing, a symlink, or anything but a regular file.
pub fn open_plain(dir: &Dir, name: impl AsRef<OsStr>) -> Option<File> {
    dir.open_plain(name)
}

/// The way a path is shown to the user: a Windows verbatim path loses the prefix only
/// the system needs, so `\\?\UNC\server\share\dir` reads `\\server\share\dir` and
/// `\\?\C:\dir` reads `C:\dir`; anything else, Unix paths included, is unchanged.
pub fn display_path(path: &Path) -> String {
    plain(&path.display().to_string())
}

/// The text rule of [`display_path`], kept apart from `Path` so it is testable everywhere.
fn plain(text: &str) -> String {
    match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => text
            .strip_prefix(r"\\?\")
            .filter(|rest| !rest.is_empty())
            .unwrap_or(text)
            .to_owned(),
    }
}

/// Resolved system proxy routing and bypass rules. Explicit proxy environment variables
/// take precedence over the OS configuration; PAC/WPAD is not supported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProxyPolicy {
    http: Option<String>,
    https: Option<String>,
    socks: Option<String>,
    bypass: Vec<String>,
}

impl ProxyPolicy {
    fn from_parts(http: Option<String>, https: Option<String>, socks: Option<String>) -> Option<Self> {
        (http.is_some() || https.is_some() || socks.is_some()).then_some(Self {
            http,
            https,
            socks,
            bypass: Vec::new(),
        })
    }

    fn with_bypass(mut self, raw: &str) -> Self {
        self.bypass.extend(
            raw.split([';', ','])
                .map(str::trim)
                .filter(|entry| !entry.is_empty() && !entry.chars().any(char::is_control))
                .map(str::to_ascii_lowercase),
        );
        self
    }

    /// Desktop proxies have always carried both HTTP and HTTPS through the
    /// configured HTTP(S) endpoint; Windows keeps its per-protocol registry forms.
    fn desktop_fallback(mut self) -> Self {
        if self.https.is_none() {
            self.https = self.http.clone();
        }
        if self.http.is_none() {
            self.http = self.https.clone();
        }
        self
    }

    fn proxy_for(&self, scheme: &str, host: &str, port: Option<u16>) -> Option<&str> {
        if is_loopback_host(host) || self.bypasses(host, port) {
            return None;
        }
        match scheme {
            "http" => self.http.as_deref().or(self.socks.as_deref()),
            "https" => self.https.as_deref().or(self.socks.as_deref()),
            _ => None,
        }
    }

    fn bypasses(&self, host: &str, port: Option<u16>) -> bool {
        self.bypass
            .iter()
            .any(|entry| bypass_matches(entry, host, port))
    }

    fn into_reqwest_proxy(self) -> reqwest::Proxy {
        reqwest::Proxy::custom(move |url| {
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
            let host = url.host_str()?;
            self.proxy_for(url.scheme(), host, url.port_or_known_default())
                .map(str::to_owned)
        })
    }
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let host = normalize_host(host);
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|ip| ip.is_loopback())
        }
        Err(_) => false,
    }
}

fn split_host_port(entry: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = entry.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        if host.is_empty() {
            return None;
        }
        let tail = &rest[end + 1..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    if entry.matches(':').count() == 1 {
        let (host, port) = entry.split_once(':')?;
        if host.is_empty() {
            return None;
        }
        return Some((host, Some(port.parse::<u16>().ok()?)));
    }
    (!entry.is_empty()).then_some((entry, None))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(start) = star {
            pi = start + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn bypass_matches(entry: &str, host: &str, port: Option<u16>) -> bool {
    let host = normalize_host(host);
    if entry.eq_ignore_ascii_case("<local>") {
        return is_loopback_host(&host)
            || (host.parse::<std::net::IpAddr>().is_err() && !host.contains('.'));
    }
    let Some((pattern_host, pattern_port)) = split_host_port(entry) else {
        return false;
    };
    if let Some(expected) = pattern_port
        && port != Some(expected)
    {
        return false;
    }
    let pattern_host = normalize_host(pattern_host);
    if pattern_host.is_empty() {
        return false;
    }
    if let Some((network, prefix)) = pattern_host.split_once('/') {
        let (Ok(network), Ok(prefix)) = (
            network.parse::<std::net::IpAddr>(),
            prefix.parse::<u8>(),
        ) else {
            return false;
        };
        let Ok(host) = host.parse::<std::net::IpAddr>() else {
            return false;
        };
        return ip_in_cidr(host, network, prefix);
    }
    if let (Ok(host), Ok(pattern)) = (
        host.parse::<std::net::IpAddr>(),
        pattern_host.parse::<std::net::IpAddr>(),
    ) {
        return canonical_ip(host) == canonical_ip(pattern);
    }
    if pattern_host.contains(['*', '?']) {
        return glob_match(&pattern_host, &host);
    }
    if let Some(domain) = pattern_host.strip_prefix('.') {
        return host.ends_with(&format!(".{domain}"));
    }
    host == pattern_host || host.ends_with(&format!(".{pattern_host}"))
}

fn canonical_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => std::net::IpAddr::V6(v6),
        },
        ip => ip,
    }
}

fn ip_in_cidr(host: std::net::IpAddr, network: std::net::IpAddr, prefix: u8) -> bool {
    let (host, network, bits) = match (host, network) {
        (std::net::IpAddr::V4(host), std::net::IpAddr::V4(network)) => {
            (host.octets().to_vec(), network.octets().to_vec(), 32)
        }
        (std::net::IpAddr::V6(host), std::net::IpAddr::V6(network)) => {
            (host.octets().to_vec(), network.octets().to_vec(), 128)
        }
        _ => return false,
    };
    if prefix > bits {
        return false;
    }
    let full = usize::from(prefix / 8);
    let rem = prefix % 8;
    if host[..full] != network[..full] {
        return false;
    }
    rem == 0 || ((host[full] ^ network[full]) & (0xff << (8 - rem))) == 0
}

#[cfg_attr(not(test), allow(dead_code))]
fn normalize_proxy_addr(addr: &str, default_scheme: &str) -> Option<String> {
    let addr = addr.trim();
    if addr.is_empty() || addr.chars().any(char::is_control) {
        return None;
    }
    let text = if addr.contains("://") {
        addr.to_owned()
    } else {
        format!("{default_scheme}://{addr}")
    };
    let parsed = reqwest::Url::parse(&text).ok()?;
    if !matches!(
        parsed.scheme(),
        "http" | "https" | "socks" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) || parsed.host_str().is_none_or(str::is_empty)
    {
        return None;
    }
    Some(text)
}

const PROXY_ENV_NAMES: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

fn proxy_env_set(env: impl Fn(&str) -> bool) -> bool {
    PROXY_ENV_NAMES.iter().any(|name| env(name))
}

#[cfg(any(windows, test))]
pub(crate) fn windows_proxy_policy(
    enabled: bool,
    server: Option<&str>,
    override_list: Option<&str>,
) -> Option<ProxyPolicy> {
    if !enabled {
        return None;
    }
    let raw = server?.trim();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let mut policy = if !raw.contains('=') {
        let url = normalize_proxy_addr(raw, "http")?;
        ProxyPolicy::from_parts(Some(url.clone()), Some(url), None)?
    } else {
        let (mut http, mut https, mut socks) = (None, None, None);
        for part in raw.split(';') {
            let Some((kind, addr)) = part.split_once('=') else {
                continue;
            };
            match kind.trim().to_ascii_lowercase().as_str() {
                "https" => https = normalize_proxy_addr(addr, "http"),
                "http" => http = normalize_proxy_addr(addr, "http"),
                "socks" | "socks5" | "socks5h" => socks = normalize_proxy_addr(addr, "socks5h"),
                "socks4" | "socks4a" => socks = normalize_proxy_addr(addr, "socks4"),
                _ => (),
            }
        }
        ProxyPolicy::from_parts(http, https, socks)?
    };
    if let Some(overrides) = override_list {
        if overrides.chars().any(char::is_control) {
            return None;
        }
        policy = policy.with_bypass(overrides);
    }
    Some(policy)
}

fn platform_proxy_policy() -> Option<ProxyPolicy> {
    #[cfg(test)]
    if let Some(policy) = injected_os_proxy_policy() {
        return Some(policy);
    }
    #[cfg(windows)]
    {
        raw::system_proxy_policy()
    }
    #[cfg(target_os = "linux")]
    {
        linux_system_proxy()
    }
    #[cfg(target_os = "macos")]
    {
        macos_system_proxy()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

pub(crate) fn system_proxy_policy() -> Option<ProxyPolicy> {
    if proxy_env_set(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty())) {
        return None;
    }
    let mut policy = platform_proxy_policy()?;
    if let Some(no_proxy) = std::env::var_os("NO_PROXY").or_else(|| std::env::var_os("no_proxy")) {
        policy = policy.with_bypass(&no_proxy.to_string_lossy());
    }
    Some(policy)
}

/// Applies the shared system proxy policy (including environment precedence and bypass
/// rules) to a `reqwest` client builder. Without an OS proxy the builder keeps `reqwest`'s
/// own environment-proxy handling.
pub(crate) fn with_system_proxy(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    match system_proxy_policy() {
        Some(policy) => builder.proxy(policy.into_reqwest_proxy()),
        None => builder,
    }
}

#[cfg(test)]
static TEST_OS_PROXY_POLICY: std::sync::Mutex<Option<ProxyPolicy>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn injected_os_proxy_policy() -> Option<ProxyPolicy> {
    TEST_OS_PROXY_POLICY.lock().unwrap().clone()
}

#[cfg(test)]
fn set_injected_os_proxy_policy(policy: Option<ProxyPolicy>) {
    *TEST_OS_PROXY_POLICY.lock().unwrap() = policy;
}

/// Returns the OS system proxy URL when enabled and no explicit proxy environment variable
/// (`HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`) is set:
/// - Windows: WinINET registry (`HKCU\...\Internet Settings`)
/// - Linux: GNOME / desktop `gsettings` (`org.gnome.system.proxy`)
/// - macOS: `scutil --proxy`
#[cfg_attr(not(test), allow(dead_code))]
pub fn system_proxy_url() -> Option<String> {
    system_proxy_policy().and_then(|policy| policy.https.or(policy.http).or(policy.socks))
}

#[cfg(target_os = "linux")]
fn linux_system_proxy() -> Option<ProxyPolicy> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};
    if !["DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"].iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty())) { return None; }
    // One budget for all seven lookups. Never wait for EOF from inherited pipes.
    let deadline = Instant::now() + Duration::from_millis(350);
    let read = |schema: &str, key: &str| -> Option<String> {
        if Instant::now() >= deadline { return None; }
        let mut child = std::process::Command::new("gsettings")
            .args(["get", schema, key]).process_group(0)
            .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped()).spawn().ok()?;
        let mut pipe = child.stdout.take()?;
        let stop = |child: &mut std::process::Child| {
            if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        };
        if rustix::fs::fcntl_setfl(&pipe, rustix::fs::OFlags::NONBLOCK).is_err() { stop(&mut child); return None; }
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return None,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(4)),
                _ => { stop(&mut child); return None; }
            }
        }
        let mut text = String::new();
        std::io::Read::by_ref(&mut pipe).take(4097).read_to_string(&mut text).ok()?;
        (text.len() <= 4096).then(|| text.trim().trim_matches('\'').to_owned())
    };
    let mode = read("org.gnome.system.proxy", "mode");
    let pick = |sub: &str, scheme: &str| -> Option<String> {
        let host = read(sub, "host").unwrap_or_default();
        let port: u16 = read(sub, "port").and_then(|p| p.parse().ok()).unwrap_or(0);
        if host.is_empty() || host.chars().any(char::is_control) || port == 0 {
            return None;
        }
        let host = if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
            format!("[{ip}]")
        } else if host.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c)) {
            host
        } else {
            return None;
        };
        Some(format!("{scheme}://{host}:{port}"))
    };
    gnome_proxy_policy(
        mode.as_deref(),
        pick("org.gnome.system.proxy.http", "http"),
        pick("org.gnome.system.proxy.https", "http"),
        pick("org.gnome.system.proxy.socks", "socks5h"),
    )
}

#[cfg(target_os = "linux")]
fn gnome_proxy_policy(
    mode: Option<&str>,
    http: Option<String>,
    https: Option<String>,
    socks: Option<String>,
) -> Option<ProxyPolicy> {
    if mode != Some("manual") {
        return None;
    }
    ProxyPolicy::from_parts(http, https, socks).map(ProxyPolicy::desktop_fallback)
}

#[cfg(target_os = "macos")]
fn macos_system_proxy() -> Option<ProxyPolicy> {
    let out = std::process::Command::new("scutil")
        .arg("--proxy")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_macos_scutil_proxy_policy(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_scutil_proxy_policy(raw: &str) -> Option<ProxyPolicy> {
    let mut map = std::collections::HashMap::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim(), v.trim());
        }
    }
    let pick = |enable_key: &str, host_key: &str, port_key: &str, scheme: &str| -> Option<String> {
        if map.get(enable_key).copied() != Some("1") {
            return None;
        }
        let host = map.get(host_key).copied().filter(|h| !h.is_empty())?;
        let port: u16 = map.get(port_key)?.parse().ok()?;
        (port > 0 && !host.chars().any(char::is_control)).then(|| format!("{scheme}://{host}:{port}"))
    };
    ProxyPolicy::from_parts(
        pick("HTTPEnable", "HTTPProxy", "HTTPPort", "http"),
        pick("HTTPSEnable", "HTTPSProxy", "HTTPSPort", "http"),
        pick("SOCKSEnable", "SOCKSProxy", "SOCKSPort", "socks5h"),
    )
    .map(ProxyPolicy::desktop_fallback)
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_scutil_proxy(raw: &str) -> Option<String> {
    parse_macos_scutil_proxy_policy(raw)
        .and_then(|policy| policy.https.or(policy.http).or(policy.socks))
}

/// Parses a Windows `ProxyServer` registry value (`host:port`, `http://host:port`, or
/// `http=host:port;https=host:port;socks=host:port`) into a single proxy URL. Protocol
/// routing and bypass matching use [`windows_proxy_policy`].
#[cfg(any(windows, test))]
pub(crate) fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    windows_proxy_policy(true, Some(raw), None)
        .and_then(|policy| policy.https.or(policy.http).or(policy.socks))
}

/// The user's home directory.
#[cfg(unix)]
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// The device that swallows what is written to it: `NUL` on Windows, `/dev/null`
/// elsewhere. A command line that spells `/dev/null` on Windows names a file instead.
pub fn null_device() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

/// The user's home directory.
#[cfg(windows)]
pub fn home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|home| !home.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|home| !home.is_empty()))
        .map(PathBuf::from)
        .or_else(|| {
            let drive = std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty())?;
            let path = std::env::var_os("HOMEPATH").filter(|v| !v.is_empty())?;
            let mut full = OsString::from(drive);
            full.push(path);
            Some(PathBuf::from(full))
        })
}

/// The directory the configuration lives in: `lyon-rust` below `XDG_CONFIG_HOME`, or
/// below `.config` in the home directory; `%APPDATA%` on Windows.
pub fn config_root() -> Result<PathBuf> {
    #[cfg(unix)]
    {
        let root = match std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
        {
            Some(path) if path.is_absolute() => path,
            Some(_) => return Err("XDG_CONFIG_HOME must be absolute".into()),
            None => home()
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".config"))
                .ok_or("HOME or XDG_CONFIG_HOME is required for profiles")?,
        };
        Ok(root.join("lyon-rust"))
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("APPDATA")
            .filter(|value| !value.is_empty())
            .ok_or("APPDATA is required for profiles")?;
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err("APPDATA must be absolute".into());
        }
        Ok(root.join("lyon-rust"))
    }
}

/// The directory the session store lives in: `lyon-rust` below `XDG_DATA_HOME`, or below
/// `.local/share` in the home directory; `%LOCALAPPDATA%` on Windows.
pub fn data_root() -> Result<PathBuf> {
    #[cfg(unix)]
    {
        let root = std::env::var_os("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .ok_or("请指定 --store")?;
        Ok(root.join("lyon-rust"))
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .ok_or("请指定 --store")?;
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err("APPDATA must be absolute".into());
        }
        Ok(root.join("lyon-rust"))
    }
}

/// The shell every command runs through and the one the prompt names: `cmd.exe` on
/// Windows; `/bin/bash` on Unix when it is there, with a Homebrew `bash >= 4` preferred on
/// macOS; else `/bin/sh`. Commands run under a `022` umask so new files are `0644` and
/// directories `0755` whatever this program inherited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Each platform constructs its own variant; the others exist for the prompt tests.
#[allow(dead_code)]
pub enum Shell {
    Cmd,
    /// `path` is the bash binary; `major` is 0 when the version was not probed.
    Bash { path: &'static str, major: u8 },
    Sh,
}

static SHELL: std::sync::OnceLock<Shell> = std::sync::OnceLock::new();

pub fn shell() -> Shell {
    *SHELL.get_or_init(|| {
        #[cfg(windows)]
        { Shell::Cmd }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            if shell_is_bash() { Shell::Bash { path: "/bin/bash", major: 0 } } else { Shell::Sh }
        }
        #[cfg(target_os = "macos")]
        {
            homebrew_bash()
                .map(|(path, major)| Shell::Bash { path, major })
                .unwrap_or(if shell_is_bash() { Shell::Bash { path: "/bin/bash", major: 3 } } else { Shell::Sh })
        }
    })
}

/// Apple ships `bash` 3.2; a Homebrew `bash >= 4` is used when installed.
#[cfg(target_os = "macos")]
fn homebrew_bash() -> Option<(&'static str, u8)> {
    for path in ["/opt/homebrew/bin/bash", "/usr/local/bin/bash"] {
        let Ok(output) = std::process::Command::new(path).arg("--version").output() else { continue };
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some(major) = bash_major(&text)
            && output.status.success()
            && major >= 4
        {
            return Some((path, major));
        }
    }
    None
}

/// The major version in `bash --version` output, `None` when it does not name one.
#[cfg(any(target_os = "macos", test))]
fn bash_major(version_output: &str) -> Option<u8> {
    let rest = version_output.split("version ").nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Homebrew goes ahead of the system `PATH` on Apple Silicon, so `bash` 5, `python3`
/// and `node` there win over the Apple binaries.
#[cfg(unix)]
const HOMEBREW_PATH_DIRS: [&str; 2] = ["/opt/homebrew/bin", "/opt/homebrew/sbin"];

#[cfg(unix)]
fn homebrew_path_dirs() -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        HOMEBREW_PATH_DIRS.iter().map(PathBuf::from).filter(|dir| dir.is_dir()).collect()
    } else {
        Vec::new()
    }
}

/// The prompt's platform line, from the shell that really runs the commands.
pub fn os_shell_line(os: &str, shell: Shell) -> String {
    match shell {
        Shell::Cmd => format!(
            "OS: {os} · Python is `python` (the interpreter has no version suffix) · shell commands run through `cmd.exe /C`, never a Unix shell: no bash, no `pipefail`, no Unix list commands (`dir` lists a directory) and no Unix paths; use native cmd.exe syntax or `powershell -NoProfile -Command` for PowerShell. Stdin is closed.\n"
        ),
        Shell::Bash { path, major } => {
            let version = match major {
                0 => String::new(),
                3 => " (bash 3.2)".to_owned(),
                major => format!(" (bash {major})"),
            };
            format!(
                "OS: {os} · Python is `python3` · shell commands run through `{path}`{version} with `set -o pipefail` set first, so a pipeline fails when any of its steps fails and `| tail` or `| head` never hides the exit status.\n"
            )
        }
        Shell::Sh => format!(
            "OS: {os} · Python is `python3` · shell commands run through `/bin/sh`: a pipeline's exit status is that of its last step, so check the exit status before piping the output.\n"
        ),
    }
}

pub fn shell_command(command: &str) -> std::process::Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut shell = match shell() {
            Shell::Bash { path, .. } => {
                let mut bash = std::process::Command::new(path);
                bash.arg("-c").arg(format!("set -o pipefail; {command}"));
                bash
            }
            Shell::Sh => {
                let mut sh = std::process::Command::new("/bin/sh");
                sh.args(["-c", command]);
                sh
            }
            Shell::Cmd => std::process::Command::new("cmd.exe"),
        };
        // SAFETY: `umask` is a system call; nothing between it and the return allocates
        // or takes a lock.
        unsafe {
            shell.pre_exec(|| {
                libc::umask(0o022);
                Ok(())
            });
        }
        shell
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut shell = std::process::Command::new(
            std::env::var_os("COMSPEC")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "cmd.exe".into()),
        );
        shell.raw_arg(cmd_line(command));
        shell
    }
}

/// The shell command for `command` run by `shell_type`. Unix has one POSIX shell and runs
/// everything through it, so the request is ignored there; on Windows the plan picks the
/// program and the argument line, and refuses a bare `bash` that would hit
/// `System32\bash.exe`.
pub fn shell_command_typed(
    command: &str,
    shell_type: ShellType,
) -> crate::Result<std::process::Command> {
    #[cfg(windows)]
    {
        win_command(win_plan(command, shell_type)?)
    }
    #[cfg(not(windows))]
    {
        let _ = shell_type;
        Ok(shell_command(command))
    }
}

#[cfg(any(windows, test))]
fn raw_cmd_line(body: &str) -> String {
    format!("/D /S /C \"{body}\"")
}

/// Hook command line handed to `cmd.exe` unchanged as one raw argument. Hooks keep
/// their own shell selection, multiline body and exit status; only the outer quoting
/// and AutoRun suppression are shared with the general shell constructor.
#[cfg(any(windows, test))]
pub(crate) fn hook_cmd_line(command: &str) -> String {
    raw_cmd_line(command)
}

/// Whether a line is nothing but a comment under cmd.exe: `rem`, `@rem`, or a label,
/// which is how `:: note` is read. `rem` counts as a whole word only, so `remote` is a
/// program.
#[cfg(any(windows, test))]
fn is_comment_line(line: &str) -> bool {
    let line = line.trim_start();
    let line = line.strip_prefix('@').map_or(line, str::trim_start);
    if line.starts_with(':') {
        return true;
    }
    match line.get(..3) {
        Some(head) if head.eq_ignore_ascii_case("rem") => {
            let rest = &line[3..];
            rest.is_empty() || rest.starts_with(char::is_whitespace)
        }
        _ => false,
    }
}

/// The program `/terminal` starts: `$SHELL`, else `/bin/sh`, on Unix; `%COMSPEC%`, else
/// `cmd.exe`, on Windows.
pub fn interactive_shell() -> PathBuf {
    #[cfg(unix)]
    {
        std::env::var_os("SHELL")
            .filter(|shell| !shell.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/bin/sh"))
    }
    #[cfg(windows)]
    {
        std::env::var_os("COMSPEC")
            .filter(|shell| !shell.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("cmd.exe"))
    }
}

/// Whether `/bin/bash` is there to run.
#[cfg(unix)]
pub fn shell_is_bash() -> bool {
    std::fs::metadata("/bin/bash").is_ok_and(|meta| {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    })
}

/// The sentence the shell tool's description ends with, naming the shell that runs.
pub fn shell_note() -> String {
    match shell() {
        Shell::Bash { path, .. } => format!(" Runs through {path} with `set -o pipefail`: a pipeline fails when any of its steps fails, so `| tail` or `| head` never hides the exit status, and `$PIPESTATUS` is available."),
        Shell::Sh => " Runs through /bin/sh: a pipeline's exit status is that of its last step, so check the exit status before piping the output.".to_owned(),
        Shell::Cmd =>
        r#" Runs through cmd.exe. To leave a desktop app running, use shell with start "" "C:\path\app.exe" <NUL >NUL 2>&1. background_run kills descendants when its launcher exits. Windows PowerShell 5.1 reads a UTF-8 script without BOM in the legacy ANSI code page, so a .ps1 containing non-ASCII text fails with errors like `Missing closing '}'`; write_file adds the BOM to such scripts automatically, and `powershell -File script.ps1` then runs them as intended."#
        .to_owned(),
    }
}

/// Starts `command` in a process group of its own on Unix, so the whole tree below it can
/// be ended at once. On Windows, starts the child suspended in a new process group
/// (`CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP`) so [`Group::of`] can assign it to a job
/// object before it can spawn any descendants, then resume it.
pub fn own_group(command: &mut tokio::process::Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command
            .as_std_mut()
            .creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
}

/// System directories appended to a child's `PATH` when they exist, Homebrew first.
#[cfg(unix)]
const SYSTEM_PATH_DIRS: [&str; 7] = [
    "/usr/local/bin",
    "/usr/local/go/bin",
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
    "/home/linuxbrew/.linuxbrew/bin",
    "/usr/bin",
    "/bin",
];

/// `(name, home)` of the `/etc/passwd` line whose user id is `uid`.
#[cfg(unix)]
fn passwd_line(raw: &str, uid: u32) -> Option<(&str, &str)> {
    raw.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        let id = fields.next()?.parse::<u32>().ok()?;
        let _group = fields.next()?;
        let _gecos = fields.next()?;
        let home = fields.next()?;
        (id == uid && !home.is_empty()).then_some((name, home))
    })
}

/// `(name, home)` the password database lists for `uid`: `getpwuid_r`, which also asks
/// NSS, then a parse of `/etc/passwd` when that fails or lists nothing.
#[cfg(unix)]
fn passwd_entry(uid: libc::uid_t) -> Option<(OsString, PathBuf)> {
    use std::ffi::CStr;
    let mut size = 16 * 1024usize;
    loop {
        let mut buffer = vec![0u8; size];
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `entry`, `buffer` and `found` are valid for the call and owned here.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                &mut entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && size < 1024 * 1024 {
            size *= 2;
            continue;
        }
        if status != 0 || found.is_null() || entry.pw_name.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        // SAFETY: both pointers are into `buffer`, alive here, and NUL-terminated by the call.
        let (name, dir) = unsafe {
            (
                CStr::from_ptr(entry.pw_name).to_bytes(),
                CStr::from_ptr(entry.pw_dir).to_bytes(),
            )
        };
        return (!dir.is_empty()).then(|| {
            (
                OsString::from(OsStr::from_bytes(name)),
                PathBuf::from(OsStr::from_bytes(dir)),
            )
        });
    }
}

/// `(name, home)` of the current user from the password database.
#[cfg(unix)]
fn current_passwd_entry() -> Option<(OsString, PathBuf)> {
    // SAFETY: `getuid` only reads.
    let uid = unsafe { libc::getuid() };
    passwd_entry(uid).or_else(|| {
        let raw = std::fs::read_to_string("/etc/passwd").ok()?;
        passwd_line(&raw, uid).map(|(name, home)| (OsString::from(name), PathBuf::from(home)))
    })
}

/// The environment variables read from this process that shape a child's; `tmpdir` is
/// the first directory among `$TMPDIR` and `/tmp` that takes a file, `None` when neither
/// does.
#[cfg(unix)]
struct ParentVars {
    home: Option<OsString>,
    user: Option<OsString>,
    lang: Option<OsString>,
    path: Option<OsString>,
    tmpdir: Option<PathBuf>,
}

#[cfg(unix)]
fn nonempty(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

#[cfg(unix)]
impl ParentVars {
    fn current() -> Self {
        Self {
            home: nonempty("HOME"),
            user: nonempty("USER"),
            lang: nonempty("LANG"),
            path: nonempty("PATH"),
            tmpdir: writable_tmp(nonempty("TMPDIR").as_deref()),
        }
    }
}

/// `v20.11.0` as `[20, 11, 0]`, so versions sort by number and not by spelling.
#[cfg(unix)]
fn version_key(name: &str) -> Option<Vec<u64>> {
    let version = name.strip_prefix('v')?;
    let parts: Vec<u64> = version.split('.').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    (!parts.is_empty()).then_some(parts)
}

/// `bin` below the highest-numbered `~/.nvm/versions/node/<version>`.
#[cfg(unix)]
fn newest_nvm_bin(versions: &Path) -> Option<PathBuf> {
    std::fs::read_dir(versions)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let key = version_key(&entry.file_name().into_string().ok()?)?;
            Some((key, entry.path().join("bin")))
        })
        .max_by_key(|(key, _)| key.clone())
        .map(|(_, bin)| bin)
}

/// The directory of the newest `node` under `~/.vscode-server` (or its Insiders twin):
/// the server's own binary, which is what a remote host without a system `node` has.
#[cfg(unix)]
fn newest_vscode_node_dir(home: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for server in [".vscode-server", ".vscode-server-insiders"] {
        let base = home.join(server);
        for (list, inside) in [("bin", "node"), ("cli/servers", "server/node")] {
            let Ok(entries) = std::fs::read_dir(base.join(list)) else {
                continue;
            };
            for entry in entries.flatten() {
                let node = entry.path().join(inside);
                let Ok(meta) = std::fs::metadata(&node) else {
                    continue;
                };
                if !meta.is_file() || meta.mode() & 0o111 == 0 {
                    continue;
                }
                let Ok(modified) = meta.modified() else {
                    continue;
                };
                if newest.as_ref().is_none_or(|(time, _)| modified > *time) {
                    let dir = Path::new(inside)
                        .parent()
                        .filter(|dir| !dir.as_os_str().is_empty())
                        .map(|dir| entry.path().join(dir))
                        .unwrap_or_else(|| entry.path());
                    newest = Some((modified, dir));
                }
            }
        }
    }
    newest.map(|(_, dir)| dir)
}

/// Whether `dir` holds an executable `node`.
#[cfg(unix)]
fn has_node(dir: &Path) -> bool {
    std::fs::metadata(dir.join("node")).is_ok_and(|meta| {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    })
}

/// `PATH` for a child: the entries it already has, in their order, then the directories
/// below the home directory and the system ones when they exist, each once; and, when
/// no entry has `node`, the directory of the newest one under `~/.vscode-server`.
#[cfg(unix)]
fn extended_path(existing: Option<&OsStr>, home: Option<&Path>) -> OsString {
    let parts = path_parts(existing, home, homebrew_path_dirs());
    std::env::join_paths(parts).unwrap_or_else(|_| OsString::from("/usr/bin:/bin"))
}

/// The `PATH` entries: `preferred` directories first, then the ones `existing` has in
/// their order, then the home and system directories, each once.
#[cfg(unix)]
fn path_parts(existing: Option<&OsStr>, home: Option<&Path>, preferred: Vec<PathBuf>) -> Vec<PathBuf> {
    fn push_once(parts: &mut Vec<PathBuf>, dir: PathBuf) {
        if !dir.as_os_str().is_empty() && !parts.contains(&dir) {
            parts.push(dir);
        }
    }
    let mut parts: Vec<PathBuf> = Vec::new();
    for dir in preferred {
        push_once(&mut parts, dir);
    }
    if let Some(existing) = existing {
        for dir in std::env::split_paths(existing) {
            push_once(&mut parts, dir);
        }
    }
    if let Some(home) = home {
        for name in [".local/bin", ".cargo/bin", ".volta/bin", ".bun/bin"] {
            let dir = home.join(name);
            if dir.is_dir() {
                push_once(&mut parts, dir);
            }
        }
        if let Some(bin) = newest_nvm_bin(&home.join(".nvm/versions/node")).filter(|dir| dir.is_dir()) {
            push_once(&mut parts, bin);
        }
    }
    for dir in SYSTEM_PATH_DIRS.iter().map(PathBuf::from).filter(|dir| dir.is_dir()) {
        push_once(&mut parts, dir);
    }
    if !parts.iter().any(|dir| has_node(dir))
        && let Some(dir) = home.and_then(newest_vscode_node_dir)
    {
        push_once(&mut parts, dir);
    }
    if parts.is_empty() {
        parts.push(PathBuf::from("/usr/bin"));
        parts.push(PathBuf::from("/bin"));
    }
    parts
}

/// Whether a new file can be created in `dir`, tried by creating and removing one.
pub fn takes_a_file(dir: &Path) -> bool {
    let probe = dir.join(format!(".lyon-probe-{}-{}", std::process::id(), serial()));
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    match created {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// The first directory among `$TMPDIR` (when set and not empty) and `/tmp` that takes a
/// new file; `None` when neither does.
#[cfg(unix)]
pub fn writable_tmp(tmpdir: Option<&OsStr>) -> Option<PathBuf> {
    tmpdir
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/tmp")])
        .find(|dir| takes_a_file(dir))
}
