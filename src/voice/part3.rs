#[allow(unused_imports)]
use super::*;

#[cfg(test)]
pub(crate) fn pinned_digest(archive: &str, pinned: &'static str) -> String {
    if let Some(dir) = std::env::var_os("LYON_VOICE_FIXTURE_DIGESTS")
        && let Ok(hex) = std::fs::read_to_string(std::path::Path::new(&dir).join(format!("{archive}.sha256")))
    {
        let hex = hex.trim().to_ascii_lowercase();
        if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return hex;
        }
    }
    pinned.to_owned()
}

/// Brings the archive from one source to `dest`, or says why it could not.
/// Installations run inside spawned tasks, so implementations are shareable.
pub(crate) trait Fetcher: Send + Sync {
    fn fetch<'a>(
        &'a self,
        source: &'a Source,
        archive: &'a str,
        dest: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Attempt<()>> + Send + 'a>>;
}

/// Fetches from the real network: HTTP for mirrors and releases, git for Gitee.
pub(crate) struct Network<'a> {
    pub(crate) client: &'a reqwest::Client,
    pub(crate) limits: Limits,
}

impl Fetcher for Network<'_> {
    fn fetch<'a>(
        &'a self,
        source: &'a Source,
        archive: &'a str,
        dest: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Attempt<()>> + Send + 'a>> {
        Box::pin(async move {
            match source {
                Source::Gitee { repo } => fetch_gitee(repo, archive, dest, self.limits).await,
                Source::Mirror(root) => {
                    fetch_http(self.client, &format!("{root}/{archive}"), dest, self.limits).await
                }
                Source::ProjectRelease => {
                    fetch_http(self.client, &project_url(archive), dest, self.limits).await
                }
                Source::Upstream(url) => fetch_http(self.client, url, dest, self.limits).await,
            }
        })
    }
}

/// `GET url` into `dest`. A status, a timeout and a stalled transfer each say
/// so; the body is never quoted, and neither is the URL, which may carry credentials.
pub(crate) async fn fetch_http(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    limits: Limits,
) -> Attempt<()> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let response = client
        .get(url)
        .timeout(limits.total)
        .send()
        .await
        .map_err(|error| request_failed(&error, limits))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("无法写入临时文件：{e}"))?;
    let mut stream = response.bytes_stream();
    let mut received = 0u64;
    loop {
        let next = tokio::time::timeout(limits.stall, stream.next()).await;
        let chunk = match next {
            Err(_) => {
                return Err(format!(
                    "传输停滞（{} 秒没有收到数据）",
                    limits.stall.as_secs()
                ));
            }
            Ok(None) => break,
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(error))) => return Err(request_failed(&error, limits)),
        };
        received += chunk.len() as u64;
        if received > ARCHIVE_LIMIT {
            return Err(format!(
                "来源发送的内容超过 {ARCHIVE_LIMIT} 字节，不是已发布的包"
            ));
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("无法写入临时文件：{e}"))?;
    }
    file.flush()
        .await
        .map_err(|e| format!("无法写入临时文件：{e}"))?;
    Ok(())
}

/// What a failed request says; any URL and its credentials are cut down to the origin.
pub(crate) fn request_failed(error: &reqwest::Error, limits: Limits) -> String {
    if error.is_timeout() {
        if error.is_connect() {
            return format!("连接超时（{} 秒内未能连上）", limits.connect.as_secs());
        }
        return format!("下载超时（{} 秒）", limits.total.as_secs());
    }
    let mut cause = None;
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        cause = Some(inner);
        source = inner.source();
    }
    match cause {
        Some(cause) => format!("请求失败：{}", redact(&cause.to_string())),
        None => "请求失败".to_owned(),
    }
}

/// `url` cut down to its origin, `scheme://host[:port]`: no credentials, path or query.
pub(crate) fn origin(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(parsed) if parsed.has_host() => {
            let host = parsed.host_str().unwrap_or_default();
            let host = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.to_owned()
            };
            match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            }
        }
        Ok(parsed) => format!("{}://", parsed.scheme()),
        Err(_) => match url.split_once("://") {
            Some((scheme, rest)) => {
                let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
                format!(
                    "{scheme}://{}",
                    authority.rsplit('@').next().unwrap_or_default()
                )
            }
            None => url
                .split(['/', '?', '#'])
                .next()
                .unwrap_or_default()
                .rsplit('@')
                .next()
                .unwrap_or_default()
                .to_owned(),
        },
    }
}

/// `text` with every URL cut down to its origin, so a mirror's credentials, path
/// or query never reach a message, whether the text is a URL or a request error
/// that quotes one.
pub(crate) fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let scheme = rest[..at]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |index| index + 1);
        out.push_str(&rest[..scheme]);
        let tail = &rest[scheme..];
        let end = tail
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
                    )
            })
            .unwrap_or(tail.len());
        out.push_str(&origin(&tail[..end]));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// A directory below `parent` that is removed when the guard is dropped. It is
/// created exclusively — `create_dir`, never `create_dir_all`, so an object that
/// already stands at the chosen name is never accepted and nothing below an
/// existing one is written into — under an unpredictable name, with mode 0700
/// so nothing outside this process can read the payload while it is unpacked.
pub(crate) struct Staging(PathBuf);

impl Staging {
    /// Makes a new staging directory below `parent`. `parent` must exist: a
    /// missing parent is an error, not something to create on the user's behalf.
    pub(crate) fn create(parent: &Path, what: &str) -> std::io::Result<Staging> {
        for _ in 0..8 {
            let random = crate::voice_daemon::random_bytes::<16>()
                .ok_or_else(|| std::io::Error::other("OS random source unavailable"))?;
            let name = format!(".lyon-voice-{what}-{}", hex(&random));
            let path = parent.join(name);
            match private_create_dir(&path) {
                Ok(()) => return Ok(Staging(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::other("could not make a fresh staging directory"))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = remove_path(&self.0);
    }
}

/// Signals a blocking extraction worker to stop when the future awaiting it is
/// dropped, so cancellation is cooperative and the worker cannot publish later.
pub(crate) struct CancelOnDrop(Option<Arc<AtomicBool>>);

impl CancelOnDrop {
    pub(crate) fn new(flag: Arc<AtomicBool>) -> Self {
        Self(Some(flag))
    }

    pub(crate) fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(flag) = self.0.take() {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

/// Lower-case hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}

/// Makes `path` as a directory only this user can enter (0700 on Unix). It must
/// not exist: an existing object is `AlreadyExists`, never replaced.
pub(crate) fn private_create_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)
    }
}

/// Runs `command` with its output in `stderr` and waits at most `limit`; a run
/// that outlasts it is killed together with anything it started. `missing`
/// names what is needed when the program cannot be started.
pub(crate) async fn run_bounded(
    command: &mut tokio::process::Command,
    stderr: &Path,
    limit: Duration,
    missing: &str,
) -> Attempt<std::process::ExitStatus> {
    let file = std::fs::File::create(stderr).map_err(|e| format!("无法创建临时文件：{e}"))?;
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(file)
        .kill_on_drop(true);
    crate::platform::own_group(command);
    let mut child = command.spawn().map_err(|e| format!("{missing}（{e}）"))?;
    let Some(mut group) = crate::platform::Group::of(&child) else {
        let _ = child.kill().await;
        return Err(format!("{missing}（无法建立进程组）"));
    };
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(status) => {
            let _ = group.disarm();
            status.map_err(|e| format!("进程失败：{e}"))
        }
        Err(_) => {
            group.kill();
            let _ = child.kill().await;
            Err(format!("超过 {} 秒，已终止", limit.as_secs()))
        }
    }
}

/// The last line something wrote to `stderr`, credentials hidden.
pub(crate) fn last_stderr(stderr: &Path) -> Option<String> {
    let text = std::fs::read_to_string(stderr).ok()?;
    let line = text
        .lines()
        .map(str::trim)
        .rev()
        .find(|line| !line.is_empty())?;
    let line: String = line.chars().take(240).collect();
    Some(redact(&line))
}

/// `fetch_gitee` with the clone placed below `parent`.
pub(crate) async fn fetch_gitee_within(
    parent: &Path,
    repo: &str,
    archive: &str,
    dest: &Path,
    limits: Limits,
) -> Attempt<()> {
    let staging = Staging::create(parent, "gitee").map_err(|e| format!("无法创建临时目录：{e}"))?;
    let stderr = staging.path().join("clone.stderr");
    let mut command = tokio::process::Command::new("git");
    command
        .arg("-c")
        .arg("credential.helper=")
        .arg("-c")
        .arg("http.lowSpeedLimit=1024")
        .arg("-c")
        .arg(format!(
            "http.lowSpeedTime={}",
            limits.stall.as_secs().max(1)
        ))
        .args([
            "clone",
            "--depth=1",
            "--single-branch",
            "--branch",
            VOICE_MODELS_TAG,
            "--",
            repo,
        ])
        .arg(staging.path().join("repo"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS");
    let status = run_bounded(
        &mut command,
        &stderr,
        limits.total,
        "无法启动 git（从 Gitee 下载需要它）",
    )
    .await
    .map_err(|reason| format!("git clone {reason}"))?;
    if !status.success() {
        let said = last_stderr(&stderr).unwrap_or_else(|| "没有输出".to_owned());
        return Err(format!("git clone 失败：{said}"));
    }
    let clone = staging.path().join("repo");
    let joined = clone.join(archive);
    let mut output = std::fs::File::create(dest).map_err(|e| format!("无法写入临时文件：{e}"))?;
    let mut hasher = Sha256::new();
    if joined.is_file() {
        let file = std::fs::File::open(&joined).map_err(|e| format!("无法读取 Gitee 文件：{e}"))?;
        write_hashed(file, &mut output, &mut hasher)
            .map_err(|e| format!("无法写入临时文件：{e}"))?;
    } else {
        for part in parts_in(&clone, archive)? {
            if std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) == 0 {
                let name = part
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                return Err(format!("{name} 为空（分片损坏）"));
            }
            let file =
                std::fs::File::open(&part).map_err(|e| format!("无法读取 Gitee 分片：{e}"))?;
            write_hashed(file, &mut output, &mut hasher)
                .map_err(|e| format!("无法写入临时文件：{e}"))?;
        }
    }
    output
        .flush()
        .map_err(|e| format!("无法写入临时文件：{e}"))?;
    check_sum(&clone.join("SHA256SUMS"), archive, hasher.finalize())
}

/// `archive` from the Gitee branch in `repo` into `dest`.
pub(crate) async fn fetch_gitee(repo: &str, archive: &str, dest: &Path, limits: Limits) -> Attempt<()> {
    fetch_gitee_within(&std::env::temp_dir(), repo, archive, dest, limits).await
}

/// Copies `input` into `output`, adding what it read to `hasher`.
pub(crate) fn write_hashed(
    input: impl Read,
    output: &mut impl Write,
    hasher: &mut Sha256,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        hasher.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
    }
}

/// The pieces `<archive>.part00`, `.part01`, … in `dir`, numbered from 0 without a gap.
pub(crate) fn parts_in(dir: &Path, archive: &str) -> Attempt<Vec<PathBuf>> {
    let prefix = format!("{archive}.part");
    let mut parts: Vec<(usize, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(number) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
                continue;
            };
            if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(number) = number.parse::<usize>() else {
                continue;
            };
            parts.push((number, entry.path()));
        }
    }
    if parts.is_empty() {
        return Err(format!("分支 {VOICE_MODELS_TAG} 中没有 {archive}"));
    }
    parts.sort();
    for (expected, (number, _)) in parts.iter().enumerate() {
        if *number != expected {
            return Err(format!("{archive} 的分片不完整（缺 .part{expected:02}）"));
        }
    }
    Ok(parts.into_iter().map(|(_, path)| path).collect())
}

/// Checks the archive against the branch's `SHA256SUMS`: the file must list it
/// exactly once with a 64-digit hex sum, and the bytes must match. A missing or
/// truncated last part shows up here as a sum that does not match.
pub(crate) fn check_sum(sums: &Path, archive: &str, digest: impl std::fmt::LowerHex) -> Attempt<()> {
    let text = std::fs::read_to_string(sums).map_err(|e| format!("无法读取 SHA256SUMS（{e}）"))?;
    let found = format!("{digest:x}");
    let mut listed: Vec<&str> = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(sum), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        if name.trim_start_matches('*') == archive {
            listed.push(sum);
        }
    }
    match listed.as_slice() {
        [] => Err(format!("SHA256SUMS 中没有 {archive}")),
        [sum] => {
            if sum.len() != 64 || !sum.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("SHA256SUMS 中 {archive} 的校验值无效"));
            }
            if sum.eq_ignore_ascii_case(&found) {
                Ok(())
            } else {
                Err(format!(
                    "{archive} 与 SHA256SUMS 不符（文件损坏或分片不完整）"
                ))
            }
        }
        _ => Err(format!("SHA256SUMS 中 {archive} 有多个条目")),
    }
}

/// How a failed decompression or extraction step is reported to the user.
pub(crate) fn unpack_error(error: impl std::fmt::Display) -> String {
    format!("解压原生语音包失败：{error}")
}

/// Fails once the extraction deadline has passed; checked between members and
/// between chunks so a decompression bomb cannot run without bound.
pub(crate) fn check_unpack_deadline(deadline: Instant) -> Attempt<()> {
    if Instant::now() >= deadline {
        Err("解压超时".to_owned())
    } else {
        Ok(())
    }
}

pub(crate) fn check_unpack_cancel(cancel: &AtomicBool) -> Attempt<()> {
    if cancel.load(Ordering::SeqCst) {
        Err("安装已取消".to_owned())
    } else {
        Ok(())
    }
}

/// The bzip2 stream itself is guarded: every read enforces cancellation, the
/// unpack deadline (including while tar skips over member data), and the
/// expanded-byte bound. A tar terminator alone never ends the check: both
/// passes drain the decoder through its verified EOF so the bzip2 footer and
/// final checksum are validated.
pub(crate) struct CheckedReader {
    pub(crate) inner: bzip2::read::BzDecoder<BufReader<std::fs::File>>,
    pub(crate) deadline: Instant,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) total: u64,
    pub(crate) limit: u64,
}

impl CheckedReader {
    pub(crate) fn new(file: std::fs::File, limits: Limits, deadline: Instant, cancel: Arc<AtomicBool>) -> Self {
        Self {
            inner: bzip2::read::BzDecoder::new(BufReader::new(file)),
            deadline,
            cancel,
            total: 0,
            limit: limits.unpacked_limit,
        }
    }

    pub(crate) fn check_bounds(&self) -> std::io::Result<()> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "安装已取消",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "解压超时",
            ));
        }
        Ok(())
    }
}

impl Read for CheckedReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.check_bounds()?;
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.limit.saturating_sub(self.total);
        if remaining == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "解压后体积超出上限",
                )),
            };
        }
        let cap = remaining.min(buf.len() as u64) as usize;
        let read = self.inner.read(&mut buf[..cap])?;
        self.total += read as u64;
        Ok(read)
    }
}

/// One in-process bzip2/tar stream over `archive`.
pub(crate) type TarStream = tar::Archive<CheckedReader>;

pub(crate) type TarMember<'a> = tar::Entry<'a, CheckedReader>;

pub(crate) fn open_tar(
    archive: &Path,
    limits: Limits,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
) -> Attempt<TarStream> {
    let file = std::fs::File::open(archive).map_err(|e| format!("无法读取下载的文件：{e}"))?;
    Ok(tar::Archive::new(CheckedReader::new(
        file, limits, deadline, cancel,
    )))
}

/// Consumes the rest of the decompressed stream through EOF so bzip2 validates
/// its footer and checksum instead of stopping at tar's archive terminator.
pub(crate) fn drain_tar(stream: TarStream) -> Attempt<()> {
    let mut reader = stream.into_inner();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if reader.read(&mut buffer).map_err(unpack_error)? == 0 {
            return Ok(());
        }
    }
}

pub(crate) const MAX_MEMBER_META_LEN: usize = MAX_MEMBER_PATH_LEN + 1024;

#[derive(Default)]
pub(crate) struct PendingMeta {
    pub(crate) long_name: Option<String>,
    pub(crate) long_link: bool,
    pub(crate) pax_path: Option<String>,
    pub(crate) pax_size: Option<u64>,
    pub(crate) pax_seen: bool,
}

impl PendingMeta {
    pub(crate) fn has_any(&self) -> bool {
        self.long_name.is_some()
            || self.long_link
            || self.pax_path.is_some()
            || self.pax_size.is_some()
            || self.pax_seen
    }
}

pub(crate) fn read_extension_data(mut entry: TarMember<'_>) -> Attempt<Vec<u8>> {
    let size = entry.header().size().unwrap_or(0);
    if size > MAX_MEMBER_META_LEN as u64 {
        return Err("压缩包元数据过大：已拒绝解压".to_owned());
    }
    let mut data = vec![0u8; size as usize];
    if !data.is_empty() {
        entry.read_exact(&mut data).map_err(unpack_error)?;
    }
    Ok(data)
}

pub(crate) fn parse_pending_pax(data: &[u8], pending: &mut PendingMeta) -> Attempt<()> {
    let mut saw_path = false;
    for field in tar::PaxExtensions::new(data) {
        let field = field.map_err(unpack_error)?;
        match field.key_bytes() {
            b"path" => {
                if saw_path {
                    return Err("压缩包路径元数据重复：已拒绝解压".to_owned());
                }
                saw_path = true;
                let value = std::str::from_utf8(field.value_bytes())
                    .map_err(|_| "压缩包里的路径不受信任（非 UTF-8）：已拒绝解压".to_owned())?;
                pending.pax_path = Some(value.to_owned());
            }
            b"size" => {
                let value = std::str::from_utf8(field.value_bytes())
                    .ok()
                    .and_then(|text| text.parse::<u64>().ok())
                    .ok_or_else(|| "压缩包大小元数据无效：已拒绝解压".to_owned())?;
                if pending.pax_size.is_some() {
                    return Err("压缩包大小元数据重复：已拒绝解压".to_owned());
                }
                pending.pax_size = Some(value);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Yields the next real member, consuming GNU/PAX metadata headers with a
/// bounded allocation so tar cannot reserve an attacker-declared extension size.
pub(crate) fn next_member<'a>(
    entries: &mut tar::Entries<'a, CheckedReader>,
    pending: &mut PendingMeta,
    limits: Limits,
    deadline: Instant,
    cancel: &AtomicBool,
    raw_count: &mut usize,
) -> Attempt<Option<(TarMember<'a>, PathBuf, bool)>> {
    loop {
        let Some(entry) = entries.next() else {
            if pending.has_any() {
                return Err("压缩包元数据后没有成员：已拒绝解压".to_owned());
            }
            return Ok(None);
        };
        check_unpack_cancel(cancel)?;
        check_unpack_deadline(deadline)?;
        *raw_count += 1;
        if *raw_count > limits.member_limit {
            return Err("压缩包条目过多：已拒绝解压".to_owned());
        }
        let entry = entry.map_err(unpack_error)?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::GNULongName {
            if pending.long_name.is_some() {
                return Err("压缩包路径元数据重复：已拒绝解压".to_owned());
            }
            let data = read_extension_data(entry)?;
            let data = data.strip_suffix(b"\0").unwrap_or(&data);
            let name = std::str::from_utf8(data)
                .map_err(|_| "压缩包里的路径不受信任（非 UTF-8）：已拒绝解压".to_owned())?;
            pending.long_name = Some(name.to_owned());
            continue;
        }
        if kind == tar::EntryType::GNULongLink {
            if pending.long_link {
                return Err("压缩包链接元数据重复：已拒绝解压".to_owned());
            }
            read_extension_data(entry)?;
            pending.long_link = true;
            continue;
        }
        if kind == tar::EntryType::XHeader {
            if pending.pax_seen {
                return Err("压缩包元数据重复：已拒绝解压".to_owned());
            }
            let data = read_extension_data(entry)?;
            parse_pending_pax(&data, pending)?;
            pending.pax_seen = true;
            continue;
        }
        if let Some(pax_size) = pending.pax_size.take()
            && pax_size != entry.header().size().unwrap_or(0) {
                return Err("压缩包大小元数据不一致：已拒绝解压".to_owned());
            }
        let name_override = pending.long_name.take().or_else(|| pending.pax_path.take());
        pending.long_link = false;
        pending.pax_seen = false;
        let (path, is_dir) = member_of(&entry, name_override.as_deref())?;
        return Ok(Some((entry, path, is_dir)));
    }
}

/// The member's path and whether it is a directory, refused when it is a link,
/// a special entry, or a name that could leave the unpack directory. Only
/// regular files and directories are ever accepted.
pub(crate) fn member_of(entry: &TarMember<'_>, override_name: Option<&str>) -> Attempt<(PathBuf, bool)> {
    let is_dir = match entry.header().entry_type() {
        tar::EntryType::Regular => false,
        tar::EntryType::Directory => true,
        tar::EntryType::Symlink => return Err("压缩包里有符号链接：已拒绝解压".to_owned()),
        tar::EntryType::Link => return Err("压缩包里有硬链接：已拒绝解压".to_owned()),
        _ => return Err("压缩包条目类型不受支持：已拒绝解压".to_owned()),
    };
    let raw = entry.path_bytes();
    if raw.len() > MAX_MEMBER_PATH_LEN {
        return Err("压缩包里的路径过长：已拒绝解压".to_owned());
    }
    let fallback = std::str::from_utf8(&raw)
        .map_err(|_| "压缩包里的路径不受信任（非 UTF-8）：已拒绝解压".to_owned())?;
    let name = override_name.unwrap_or(fallback);
    if name.len() > MAX_MEMBER_PATH_LEN {
        return Err("压缩包里的路径过长：已拒绝解压".to_owned());
    }
    let name = if is_dir { name.strip_suffix('/').unwrap_or(name) } else { name };
    check_member_name(name)?;
    Ok((PathBuf::from(name), is_dir))
}

/// The listing pass: decodes the whole stream without writing a byte, refusing
/// an archive with any link, special entry or untrusted member name.
pub(crate) fn list_members(mut stream: TarStream, limits: Limits, deadline: Instant, cancel: &AtomicBool) -> Attempt<Vec<PathBuf>> {
    let mut members = Vec::new();
    {
        let mut entries = stream.entries().map_err(unpack_error)?.raw(true);
        let mut pending = PendingMeta::default();
        let mut raw_count = 0usize;
        while let Some((_, path, _)) = next_member(
            &mut entries,
            &mut pending,
            limits,
            deadline,
            cancel,
            &mut raw_count,
        )? {
            if members.len() >= limits.member_limit {
                return Err("压缩包条目过多：已拒绝解压".to_owned());
            }
            members.push(path);
        }
    }
    drain_tar(stream)?;
    Ok(members)
}

/// The extraction pass: writes regular files and directories only, never
/// creating or following a link, keeping execute bits where the archive had
/// them and failing on a truncated entry or a name that already exists.
#[cfg(test)]
pub(crate) static TEST_CANCEL_MEMBER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) static TEST_CANCEL_MEMBER_HIT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn extract_members(
    mut stream: TarStream,
    into: &Path,
    limits: Limits,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Attempt<()> {
    let mut total = 0u64;
    {
        let mut entries = stream.entries().map_err(unpack_error)?.raw(true);
        let mut pending = PendingMeta::default();
        let mut raw_count = 0usize;
        while let Some((mut entry, path, is_dir)) = next_member(
            &mut entries,
            &mut pending,
            limits,
            deadline,
            cancel,
            &mut raw_count,
        )? {
        let dest = into.join(&path);
        if is_dir {
            if path != Path::new(".") {
                std::fs::create_dir_all(&dest).map_err(unpack_error)?;
            }
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(unpack_error)?;
        }
        let mode = entry.header().mode().unwrap_or(0o644);
        let size = entry.header().size().unwrap_or(0);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(unpack_error)?;
        let mut written = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            check_unpack_cancel(cancel)?;
            check_unpack_deadline(deadline)?;
            let read = entry.read(&mut buffer).map_err(unpack_error)?;
            if read == 0 {
                break;
            }
            written += read as u64;
            total += read as u64;
            if total > limits.unpacked_limit {
                return Err("解压原生语音包失败：解压后体积超出上限".to_owned());
            }
            file.write_all(&buffer[..read]).map_err(unpack_error)?;
        }
        if written != size {
            return Err("解压原生语音包失败：压缩包数据不完整".to_owned());
        }
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(perm)).map_err(unpack_error)?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        #[cfg(test)]
        {
            let configured = TEST_CANCEL_MEMBER
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if configured.is_some_and(|marker| path == Path::new(&marker)) {
                TEST_CANCEL_MEMBER_HIT.store(true, Ordering::SeqCst);
                cancel.store(true, Ordering::SeqCst);
            }
        }
        }
    }
    drain_tar(stream)?;
    Ok(())
}

/// A member name that stays inside the unpack directory: relative, without a
/// `..` component, without control characters, and without a Windows drive or
/// UNC prefix, whichever platform unpacks it.
pub(crate) fn check_member_name(name: &str) -> Attempt<()> {
    if name.is_empty() || name.starts_with('/') || name.starts_with('\\') {
        return Err(format!("压缩包里的路径不受信任（{name}）：已拒绝解压"));
    }
    if name.contains('\\')
        || name.contains(':')
        || name.chars().any(char::is_control)
        || name.split('/').any(|part| part.is_empty() && name != part || part == "..")
    {
        return Err(format!("压缩包里的路径不受信任（{name}）：已拒绝解压"));
    }
    Ok(())
}

/// Unpacks the tar.bz2 at `archive` into the empty `into` entirely in process:
/// a streaming `bzip2::read::BzDecoder` feeds `tar::Archive`, so the system
/// `tar` — absent from Windows, or Git Bash's ahead of it on PATH — cannot
/// change what is extracted. Bytes that are not a bzip2 stream are refused
/// first. The stream is read twice: a listing pass that validates every member
/// name and type before anything is written, then an extraction pass. Links of
/// either kind and special entries are refused. Both passes run on a blocking
/// worker that owns the staging directory and polls a cancellation signal;
/// the caller checks the same signal before publishing and drops the future's
/// guard to stop a detached worker, whose staging directory is removed when it
/// exits. After extraction the directory is walked without following links,
/// and anything that is not a plain file or a directory — or a listed member
/// that is missing — fails the attempt.
pub(crate) fn unpack(archive: &Path, into: &Path, limits: Limits, cancel: &Arc<AtomicBool>) -> Attempt<()> {
    check_unpack_cancel(cancel)?;
    let mut head = [0u8; 3];
    let mut file = std::fs::File::open(archive).map_err(|e| format!("无法读取下载的文件：{e}"))?;
    file.read_exact(&mut head)
        .map_err(|_| "收到的不是 tar.bz2 文件（可能是错误页或空文件）".to_owned())?;
    if &head != b"BZh" {
        return Err("收到的不是 tar.bz2 文件（可能是错误页）".to_owned());
    }
    let deadline = Instant::now() + limits.unpack;
    let listing = open_tar(archive, limits, deadline, cancel.clone())?;
    let members = list_members(listing, limits, deadline, cancel)?;
    check_unpack_cancel(cancel)?;
    let extraction = open_tar(archive, limits, deadline, cancel.clone())?;
    extract_members(extraction, into, limits, deadline, cancel)?;
    check_unpack_cancel(cancel)?;
    verify_unpacked(into, &members)?;
    Ok(())
}

/// Unpacks an offline voice tar.bz2 with the same native decoder the Rust
/// installer uses, for `install.ps1` to call through a hidden CLI flag instead
/// of an external `tar`. `into` must be an empty directory.
pub fn unpack_voice_archive(archive: &Path, into: &Path) -> Result<()> {
    std::fs::create_dir_all(into)?;
    if std::fs::read_dir(into)?.next().is_some() {
        return Err("解压目标目录必须是空目录".into());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    unpack(archive, into, LIMITS, &cancel).map_err(|error| error.into())
}

/// Walks `root` without following links: every entry is a plain file or a
/// directory, nothing is a link of either kind, and every `member` of the
/// listing stands below `root` as what tar said it is.
pub(crate) fn verify_unpacked(root: &Path, members: &[PathBuf]) -> Attempt<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| format!("无法检查解压结果：{e}"))? {
            let entry = entry.map_err(|e| format!("无法检查解压结果：{e}"))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("无法检查解压结果：{e}"))?;
            let kind = meta.file_type();
            if kind.is_symlink() {
                return Err(format!("解压结果里有符号链接（{}）：已拒绝安装", path.display()));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::{FileTypeExt, MetadataExt};
                if kind.is_symlink_dir() || meta.file_attributes() & 0x0400 != 0 {
                    return Err(format!("解压结果里有链接（{}）：已拒绝安装", path.display()));
                }
            }
            if meta.is_dir() {
                stack.push(path);
            } else if !meta.is_file() {
                return Err(format!("解压结果里有不支持的文件类型（{}）：已拒绝安装", path.display()));
            }
        }
    }
    for member in members {
        let path = root.join(member);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return Err(format!("解压结果缺少 {}：已拒绝安装", member.display()));
        };
        if !meta.is_file() && !meta.is_dir() {
            return Err(format!("解压结果里的 {} 不是普通文件：已拒绝安装", member.display()));
        }
    }
    Ok(())
}

/// How many times a directory rename is retried before giving up.
pub(crate) const RENAME_TRIES: u32 = 10;

/// Renames, giving Windows a moment to let go of a directory it is still scanning.
pub(crate) async fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..RENAME_TRIES {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => last = Some(error),
        }
        if attempt + 1 < RENAME_TRIES {
            tokio::time::sleep(Duration::from_millis(20 * (attempt as u64 + 1))).await;
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// Whether anything stands at `path` — a directory, a regular file or a link,
/// even a dangling one. Only `NotFound` means nothing is there; any other error
/// is returned rather than taken for absence.
pub(crate) fn destination_present(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// How [`remove_path`] removes an entry: a directory tree is recursed into, a
/// link is removed itself without touching what it points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    Recursive,
    LinkDir,
    File,
}

/// How an entry described by `is_dir` and `is_link` is removed: a directory
/// link (a symlink, or on Windows a directory symlink or junction) is removed
/// itself with `remove_dir`, never recursed into, so its target is left alone.
pub(crate) fn removal_for(is_dir: bool, is_link: bool) -> Removal {
    if is_link {
        if is_dir {
            Removal::LinkDir
        } else {
            Removal::File
        }
    } else if is_dir {
        Removal::Recursive
    } else {
        Removal::File
    }
}

/// The Win32 file attribute bits used to classify an entry on Windows.
/// `FILE_ATTRIBUTE_DIRECTORY` stays set on a directory symlink or junction even
/// though `std::fs::Metadata::is_dir` reports false for them, and a link carries
/// `FILE_ATTRIBUTE_REPARSE_POINT`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// How an entry with Win32 file `attributes` is removed: a directory link (a
/// symlink or a junction: `FILE_ATTRIBUTE_REPARSE_POINT` together with
/// `FILE_ATTRIBUTE_DIRECTORY`) is removed itself with `remove_dir`, never
/// recursed into, because `Metadata::is_dir` is false for it.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn removal_for_attributes(attributes: u32) -> Removal {
    removal_for(
        attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
    )
}

/// How an entry described by `meta` from `symlink_metadata` is removed. On
/// Windows a directory symlink or junction has `Metadata::is_dir` false, so a
/// directory link is recognised by `FileTypeExt::is_symlink_dir` or by the
/// directory attribute plus the reparse point.
#[cfg(windows)]
pub(crate) fn removal_for_metadata(meta: &std::fs::Metadata) -> Removal {
    use std::os::windows::fs::{FileTypeExt, MetadataExt};
    let file_type = meta.file_type();
    if file_type.is_symlink_dir() {
        return Removal::LinkDir;
    }
    if file_type.is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return removal_for_attributes(meta.file_attributes());
    }
    removal_for(meta.is_dir(), false)
}

#[cfg(not(windows))]
pub(crate) fn removal_for_metadata(meta: &std::fs::Metadata) -> Removal {
    removal_for(meta.is_dir(), meta.file_type().is_symlink())
}

/// Removes `path` — a regular file, a symlink or a directory — without following
/// symlinks: a link is removed itself and what it points at is left alone.
pub(crate) fn remove_path(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    match removal_for_metadata(&meta) {
        Removal::Recursive => std::fs::remove_dir_all(path),
        Removal::LinkDir => std::fs::remove_dir(path),
        Removal::File => std::fs::remove_file(path),
    }
}
