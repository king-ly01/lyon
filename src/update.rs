//! `/update`: asks the GitHub releases of the project whether a version newer than this
//! build exists and, on request, installs it over the running executable. Everything that
//! comes off the network is bounded, checked against the release's `SHA256SUMS` and
//! unpacked in memory before anything on disk changes, and the executable itself is
//! swapped in one rename.

use crate::{Result, platform};
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use reqwest::{Client, Response, Url, redirect::Policy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

/// The GitHub release document the updater reads; the assets are downloaded from the
/// addresses it names.
pub const RELEASES: &str = "https://api.github.com/repos/king-ly01/lyon/releases/latest";
/// Metadata request timeout (release check API).
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Whole-request timeout for downloading release archives and checksums.
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(30);

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const REDIRECTS: usize = 5;
const RELEASES_LIMIT: usize = 1024 * 1024;
const SUMS_LIMIT: usize = 64 * 1024;
const ARCHIVE_LIMIT: usize = 128 * 1024 * 1024;
const BINARY_LIMIT: usize = 256 * 1024 * 1024;
const SUMS: &str = "SHA256SUMS";
const MANIFEST: &str = "RELEASE_MANIFEST.json";
const MANIFEST_SIG: &str = "RELEASE_MANIFEST.sig";
const MANIFEST_LIMIT: usize = 16 * 1024;
const SIG_LIMIT: usize = 1024;
#[cfg(not(test))]
const RELEASE_PUBKEY: [u8; 32] = [
    0x60,0x5c,0xa8,0x02,0x44,0xa9,0x7e,0x01,0xea,0x34,0xbc,0x05,0x97,0xb8,0x3d,0x52,
    0x4b,0xc8,0x8c,0x50,0x78,0xe4,0x65,0xa5,0x16,0x7c,0x7c,0x1c,0xf5,0x2a,0xbd,0x66,
];
#[cfg(test)]
const RELEASE_PUBKEY: [u8; 32] = [
    0xb1,0x8f,0xae,0x13,0x8e,0x16,0x55,0x93,0x40,0xa2,0xbc,0x0a,0xf9,0x5c,0x57,0x7c,
    0x68,0x93,0x08,0x84,0x66,0xe3,0x27,0xdf,0x63,0xf0,0x7e,0x34,0xbd,0x69,0x3a,0xfd,
];

type Version = (u64, u64, u64);

pub(crate) struct UpdateNotice {
    pub latest_version: String,
    pub recommended: bool,
    pub notes: String,
}

fn summarize_release_notes(body: &str) -> String {
    let mut lines = Vec::new();
    let mut chars = 0usize;
    for raw in body.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || (trimmed.starts_with("<!--") && trimmed.ends_with("-->")) || trimmed.starts_with("min_version") {
            continue;
        }
        let clean: String = trimmed
            .chars()
            .filter(|c| !c.is_control() || *c == '\t')
            .take(120)
            .collect();
        if clean.is_empty() {
            continue;
        }
        if chars + clean.chars().count() > 480 || lines.len() >= 6 {
            lines.push("…".to_owned());
            break;
        }
        chars += clean.chars().count();
        lines.push(clean);
    }
    lines.join("\n")
}

fn cache_path() -> Result<PathBuf> {
    Ok(platform::config_root()?.join("update-check.json"))
}

fn read_cache(path: &Path) -> Result<Value> {
    let Some(file) = platform::open_config(path)? else {
        return Ok(json!({}));
    };
    let mut bytes = Vec::new();
    file.take(RELEASES_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(|value| bytes.len() <= RELEASES_LIMIT && value.is_object())
        .unwrap_or_else(|| json!({})))
}

fn version_text(tag: &str) -> Option<&str> {
    parse_version(tag)?;
    Some(tag.strip_prefix('v').unwrap_or(tag))
}

pub(crate) fn save_skipped_version(version: &str) -> Result<()> {
    save_skip(&cache_path()?, version)
}

fn save_skip(path: &Path, version: &str) -> Result<()> {
    let _lock = platform::config_lock(path)?;
    let mut cache = read_cache(path)?;
    cache["skipped_version"] =
        json!(version_text(version).ok_or_else(|| crate::t!("无法解析版本信息"))?);
    platform::atomic_config(path, &serde_json::to_vec(&cache)?)
}

fn disabled(ci: Option<OsString>, opt_out: Option<OsString>) -> bool {
    ci.is_some_and(|value| !value.is_empty()) || opt_out.is_some_and(|value| value == "1")
}

pub(crate) async fn startup_check() -> Option<UpdateNotice> {
    if disabled(
        std::env::var_os("CI"),
        std::env::var_os("LYON_RUST_NO_UPDATE_CHECK"),
    ) {
        return None;
    }
    let now = UNIX_EPOCH.elapsed().ok()?.as_secs();
    startup_at(&cache_path().ok()?, now, async {
        let builder = Client::builder()
            .user_agent(format!("lyon-rust/{CURRENT}"))
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(6))
            .timeout(Duration::from_secs(8));
        let client = platform::with_system_proxy(builder).build().ok()?;
        let bytes = fetch(&client, &address(RELEASES).ok()?, RELEASES_LIMIT)
            .await
            .ok()?;
        serde_json::from_slice(&bytes).ok()
    })
    .await
}

async fn startup_at(
    path: &Path,
    now: u64,
    fetch_latest: impl Future<Output = Option<Value>>,
) -> Option<UpdateNotice> {
    let mut cache = read_cache(path).ok()?;
    let fresh = cache["checked_at"]
        .as_u64()
        .and_then(|at| now.checked_sub(at))
        .is_some_and(|age| age < 3600);
    if !fresh
        || cache["latest_version"]
            .as_str()
            .and_then(version_text)
            .is_none()
    {
        let release = fetch_latest.await?;
        let latest = version_text(release["tag_name"].as_str()?)?;
        let body = release["body"].as_str().unwrap_or_default();
        let min_version = body.lines().find_map(|line| {
            let line = line
                .trim()
                .trim_start_matches("<!--")
                .trim_end_matches("-->")
                .trim();
            let value = line
                .strip_prefix("min_version")?
                .trim_start()
                .strip_prefix([':', '='])?;
            version_text(value.trim())
        });
        let _lock = platform::config_lock(path).ok()?;
        let current_cache = read_cache(path).ok()?;
        cache = json!({
            "checked_at": now,
            "latest_version": latest,
            "skipped_version": current_cache["skipped_version"].as_str().and_then(version_text),
            "notice": summarize_release_notes(body),
            "min_version": min_version,
        });
        platform::atomic_config(path, &serde_json::to_vec(&cache).ok()?).ok()?;
    }
    let latest_version = version_text(cache["latest_version"].as_str()?)?;
    let current = parse_version(CURRENT)?;
    let latest = parse_version(latest_version)?;
    let recommended = cache["min_version"]
        .as_str()
        .and_then(parse_version)
        .is_some_and(|min| current < min);
    let skipped = cache["skipped_version"].as_str().and_then(parse_version) == Some(latest);
    let notes = cache["notice"]
        .as_str()
        .map(summarize_release_notes)
        .unwrap_or_default();
    (latest > current && (recommended || !skipped)).then(|| UpdateNotice {
        latest_version: latest_version.to_owned(),
        recommended,
        notes,
    })
}

/// The newest release, relative to this build.
#[derive(Debug)]
pub enum Status {
    Latest,
    Available(String),
}

/// A release: its tag, the version the tag names (`None` for a tag naming none, which is
/// never newer than this build) and its assets by name and download address.
#[derive(Debug)]
pub(crate) struct Release {
    pub(crate) tag: String,
    pub(crate) version: Option<Version>,
    pub(crate) assets: Vec<(String, String)>,
}

/// Asks GitHub for the newest release; the client speaks to `https` addresses only.
pub async fn check() -> Result<Status> {
    let client = client(true)?;
    Ok(match fetch_release(&client, &address(RELEASES)?).await? {
        Some(release) => Status::Available(release.tag),
        None => Status::Latest,
    })
}

/// Installs the newest release over the running executable; the message for the user.
pub async fn install_latest() -> Result<String> {
    let exe = std::env::current_exe().map_err(|_| crate::t!("无法确定程序路径"))?;
    let report = run(client(true)?, true, RELEASES, &exe, true).await?;
    // Upgrade path: clean legacy voice models/runtimes and migrate legacy voice.json.
    crate::voice::cleanup_legacy_voice_assets_all();
    let _ = crate::voice::VoiceConfig::load();
    Ok(report)
}

/// Removes the updater-created backup that replacing a running Windows executable leaves
/// behind, only when the updater's own pending-cleanup marker confirms it. On Unix,
/// replacement is an atomic rename and no backup file is created, so startup never removes
/// anything next to the executable.
pub fn cleanup(exe: &Path) {
    #[cfg(windows)]
    cleanup_pending(exe);
    #[cfg(not(windows))]
    let _ = exe;
}

/// Checks for a newer release and, when `install` is set, downloads it, checks it against
/// `SHA256SUMS` and replaces `exe`; the message for the user either way. With
/// `https_only` an `http://` `releases` address is refused before any request is made.
pub(crate) async fn run(
    client: Client,
    https_only: bool,
    releases: &str,
    exe: &Path,
    install: bool,
) -> Result<String> {
    let releases = address(releases)?;
    if https_only && releases.scheme() != "https" {
        return Err(crate::t!("自动更新只接受 HTTPS 地址").into());
    }
    let Some(release) = fetch_release(&client, &releases).await? else {
        return Ok(crate::t!("当前已是最新版本 Lyon {}", CURRENT));
    };
    if !install {
        return Ok(crate::i18n::render(
            "发现新版本 Lyon {tag}（当前 {}），使用 /update 更新",
            &[&CURRENT],
            &[("tag", &release.tag)],
        ));
    }
    install_release(&client, releases.scheme(), &release, exe).await?;
    let tag = format!("v{}", release.tag.trim_start_matches('v'));
    Ok(crate::t!("已更新至 Lyon {}，重启 lyon 后生效", tag))
}

/// Downloads the release's `SHA256SUMS` and the asset for this platform into temporary
/// files next to `exe`, checks the asset against the sums and replaces `exe` with the
/// one file the asset holds. Both files go away with the returned guards, whichever way
/// this ends.
async fn install_release(
    client: &Client,
    scheme: &str,
    release: &Release,
    exe: &Path,
) -> Result<()> {
    let asset = asset_name()?;
    let dir = exe
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let address_of = |name: &str| -> Result<Url> {
        let mut matches = release.assets.iter().filter(|(found, _)| found == name);
        let (_, url) = matches
            .next()
            .ok_or_else(|| crate::t!("发布中缺少 {}", name))?;
        if matches.next().is_some() {
            return Err(crate::t!("发布中存在重复的 {} 条目", name).into());
        }
        let url = address(url)?;
        if url.scheme() != scheme {
            return Err(crate::t!("下载地址无效").into());
        }
        Ok(url)
    };
    let manifest_bytes = fetch(client, &address_of(MANIFEST)?, MANIFEST_LIMIT).await?;
    let signature = fetch(client, &address_of(MANIFEST_SIG)?, SIG_LIMIT).await?;
    let expected = verify_manifest(&manifest_bytes, &signature, release, asset)?;
    let sums = download(client, dir, &address_of(SUMS)?, SUMS_LIMIT).await?;
    let archive = download(client, dir, &address_of(asset)?, ARCHIVE_LIMIT).await?;
    let archive = archive.read()?;
    verify(&sums.read()?, asset, &archive)?;
    if !expected.eq_ignore_ascii_case(&format!("{:x}", Sha256::digest(&archive))) {
        return Err(crate::t!("已签名清单与下载文件不匹配，已放弃更新").into());
    }
    let binary = extract(&archive, asset)?;
    validate_executable(&binary, asset)?;
    replace(exe, &binary)?;
    Ok(())
}

/// Verify the detached Ed25519 signature over `RELEASE_MANIFEST.json` and return
/// the expected SHA-256 for `asset`. The manifest binds release tag, version,
/// platform asset name and archive digest; a missing, duplicate, forged or
/// wrong-target manifest is refused before any artifact is downloaded.
pub(crate) fn verify_manifest(
    manifest: &[u8],
    signature: &[u8],
    release: &Release,
    asset: &str,
) -> Result<String> {
    let key = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, RELEASE_PUBKEY);
    key.verify(manifest, signature)
        .map_err(|_| crate::t!("发布清单签名无效，已拒绝更新"))?;
    let value: Value = serde_json::from_slice(manifest)
        .map_err(|_| crate::t!("发布清单格式无效"))?;
    if value["schema"].as_u64() != Some(1) {
        return Err(crate::t!("发布清单格式无效").into());
    }
    let tag = value["tag"]
        .as_str()
        .ok_or_else(|| crate::t!("发布清单缺少版本标签"))?;
    let version = value["version"]
        .as_str()
        .ok_or_else(|| crate::t!("发布清单缺少版本号"))?;
    let release_version = release
        .version
        .map(|(a, b, c)| format!("{a}.{b}.{c}"))
        .ok_or_else(|| crate::t!("发布版本号无效"))?;
    if tag != release.tag || version != release_version {
        return Err(crate::t!("发布清单与当前发布版本不匹配").into());
    }
    let digest = value["platforms"][asset]
        .as_str()
        .ok_or_else(|| crate::t!("发布清单不包含当前平台"))?;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(crate::t!("发布清单摘要无效").into());
    }
    Ok(digest.to_owned())
}

/// Check the executable header matches the release asset's platform and CPU
/// architecture before replacing the running binary.
pub(crate) fn validate_executable(bytes: &[u8], asset: &str) -> Result<()> {
    let ok = if asset.contains("linux") {
        let arch = if asset.contains("arm64") || asset.contains("aarch64") { 183u16 } else { 62u16 };
        bytes.len() >= 20
            && &bytes[0..4] == b"\x7fELF"
            && bytes[5] == 1
            && u16::from_le_bytes([bytes[18], bytes[19]]) == arch
    } else if asset.contains("macos") {
        let cpu = if asset.contains("arm64") || asset.contains("aarch64") {
            0x0100_000c_u32
        } else {
            0x0100_0007_u32
        };
        bytes.len() >= 8
            && &bytes[0..4] == b"\xcf\xfa\xed\xfe"
            && u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) == cpu
    } else if asset.contains("windows") {
        if bytes.len() < 64 || &bytes[0..2] != b"MZ" {
            false
        } else {
            let offset = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
            let end = offset.saturating_add(6);
            bytes.len() >= end
                && &bytes[offset..offset + 4] == b"PE\0\0"
                && bytes[offset + 4..end] == 0x8664u16.to_le_bytes()
        }
    } else {
        false
    };
    if ok {
        Ok(())
    } else {
        Err(crate::t!("下载的程序格式或架构与当前平台不匹配").into())
    }
}

/// The client the updater makes every request with: it names itself
/// `lyon-rust/<version>` (GitHub refuses anonymous clients), waits at most [`TIMEOUT`]
/// and follows at most [`REDIRECTS`] redirects, to `https` addresses only when
/// `https_only` is set.
pub(crate) fn client(https_only: bool) -> Result<Client> {
    let builder = Client::builder()
        .user_agent(format!("lyon-rust/{CURRENT}"))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() > REDIRECTS {
                attempt.error("too many redirects")
            } else if https_only && attempt.url().scheme() != "https" {
                attempt.error("redirect to a non-https address")
            } else {
                attempt.follow()
            }
        }));
    platform::with_system_proxy(builder)
        .build()
        .map_err(|_| crate::t!("无法初始化更新客户端").into())
}

/// An `http` or `https` address with a host and no credentials; anything else is refused.
fn address(text: &str) -> Result<Url> {
    let url = Url::parse(text).map_err(|_| crate::t!("更新地址无效"))?;
    if text.chars().any(char::is_control)
        || !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(crate::t!("更新地址无效").into());
    }
    Ok(url)
}

/// The newest release when it is newer than this build, `None` otherwise; a tag that
/// names no version counts as not newer.
async fn fetch_release(client: &Client, releases: &Url) -> Result<Option<Release>> {
    let body = fetch(client, releases, RELEASES_LIMIT).await?;
    let release = parse_release(&body)?;
    let current = parse_version(CURRENT);
    Ok(release
        .version
        .zip(current)
        .is_some_and(|(found, current)| newer(found, current))
        .then_some(release))
}

/// `GET url`, keeping at most `limit` bytes of the body. A status that is not 2xx is
/// reported as `HTTP <status>`; nothing of a body is ever shown.
async fn fetch(client: &Client, url: &Url, limit: usize) -> Result<Vec<u8>> {
    let mut stream = send(client, url, TIMEOUT).await?.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| crate::t!("更新数据传输中断"))?;
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(crate::t!("更新数据过大").into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// `GET url` into a new temporary file below `dir`, at most `limit` bytes; the file goes
/// away with the returned guard unless it is renamed into place.
async fn download(client: &Client, dir: &Path, url: &Url, limit: usize) -> Result<Temporary> {
    let response = send(client, url, DOWNLOAD_TIMEOUT).await?;
    let (temporary, mut file) = Temporary::create(dir)?;
    let mut stream = response.bytes_stream();
    let mut total = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| crate::t!("更新数据传输中断"))?;
        total = total
            .checked_add(chunk.len())
            .filter(|total| *total <= limit)
            .ok_or_else(|| crate::t!("更新数据过大"))?;
        file.write_all(&chunk)
            .map_err(|error| crate::t!("无法写入临时文件：{error}", error = error))?;
    }
    Ok(temporary)
}

async fn send(client: &Client, url: &Url, timeout: Duration) -> Result<Response> {
    let response = client
        .get(url.clone())
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| request_error(&error, timeout))?;
    if !response.status().is_success() {
        return Err(crate::t!("更新服务器返回 HTTP {}", response.status().as_u16()).into());
    }
    Ok(response)
}

/// What a failed request says. A connect timeout is reported with its own
/// [`CONNECT_TIMEOUT`], since never reaching the server after 15 seconds is a different
/// problem from a download that ran out of the request's `timeout`; the two timeouts
/// are told apart by the error's connect flag, which only the TCP connect sets.
fn request_error(error: &reqwest::Error, timeout: Duration) -> String {
    if !error.is_timeout() {
        crate::t!("更新请求失败").to_owned()
    } else if error.is_connect() {
        crate::t!(
            "更新连接超时（{} 秒内未能连上更新服务器，请检查网络或代理）",
            CONNECT_TIMEOUT.as_secs()
        )
    } else {
        crate::t!("更新请求超时（{} 秒）", timeout.as_secs())
    }
}

/// Reads `tag_name` and `assets[] { name, browser_download_url }` from a release
/// document; a document without a tag is refused without being quoted.
pub(crate) fn parse_release(body: &[u8]) -> Result<Release> {
    let value: Value = serde_json::from_slice(body).map_err(|_| crate::t!("无法解析版本信息"))?;
    let tag = value["tag_name"]
        .as_str()
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| crate::t!("版本信息中没有 tag_name"))?;
    let assets = value["assets"]
        .as_array()
        .map(|assets| {
            assets
                .iter()
                .filter_map(|asset| {
                    Some((
                        asset["name"].as_str()?.to_owned(),
                        asset["browser_download_url"].as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Release {
        tag: tag.to_owned(),
        version: parse_version(tag),
        assets,
    })
}

/// The `X.Y.Z` a release tag names, with or without a leading `v`; anything else is
/// not a version.
pub(crate) fn parse_version(tag: &str) -> Option<Version> {
    let mut parts = tag.strip_prefix('v').unwrap_or(tag).split('.');
    let number = |part: &str| {
        (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    };
    let version = (
        number(parts.next()?)?,
        number(parts.next()?)?,
        number(parts.next()?)?,
    );
    parts.next().is_none().then_some(version)
}

/// Whether `a` is a greater version than `b`.
pub(crate) fn newer(a: Version, b: Version) -> bool {
    a > b
}

/// The release asset for the platform this build runs on.
pub(crate) fn asset_name() -> Result<&'static str> {
    let env = if cfg!(target_env = "musl") { "musl" } else { "gnu" };
    asset_name_for(std::env::consts::OS, std::env::consts::ARCH, env)
}

/// The release asset for `os`/`arch`/`env`. Linux splits by libc: a pure-static
/// musl build updates itself from the musl archive and never from a glibc one,
/// which would not run where it was installed. `env` is ignored elsewhere.
pub(crate) fn asset_name_for(os: &str, arch: &str, env: &str) -> Result<&'static str> {
    match (os, arch, env) {
        ("linux", "x86_64", "musl") => Ok("lyon-linux-x86_64-musl.tar.gz"),
        ("linux", "aarch64", "musl") => Ok("lyon-linux-arm64-musl.tar.gz"),
        ("linux", "x86_64", _) => Ok("lyon-linux-x86_64.tar.gz"),
        ("linux", "aarch64", _) => Ok("lyon-linux-arm64.tar.gz"),
        ("macos", "aarch64", _) => Ok("lyon-macos-arm64.tar.gz"),
        ("macos", "x86_64", _) => Ok("lyon-macos-x86_64.tar.gz"),
        ("windows", "x86_64", _) => Ok("lyon-windows-x86_64.zip"),
        (os, arch, _) => Err(crate::i18n::render(
            "当前平台不支持自动更新：{os}/{arch}",
            &[],
            &[("os", &os), ("arch", &arch)],
        )
        .into()),
    }
}

/// Whether `sums`, a `SHA256SUMS` file, lists `asset` with the SHA-256 of `archive`.
/// A missing line is as much an error as a mismatch.
pub(crate) fn verify(sums: &[u8], asset: &str, archive: &[u8]) -> Result<()> {
    let digest = format!("{:x}", Sha256::digest(archive));
    let sums = std::str::from_utf8(sums).map_err(|_| crate::t!("SHA256SUMS 格式无效"))?;
    let mut matched: Option<&str> = None;
    for line in sums.lines() {
        let Some((hash, name)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if name.trim_start_matches([' ', '*']) == asset {
            if matched.is_some() {
                return Err(crate::t!("SHA256SUMS 中存在重复的 {asset} 校验和", asset = asset).into());
            }
            matched = Some(hash);
        }
    }
    match matched {
        Some(hash) if hash.eq_ignore_ascii_case(&digest) => Ok(()),
        Some(_) => Err(crate::t!("校验和不匹配，已放弃更新并删除下载文件（SHA256SUMS）").into()),
        None => Err(crate::t!("SHA256SUMS 中没有 {asset} 的校验和", asset = asset).into()),
    }
}

/// The one executable in the release archive `asset`; an archive holding any other
/// number of regular files, or an entry whose name could lead out of it, is refused.
pub(crate) fn extract(archive: &[u8], asset: &str) -> Result<Vec<u8>> {
    if asset.ends_with(".tar.gz") {
        untar(archive)
    } else if asset.ends_with(".zip") {
        unzip(archive)
    } else {
        Err(crate::t!("不支持的安装包格式").into())
    }
}

fn single_file() -> &'static str {
    crate::t!("安装包必须恰好包含一个文件")
}

fn broken_archive() -> &'static str {
    crate::t!("安装包损坏或格式错误")
}

fn unsafe_name() -> &'static str {
    crate::t!("安装包包含不安全的路径名")
}

/// Whether an archive entry name is a plain relative path, which is all the one file of
/// a release archive needs: no parent or root component, no drive letter and no
/// backslash, so nothing in the archive could point out of it.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains(['\\', ':'])
        && !name.split('/').any(|part| part == "..")
}

/// Reads one archive entry to its end, at most [`BINARY_LIMIT`] bytes.
fn bounded(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(BINARY_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| broken_archive())?;
    if bytes.len() > BINARY_LIMIT {
        return Err(crate::t!("安装包中的文件过大").into());
    }
    Ok(bytes)
}

fn untar(archive: &[u8]) -> Result<Vec<u8>> {
    let mut tar = tar::Archive::new(GzDecoder::new(archive));
    let mut found = None;
    for entry in tar.entries().map_err(|_| broken_archive())? {
        let mut entry = entry.map_err(|_| broken_archive())?;
        let name = entry.path().map_err(|_| broken_archive())?;
        if !name.to_str().is_some_and(plain) {
            return Err(unsafe_name().into());
        }
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() || found.is_some() {
            return Err(single_file().into());
        }
        found = Some(bounded(&mut entry)?);
    }
    found.ok_or_else(|| single_file().into())
}

fn unzip(archive: &[u8]) -> Result<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(Cursor::new(archive)).map_err(|_| broken_archive())?;
    let mut found = None;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|_| broken_archive())?;
        if !plain(entry.name()) {
            return Err(unsafe_name().into());
        }
        if entry.is_dir() {
            continue;
        }
        // A Unix symbolic link is an entry carrying the link's mode.
        let link = entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000);
        if link || found.is_some() {
            return Err(single_file().into());
        }
        found = Some(bounded(&mut entry)?);
    }
    found.ok_or_else(|| single_file().into())
}

/// Replaces `exe` with `bytes` in one rename: the new file is written next to the
/// executable first, so the executable is never half old and half new. Windows cannot
/// replace a running executable, so there the old one is first moved aside as
/// `<exe>.old`, which [`cleanup`] removes at the next start.
pub(crate) fn replace(exe: &Path, bytes: &[u8]) -> Result<()> {
    let dir = exe
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (temporary, mut file) = Temporary::create(dir)?;
    #[cfg(windows)]
    let mut temporary = temporary;
    let written = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
        file.sync_all()
    })();
    drop(file);
    written.map_err(|error| crate::t!("无法写入新的程序文件：{error}", error = error))?;
    #[cfg(unix)]
    temporary
        .rename(exe)
        .map_err(|error| crate::t!("无法替换程序文件：{error}", error = error))?;
    #[cfg(windows)]
    {
        let old = unique_previous(exe);
        let new_path = temporary.0.clone().ok_or_else(|| "missing temporary update file")?;
        replace_files(
            exe,
            &old,
            &new_path,
            |from, to| retry_rename(|| fs::rename(from, to)),
            crate::platform::move_no_replace,
        )
        .map_err(|failure| failure.message())?;
        temporary.0 = None;
        if let Err(error) = mark_pending_cleanup_path(exe, &old) {
            return Err(format!(
                "程序已更新，但记录待清理备份失败：{error}；旧程序备份保留在 {}",
                old.display()
            )
            .into());
        }
    }
    Ok(())
}

/// Failure of a replace attempt, retaining the backup path when restoration did not
/// complete so the caller can report both errors and never schedule that copy for deletion.
#[cfg(any(windows, test))]
#[derive(Debug)]
struct ReplaceFailure {
    install: std::io::Error,
    rollback: Option<std::io::Error>,
    backup: PathBuf,
}

#[cfg(any(windows, test))]
impl ReplaceFailure {
    fn message(&self) -> String {
        if let Some(rollback) = &self.rollback {
            format!(
                "无法替换程序文件：{}；回滚旧程序也失败：{}；恢复副本保留在 {}",
                self.install,
                rollback,
                self.backup.display()
            )
        } else {
            format!("无法替换程序文件：{}", self.install)
        }
    }
}

/// Moves `exe` to its backup, installs `new_path` over `exe`, and restores via a
/// non-overwriting move on failure. Restoration therefore can never overwrite a file
/// another process created at `exe` meanwhile; that failure keeps the backup intact.
#[cfg(any(windows, test))]
fn replace_files<N, R>(
    exe: &Path,
    old: &Path,
    new_path: &Path,
    mut replace: N,
    mut no_replace: R,
) -> std::result::Result<(), ReplaceFailure>
where
    N: FnMut(&Path, &Path) -> std::io::Result<()>,
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    if let Err(install) = replace(exe, old) {
        return Err(ReplaceFailure {
            install,
            rollback: None,
            backup: old.to_path_buf(),
        });
    }
    if let Err(install) = replace(new_path, exe) {
        return match no_replace(old, exe) {
            Ok(()) => Err(ReplaceFailure {
                install,
                rollback: None,
                backup: old.to_path_buf(),
            }),
            Err(rollback) => Err(ReplaceFailure {
                install,
                rollback: Some(rollback),
                backup: old.to_path_buf(),
            }),
        };
    }
    Ok(())
}

/// `<exe>.lyon-update-old`: legacy fixed backup name (kept for compatibility with tests & cleanup).
#[cfg(any(windows, test))]
fn previous(exe: &Path) -> PathBuf {
    let mut old = OsString::from(exe.as_os_str());
    old.push(".lyon-update-old");
    PathBuf::from(old)
}

/// Unique backup name per update attempt on Windows so a still-locked previous `.lyon-update-old`
/// from another open window never causes `ERROR_ACCESS_DENIED` (os error 5).
#[cfg(windows)]
fn unique_previous(exe: &Path) -> PathBuf {
    let ms = UNIX_EPOCH
        .elapsed()
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut stamp = ms;
    loop {
        let mut old = OsString::from(exe.as_os_str());
        old.push(format!(".lyon-update-old-{}-{stamp}", std::process::id()));
        let path = PathBuf::from(old);
        if !path.exists() {
            return path;
        }
        stamp = stamp.saturating_add(1);
    }
}

/// Whether a failed rename is worth retrying: another process briefly holding the file
/// (typically an antivirus scanner on Windows) reports a permission error, or
/// `ERROR_SHARING_VIOLATION` (32) / `ERROR_LOCK_VIOLATION` (33), which the standard
/// library does not map to `PermissionDenied`.
fn retry_rename<F>(rename: F) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
{
    crate::platform::retry_transient(rename)
}

fn rename_temp_with_retry(mut temporary: Temporary, target: &Path) -> std::io::Result<()> {
    let Some(path) = temporary.0.clone() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing temporary update file",
        ));
    };
    retry_rename(|| fs::rename(&path, target))?;
    temporary.0 = None;
    Ok(())
}
/// Marker written next to `exe` after a Windows self-update so startup cleanup only removes
/// backups created by Lyon's updater and never a user's own `.old` file.
#[cfg(any(windows, test))]
fn cleanup_marker(exe: &Path) -> PathBuf {
    let mut marker = OsString::from(exe.as_os_str());
    marker.push(".lyon-update-pending");
    PathBuf::from(marker)
}

#[cfg(any(windows, test))]
fn mark_pending_cleanup(exe: &Path) -> std::io::Result<()> {
    let old = previous(exe);
    mark_pending_cleanup_path(exe, &old)
}

#[cfg(any(windows, test))]
fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "marker has no parent")
    })?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "marker name"))?;
    let temp = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        crate::platform::serial()
    ));
    atomic_write_named(path, bytes, &temp)
}

#[cfg(any(windows, test))]
fn atomic_write_named(path: &Path, bytes: &[u8], temp: &Path) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    // The cleanup guard is armed only after exclusive creation succeeds, so an existing
    // file at the temporary name is never deleted by a failed attempt.
    let mut file = options.open(temp)?;
    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(any(windows, test))]
fn marker_lock(exe: &Path) -> std::io::Result<crate::platform::LockGuard> {
    let parent = exe
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        std::env::current_dir()?.join(parent)
    };
    let opened = crate::platform::Dir::open_absolute(&directory).map_err(io_error)?;
    opened.lock().map_err(io_error)
}

#[cfg(any(windows, test))]
fn io_error(error: Box<dyn std::error::Error + Send + Sync>) -> std::io::Error {
    match error.downcast::<std::io::Error>() {
        Ok(error) => *error,
        Err(error) => std::io::Error::other(error.to_string()),
    }
}

#[cfg(any(windows, test))]
fn mark_pending_cleanup_path(exe: &Path, old: &Path) -> std::io::Result<()> {
    mark_pending_cleanup_path_with(exe, old, || {})
}

#[cfg(any(windows, test))]
fn mark_pending_cleanup_path_with<B>(
    exe: &Path,
    old: &Path,
    between: B,
) -> std::io::Result<()>
where
    B: FnOnce(),
{
    let _guard = marker_lock(exe)?;
    let name = old
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "backup name"))?;
    let marker = cleanup_marker(exe);
    let mut lines: Vec<String> = match fs::read_to_string(&marker) {
        Ok(text) => text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    between();
    if !lines.iter().any(|line| line == name) {
        lines.push(name.to_owned());
    }
    atomic_write(&marker, lines.join("\n").as_bytes())
}

/// Exactly the updater's legacy fixed backup or `<exe>.lyon-update-old-<pid>-<stamp>`.
#[cfg(any(windows, test))]
fn is_update_backup_name(exe_name: &str, name: &str) -> bool {
    let prefix = format!("{exe_name}.lyon-update-old");
    if name == prefix {
        return true;
    }
    let Some(rest) = name.strip_prefix(&format!("{prefix}-")) else {
        return false;
    };
    let Some((pid, stamp)) = rest.split_once('-') else {
        return false;
    };
    !pid.is_empty()
        && !stamp.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && stamp.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(any(windows, test))]
fn cleanup_pending(exe: &Path) {
    if let Err(error) = cleanup_pending_with(exe, |path| fs::remove_file(path)) {
        eprintln!("警告：清理更新备份失败（{}）：{error}", exe.display());
    }
}

#[cfg(any(windows, test))]
fn cleanup_pending_with<R>(exe: &Path, mut remove: R) -> std::io::Result<()>
where
    R: FnMut(&Path) -> std::io::Result<()>,
{
    let _guard = marker_lock(exe)?;
    let marker = cleanup_marker(exe);
    let meta = match fs::symlink_metadata(&marker) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !meta.file_type().is_file() {
        return Ok(());
    }
    let Some(dir) = exe.parent() else {
        return Ok(());
    };
    let Some(exe_name) = exe.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    let recorded = fs::read_to_string(&marker)?;
    let mut remaining = Vec::new();
    for name in recorded.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !is_update_backup_name(exe_name, name)
            || name.contains('/')
            || name.contains('\\')
        {
            continue;
        }
        let candidate = dir.join(name);
        match fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_file() => {
                if remove(&candidate).is_err() {
                    remaining.push(name.to_owned());
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => remaining.push(name.to_owned()),
        }
    }
    if remaining.is_empty() {
        match fs::remove_file(&marker) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    } else {
        atomic_write(&marker, remaining.join("\n").as_bytes())
    }
}

/// A file created next to the executable that exists only as long as this value does,
/// whichever way the update ends.
struct Temporary(Option<PathBuf>);

impl Temporary {
    /// A new file below `dir`, created exclusively so nothing planted there is written
    /// through, readable by its owner only where modes exist.
    fn create(dir: &Path) -> Result<(Self, File)> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let path = dir.join(format!(".lyon-update-{}-{stamp}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options
            .open(&path)
            .map_err(|error| crate::t!("无法在程序目录创建临时文件：{error}", error = error))?;
        Ok((Self(Some(path)), file))
    }

    /// The file's contents.
    fn read(&self) -> Result<Vec<u8>> {
        fs::read(self.0.as_deref().unwrap())
            .map_err(|error| crate::t!("无法读取临时文件：{error}", error = error).into())
    }

    /// Renames the file over `to`; it is no longer temporary afterwards.
    fn rename(mut self, to: &Path) -> std::io::Result<()> {
        let result = fs::rename(self.0.as_deref().unwrap(), to);
        if result.is_ok() {
            self.0 = None;
        }
        result
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// Where `lyon install` puts the executable: `LYON_INSTALL_DIR`, else the per-user
/// bin directory the install scripts use.
pub fn default_install_dir() -> PathBuf {
    std::env::var_os("LYON_INSTALL_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .unwrap_or_default();
            PathBuf::from(home).join(".local").join("bin")
    })
}

/// Whether `lyon install` should also fetch the built-in voice bundle: `--skip-voice`
/// or `LYON_SKIP_VOICE=1` opts out; the pinned runtime and model are SHA-256 verified
/// by `voice::install_builtin_voice` before anything is unpacked.
fn voice_requested(skip_voice: bool, skip_voice_env: Option<&OsStr>) -> bool {
    !(skip_voice || skip_voice_env.is_some_and(|v| v == "1"))
}

/// Copies the running executable into `dir` (created when missing) as `lyon`
/// (`lyon.exe` on Windows) and reports the result. A byte-identical file already in
/// place is left alone so the command is safe to repeat.
///
/// `lyon install [--dir DIR] [--skip-voice]`: copies the executable, then (unless
/// skipped) installs the offline `sensevoice-small` model + `sherpa-onnx` v2.0.4
/// runtime. Voice is an add-on: a failure is reported, the CLI install still counts.
pub fn install_with_voice(dir: &Path, skip_voice: bool) -> Result<String> {
    install_with(dir, skip_voice, std::env::var_os("LYON_SKIP_VOICE").as_deref(), voice_installer)
}

/// Runs the voice installer from synchronous code that may or may not sit inside
/// a Tokio runtime. Blocking on a future from inside any entered runtime
/// (`block_in_place` on a current-thread handle, a nested `Runtime::block_on`)
/// panics, so when a runtime is entered the installer runs on a private OS
/// thread with its own runtime; otherwise on a private runtime right here.
fn voice_installer() -> Result<Option<(PathBuf, PathBuf, PathBuf)>> {
    crate::voice::cleanup_legacy_voice_assets_all();
    let _ = crate::voice::VoiceConfig::load();
    run_voice_installer(crate::voice::install_builtin_voice)
}

/// `voice_installer` with the (async) installer injected, so each runtime flavour
/// is testable without a network.
/// Runs the voice installer from synchronous code that may or may not sit inside
/// a Tokio runtime. Entered from a runtime (`lyon install` from a current-thread
/// or multi-thread handle), `block_in_place`/`Runtime::block_on` would panic
/// ("cannot start a runtime from within a runtime"); so in that case the
/// installer runs on a private OS thread with its own runtime, which is valid
/// from every flavour. No runtime at all: a private runtime right here.
#[allow(clippy::type_complexity)]
fn run_voice_installer(
    install: fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<(PathBuf, PathBuf, PathBuf)>>> + Send>>,
) -> Result<Option<(PathBuf, PathBuf, PathBuf)>> {
    let on_private_thread = move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| std::io::Error::other(crate::t!("无法启动下载运行时：{error}", error)))?
            .block_on(install())
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::Builder::new()
            .name("lyon-voice-install".into())
            .spawn(on_private_thread)
            .map_err(|error| std::io::Error::other(crate::t!("无法启动下载运行时：{error}", error)))?
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other(crate::t!("无法启动下载运行时：installer thread panicked")).into()));
    }
    on_private_thread()
}
/// `install_with_voice` with the voice installer and the opt-out setting injected, so
/// the add-on semantics are testable without a network and without touching the
/// process environment: every voice outcome (installed, unsupported host, or any
/// error) is folded into one report line and the CLI install still succeeds once the
/// executable is in place. `skip_voice_env` is the value of `LYON_SKIP_VOICE` as the
/// caller observed it.
fn install_with<F>(dir: &Path, skip_voice: bool, skip_voice_env: Option<&OsStr>, run_voice: F) -> Result<String>
where
    F: FnOnce() -> Result<Option<(PathBuf, PathBuf, PathBuf)>>,
{
    #[allow(clippy::question_mark)]
    let report = match copy_executable(dir) {
        Ok(report) => report,
        Err(error) => return Err(error),
    };
    if !voice_requested(skip_voice, skip_voice_env) {
        return Ok(format!("{report}\n{}", crate::t!("已跳过离线语音模型（--skip-voice）")));
    }
    let voice_line = match run_voice() {
        Ok(Some(_)) => crate::t!("已安装离线语音模型（sensevoice-small int8 + sherpa-onnx v2.0.4）").to_owned(),
        Ok(None) => crate::t!("本平台暂无预编译语音运行时，稍后可在 /voice 中安装").to_owned(),
        Err(error) => crate::t!(
            "离线语音模型未安装（{error}），稍后可在 /voice 中重试",
            error = error
        ),
    };
    Ok(format!("{report}\n{voice_line}"))
}

fn copy_executable(dir: &Path) -> Result<String> {
    let src = std::env::current_exe().map_err(|_| crate::t!("无法确定程序路径"))?;
    let mut dst = dir.to_path_buf();
    if dst.file_name().is_none_or(|n| n.is_empty()) {
        dst.pop();
    }
    fs::create_dir_all(&dst)
        .map_err(|error| crate::t!("无法创建安装目录：{error}", error = error))?;
    let name = if cfg!(windows) { "lyon.exe" } else { "lyon" };
    let exe = dst.join(name);
    let same = match (src.canonicalize(), exe.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        let bytes = fs::read(&src).map_err(|error| crate::t!("无法读取临时文件：{error}", error = error))?;
        let (temporary, mut file) = Temporary::create(&dst)?;
        file.write_all(&bytes)
            .map_err(|error| crate::t!("无法写入新的程序文件：{error}", error = error))?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(
                temporary.0.as_deref().unwrap(),
                fs::Permissions::from_mode(0o755),
            );
        }
        rename_temp_with_retry(temporary, &exe).map_err(|error| {
            crate::t!("无法替换程序文件：{error}", error = error)
        })?;
    }
    let path_hint = if cfg!(windows) && !windows_path_contains(&dst) {
        format!("{}\n", crate::t!("请将以下目录加入 PATH：{dir}", dir = dst.display()))
    } else {
        String::new()
    };
    Ok(format!(
        "{}\n{}",
        crate::t!("已安装到 {path}", path = exe.display()),
        path_hint
    ))
}

/// Whether the user-level `Path` already lists `dir` (Windows only).
#[cfg(windows)]
fn windows_path_contains(dir: &Path) -> bool {
    let Some(path) = std::env::var_os("Path").or_else(|| std::env::var_os("PATH")) else {
        return false;
    };
    path.to_string_lossy()
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .any(|p| Path::new(p) == dir || p.trim_end_matches('\\').eq_ignore_ascii_case(&dir.to_string_lossy()))
}

#[cfg(not(windows))]
fn windows_path_contains(_dir: &Path) -> bool {
    true
}
#[cfg(test)]
#[path = "update/tests/mod.rs"]
mod tests;
