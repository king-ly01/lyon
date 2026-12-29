#[allow(unused_imports)]
use super::*;

/// Moves `from` onto `to`. When something already stands at `to`, the two names
/// are exchanged in one step with `renameat2(RENAME_EXCHANGE)`, so the target is
/// never missing and never holds a half-published tree; the old tree then stands
/// at `from` and is deleted. Without the exchange there is no way to publish
/// atomically over an existing target, so the publication fails with the target
/// untouched rather than moving it aside.
pub(crate) async fn replace_directory(from: &Path, to: &Path) -> std::io::Result<()> {
    if !destination_present(to)? {
        return rename_retry(from, to).await;
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd"))]
    {
        exchange_paths(from, to)?;
        // `from` now holds the old tree; its removal is not what makes the
        // publication visible, so a failure here is only reported.
        remove_path(from).or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(error) }
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd")))]
    {
        let _ = from;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cannot atomically replace an existing target on this platform",
        ))
    }
}

/// Swaps the two names in one step with `renameat2(RENAME_EXCHANGE)`.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd"))]
pub(crate) fn exchange_paths(a: &Path, b: &Path) -> std::io::Result<()> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        a,
        rustix::fs::CWD,
        b,
        rustix::fs::RenameFlags::EXCHANGE,
    )
    .map_err(std::io::Error::from)
}

/// Fetches, unpacks and installs one source's archive into a staging directory
/// beside the install directory, keeping the payload only when the plan
/// recognises it and it is moved into place.
pub(crate) async fn try_source(
    plan: &Plan,
    source: &Source,
    fetcher: &dyn Fetcher,
    limits: Limits,
) -> Attempt<PathBuf> {
    let staging = Staging::create(&plan.root, "staging")
        .map_err(|e| format!("无法创建临时目录（{}）：{e}", plan.root.display()))?;
    let archive = staging.path().join("download.tar.bz2");
    fetcher.fetch(source, &plan.archive, &archive).await?;
    if let Some(pinned) = &plan.sha256 {
        let actual = file_sha256(&archive)?;
        if !actual.eq_ignore_ascii_case(pinned) {
            return Err(format!(
                "SHA-256 校验失败：期望 {pinned}，实际 {actual}（已拒绝安装，来源可能被篡改或损坏）"
            ));
        }
    }
    let unpacked = staging.path().join("unpacked");
    let cancel = Arc::new(AtomicBool::new(false));
    let guard = CancelOnDrop::new(cancel.clone());
    let worker_staging = staging;
    let worker_archive = archive;
    let worker_unpacked = unpacked.clone();
    let worker_cancel = cancel.clone();
    let (_staging, unpacked, result) = tokio::task::spawn_blocking(move || {
        let result = std::fs::create_dir(&worker_unpacked)
            .map_err(|e| format!("无法创建临时目录：{e}"))
            .and_then(|_| unpack(&worker_archive, &worker_unpacked, limits, &worker_cancel));
        (worker_staging, worker_unpacked, result)
    })
    .await
    .map_err(|e| format!("解压任务异常：{e}"))?;
    result?;
    check_unpack_cancel(&cancel)?;
    let found = plan
        .payload
        .recognize(&unpacked)
        .ok_or_else(|| format!("包里没有完整的 {}（文件缺失或为空）", plan.payload.noun()))?;
    check_unpack_cancel(&cancel)?;
    let name = plan
        .payload
        .install_as(&found)
        .filter(|name| !name.is_empty())
        .ok_or("包里的目录没有名字")?;
    let target = plan.root.join(&name);
    check_unpack_cancel(&cancel)?;
    guard.disarm();
    replace_directory(&found, &target)
        .await
        .map_err(|e| format!("无法安装到 {}：{e}", target.display()))?;
    Ok(target)
}

/// Installs `plan`'s archive from the first source that delivers it. Whatever a
/// source gets wrong, it is left for the next one and nothing of it stays:
/// each attempt unpacks into a staging directory beside the install directory,
/// and only a recognised payload is moved into place. The error names every
/// source and why it failed.
pub(crate) async fn install(plan: &Plan, fetcher: &dyn Fetcher, limits: Limits) -> Result<PathBuf> {
    // A missing fallback root below the temp dir must never appear as a fresh
    // 0755 directory that `voice_data_dir_checked` then rejects (nor stay readable
    // while the payload is unpacked): when the plan installs below the data root,
    // the root is validated first and created 0700 up front, before `create_dir_all`
    // lays out anything below it.
    if let Ok(data_root) = voice_data_dir_checked()
        && is_temp_fallback_dir(&data_root)
        && plan.root.starts_with(&data_root)
    {
        private_dir(&data_root)?;
    }
    std::fs::create_dir_all(&plan.root)?;
    let mut attempts = Vec::new();
    for source in &plan.sources {
        match try_source(plan, source, fetcher, limits).await {
            Ok(target) => return Ok(target),
            Err(reason) => attempts.push((source.label(), reason)),
        }
    }
    Err(all_failed(plan, &attempts).into())
}

/// What the user reads when every source failed: each source in turn, and why.
pub(crate) fn all_failed(plan: &Plan, attempts: &[(String, String)]) -> String {
    let mut text = format!(
        "下载{}失败（{}），已依次尝试 {} 个来源：",
        plan.payload.noun(),
        plan.archive,
        attempts.len()
    );
    for (index, (label, reason)) in attempts.iter().enumerate() {
        text.push_str(&format!("\n  {}. {}：{}", index + 1, label, reason));
    }
    text.push_str("\n检查网络或代理后重试，或设置 LYON_VOICE_MIRROR 指向可信镜像（按 <地址>/<包名> 提供文件）。");
    text
}

/// Downloads and installs the native `sherpa-onnx` runtime + requested compact offline model
/// into `~/.local/share/lyon/voice/` (shared between Rust Lyon and Go Lyon Business).
/// Sources are tried in the user's regional order; see [`sources`].
/// Summary of legacy voice assets removed by [`cleanup_legacy_voice_assets_in`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyCleanupReport {
    pub removed_models: usize,
    pub removed_runtimes: usize,
    pub pruned_logs: usize,
    pub skipped_symlinks: usize,
}

pub(crate) fn is_own_active_staging(name: &str) -> bool {
    let prefix = format!(".lyon-voice-staging-{}-", std::process::id());
    name.starts_with(&prefix)
}

pub(crate) fn is_kept_model_entry(name: &str) -> bool {
    name == BUILTIN_MODEL_ID
        || NATIVE_MODELS.iter().any(|spec| spec.extracted_dir == name)
}

pub(crate) fn is_kept_runtime_entry(name: &str) -> bool {
    name.contains(SHERPA_RELEASE_TAG) || name == "bin" || name == "lib"
}

pub(crate) fn cleanup_legacy_models_dir(models_dir: &Path, report: &mut LegacyCleanupReport) {
    let Ok(dir_meta) = std::fs::symlink_metadata(models_dir) else {
        return;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        if dir_meta.file_type().is_symlink() {
            report.skipped_symlinks += 1;
        }
        return;
    }
    let Ok(entries) = std::fs::read_dir(models_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_kept_model_entry(name) || is_own_active_staging(name) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            report.skipped_symlinks += 1;
            continue;
        }
        let removed = if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if removed.is_ok() {
            report.removed_models += 1;
        }
    }
}

/// Removes obsolete models (anything other than SenseVoice-Small), obsolete
/// runtimes (anything without `v2.0.4`, keeping direct `bin`/`lib` layouts),
/// stale download/staging leftovers from other processes, and prunes daemon logs
/// down to the 5 newest files. Never follows symlinks.
pub fn cleanup_legacy_voice_assets_in(voice_root: &Path) -> LegacyCleanupReport {
    let mut report = LegacyCleanupReport::default();
    let Ok(root_meta) = std::fs::symlink_metadata(voice_root) else {
        return report;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        if root_meta.file_type().is_symlink() {
            report.skipped_symlinks += 1;
        }
        return report;
    }

    cleanup_legacy_models_dir(&voice_root.join("models"), &mut report);

    let runtime_dir = voice_root.join("runtime");
    if let Ok(rt_meta) = std::fs::symlink_metadata(&runtime_dir) {
        if rt_meta.file_type().is_symlink() {
            report.skipped_symlinks += 1;
        } else if rt_meta.is_dir()
            && let Ok(entries) = std::fs::read_dir(&runtime_dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if is_kept_runtime_entry(name) || is_own_active_staging(name) {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    report.skipped_symlinks += 1;
                    continue;
                }
                let removed = if meta.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                if removed.is_ok() {
                    report.removed_runtimes += 1;
                }
            }
        }
    }

    let daemon_dir = voice_root.join("daemon");
    if let Ok(d_meta) = std::fs::symlink_metadata(&daemon_dir) {
        if d_meta.file_type().is_symlink() {
            report.skipped_symlinks += 1;
        } else if d_meta.is_dir()
            && let Ok(entries) = std::fs::read_dir(&daemon_dir)
        {
            let mut logs: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.starts_with("lyon-voice-daemon-") || !name.ends_with(".log") {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    report.skipped_symlinks += 1;
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                logs.push((mtime, name.to_owned(), path));
            }
            // Keep the 5 newest daemon logs; delete the rest.
            logs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            for (_, _, stale) in logs.into_iter().skip(5) {
                if std::fs::remove_file(stale).is_ok() {
                    report.pruned_logs += 1;
                }
            }
        }
    }

    report
}

pub(crate) fn legacy_extra_voice_model_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(cache) = std::env::var("XDG_CACHE_HOME")
        && !cache.trim().is_empty()
    {
        dirs.push(PathBuf::from(cache.trim()).join("lyon").join("voice").join("models"));
    } else if let Some(home) = home_dir() {
        dirs.push(PathBuf::from(&home).join(".cache").join("lyon").join("voice").join("models"));
    }
    if let Ok(cfg) = std::env::var("XDG_CONFIG_HOME")
        && !cfg.trim().is_empty()
    {
        dirs.push(PathBuf::from(cfg.trim()).join("lyon").join("voice").join("models"));
    } else if let Some(home) = home_dir() {
        dirs.push(PathBuf::from(&home).join(".config").join("lyon").join("voice").join("models"));
    }
    dirs
}

/// Cleans legacy voice models/runtimes/logs in `voice_data_dir_checked()` as well
/// as any obsolete `<cache_dir>/lyon/voice/models` and `<config_dir>/lyon/voice/models`.
pub fn cleanup_legacy_voice_assets_all() -> LegacyCleanupReport {
    let Ok(root) = voice_data_dir_checked() else {
        return LegacyCleanupReport::default();
    };
    let mut report = cleanup_legacy_voice_assets_in(&root);
    let primary_models = root.join("models");
    if !is_temp_fallback_dir(&root) {
        for extra in legacy_extra_voice_model_dirs() {
            if extra != primary_models {
                cleanup_legacy_models_dir(&extra, &mut report);
            }
        }
    }
    report
}

/// Runs [`cleanup_legacy_voice_assets_all`] at most once per process.
#[cfg_attr(test, allow(dead_code))]
pub fn cleanup_legacy_voice_assets_once() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let _ = ONCE.get_or_init(|| {
        let _ = cleanup_legacy_voice_assets_all();
    });
}

pub(crate) fn download_client() -> Result<reqwest::Client> {
    Ok(crate::platform::with_system_proxy(
        reqwest::Client::builder()
            .connect_timeout(CONNECT)
            .user_agent("Lyon-Voice/0.38.4"),
    )
    .build()?)
}

pub(crate) fn transcription_client(active_model: Option<&Model>) -> Result<reqwest::Client> {
    let builder = reqwest::Client::builder().timeout(Duration::from_secs(30));
    let builder = match active_model {
        Some(model) => model.configure_client(builder),
        None => crate::platform::with_system_proxy(builder),
    };
    Ok(builder.build()?)
}

pub async fn ensure_native_model_installed(model_id: &str) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let spec = find_native_spec(model_id).ok_or_else(|| {
        format!(
            "未知原生语音模型：{model_id}（Lyon 内置模型只有 sensevoice-small）"
        )
    })?;
    let client = download_client()?;
    let network = Network {
        client: &client,
        limits: LIMITS,
    };
    let settings = settings();
    let region = region();
    // A pre-created fallback root another user controls is refused before any
    // executable or model below it is run or written.
    let root = voice_data_dir_checked()?;
    let _ = cleanup_legacy_voice_assets_in(&root);

    let (bin, lib) = if let Some(pair) = sherpa_bin_path() {
        pair
    } else {
        let (archive, _dir) = runtime_archive_for_host().ok_or(
            "当前系统架构暂未提供预编译 sherpa-onnx 运行时；musl 静态构建请改用 glibc 构建，或手动放置 sherpa-onnx-v2.0.4 运行时到 Lyon 语音数据目录。",
        )?;
        let plan = Plan::runtime(
            archive,
            &settings,
            region,
            &root.join("runtime"),
        );
        install(&plan, &network, LIMITS).await?;
        sherpa_bin_path()
            .ok_or("已解压运行时但未找到完整的 sherpa-onnx-offline（可执行文件或共享库缺失）")?
    };

    let model_dir = if let Some(d) = native_model_dir(spec.id) {
        d
    } else {
        let plan = Plan::model(spec, &settings, region, &root.join("models"));
        install(&plan, &network, LIMITS).await?;
        native_model_dir(spec.id)
            .ok_or_else(|| format!("已解压模型包但未找到完整的 {} 模型文件", spec.id))?
    };

    Ok((bin, lib, model_dir))
}

/// Hex SHA-256 of the file at `path`, read in a streaming fashion.
pub(crate) fn file_sha256(path: &Path) -> Attempt<String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("无法读取下载的文件：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("无法读取下载的文件：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// What `lyon install` and the shell/PowerShell installers need in place before
/// `/voice` can run: the pinned runtime for this host and the one built-in model.
/// Everything already on disk is kept; a download is verified against the pinned
/// SHA-256 before it is unpacked. `Ok(None)` means this host has no runtime build.
#[allow(clippy::type_complexity)]
pub fn install_builtin_voice() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<(PathBuf, PathBuf, PathBuf)>>> + Send>> {
    Box::pin(async move {
        if runtime_archive_for_host().is_none() {
            return Ok(None);
        }
        ensure_native_model_installed(BUILTIN_MODEL_ID).await.map(Some)
    })
}

/// Parses `sherpa-onnx-offline` stdout, extracting clean text and optional detected language tag.
pub fn parse_sherpa_output(stdout: &str, stderr: &str) -> Option<(String, String)> {
    // sherpa-onnx-offline prints a JSON object per file (with `"text"` and `"lang"`) to stderr or stdout.
    for stream in [stdout, stderr] {
        for line in stream.lines().rev() {
            let trimmed = line.trim();
            if trimmed.starts_with('{')
                && trimmed.ends_with('}')
                && let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && let Some(raw_text) = val["text"].as_str()
            {
                let lang = val["lang"]
                    .as_str()
                    .unwrap_or_default()
                    .trim_matches(|c| matches!(c, '<' | '|' | '>'))
                    .to_owned();
                let cleaned = strip_sensevoice_tags(raw_text);
                if !cleaned.is_empty() {
                    return Some((cleaned, lang));
                }
            }
        }
    }
    None
}

pub fn strip_sensevoice_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<|") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start..].find("|>") {
            rest = &rest[start + end + 2..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A private scratch file for a microphone recording handed to the native engine,
/// removed when dropped on every exit path, including a cancelled future. Created
/// exclusively (never through a planted symlink or an old file) and owner-only
/// (0600) at creation, independent of the umask.
pub(crate) struct TempRecording {
    pub(crate) path: std::path::PathBuf,
    pub(crate) file: Option<std::fs::File>,
    pub(crate) deleted: bool,
}

impl TempRecording {
    pub(crate) fn create(dir: &Path) -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        for _ in 0..64 {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos());
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(
                ".lyon-recording-{}-{stamp}-{unique}.wav",
                std::process::id()
            ));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        deleted: false,
                    })
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free recording scratch name",
        ))
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        self.file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("recording already closed"))?
            .write_all(bytes)
    }

    pub(crate) fn close(&mut self) -> std::io::Result<()> {
        use std::io::Write;
        if let Some(mut file) = self.file.take() {
            file.flush()?;
            drop(file);
        }
        Ok(())
    }

    /// Closes the writer, then removes the scratch file with bounded retries for
    /// transient Windows sharing violations. Returns the last error instead of
    /// silently ignoring a failed cleanup.
    pub(crate) fn delete(&mut self) -> std::io::Result<()> {
        if self.deleted {
            return Ok(());
        }
        let result = self.close().and_then(|()| remove_recording_file(&self.path));
        self.deleted = true;
        result
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRecording {
    fn drop(&mut self) {
        if let Err(error) = self.delete() {
            eprintln!(
                "warning: failed to remove temporary recording {}: {error}",
                self.path.display()
            );
        }
    }
}

pub(crate) fn remove_recording_file(path: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..40 {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(32)
                    || error.kind() == std::io::ErrorKind::Interrupted =>
            {
                last = Some(error);
                if attempt + 1 < 40 {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("recording removal failed")))
}

pub(crate) fn native_recording_candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(root) = voice_data_dir_checked() {
        dirs.push(root);
    }
    let temp = std::env::temp_dir();
    if !dirs.contains(&temp) {
        dirs.push(temp);
    }
    dirs
}

/// Writes `audio_bytes` into a private recording inside the first usable
/// candidate directory. A read-only or unusable preferred root falls through to
/// the next candidate; every failed candidate's scratch file is removed by its
/// guard before moving on.
pub(crate) fn create_private_recording(
    audio_bytes: &[u8],
    candidate_dirs: &[PathBuf],
) -> Result<TempRecording> {
    let mut last_error: Option<String> = None;
    for candidate in candidate_dirs {
        let dir = match sherpa_launch::resolve_native_path(candidate) {
            Ok(dir) => dir,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        if let Err(error) = std::fs::create_dir_all(&dir) {
            last_error = Some(format!(
                "无法创建录音临时文件：无法准备目录 {}：{error}",
                dir.display()
            ));
            continue;
        }
        if !dir.is_dir() {
            last_error = Some(format!(
                "无法创建录音临时文件：{} 不是目录",
                dir.display()
            ));
            continue;
        }
        let mut guard = match TempRecording::create(&dir) {
            Ok(guard) => guard,
            Err(error) => {
                last_error = Some(format!("无法创建录音临时文件：{error}"));
                continue;
            }
        };
        if let Err(error) = guard.write(audio_bytes) {
            last_error = Some(format!("无法写入录音临时文件：{error}"));
            continue;
        }
        if let Err(error) = guard.close() {
            last_error = Some(format!("无法写入录音临时文件：{error}"));
            continue;
        }
        return Ok(guard);
    }
    Err(last_error
        .unwrap_or_else(|| "无法创建录音临时文件：无可用的临时目录".into())
        .into())
}

#[cfg(any(windows, test))]
pub(crate) fn create_recording_with_plan_in(
    audio_bytes: &[u8],
    model_files: &[PathBuf],
    candidate_dirs: &[PathBuf],
) -> std::result::Result<(TempRecording, sherpa_launch::SherpaLaunchPlan), String> {
    if model_files.is_empty() {
        return Err("原生语音模型缺少文件路径".into());
    }
    let mut last_error: Option<String> = None;
    for candidate in candidate_dirs {
        let dir = match sherpa_launch::resolve_native_path(candidate) {
            Ok(dir) => dir,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        if let Err(error) = std::fs::create_dir_all(&dir) {
            last_error = Some(format!(
                "无法创建录音临时文件：无法准备目录 {}：{error}",
                dir.display()
            ));
            continue;
        }
        if !dir.is_dir() {
            last_error = Some(format!(
                "无法创建录音临时文件：{} 不是目录",
                dir.display()
            ));
            continue;
        }
        let mut guard = match TempRecording::create(&dir) {
            Ok(guard) => guard,
            Err(error) => {
                last_error = Some(format!("无法创建录音临时文件：{error}"));
                continue;
            }
        };
        if let Err(error) = guard.write(audio_bytes) {
            last_error = Some(format!("无法写入录音临时文件：{error}"));
            continue;
        }
        if let Err(error) = guard.close() {
            last_error = Some(format!("无法写入录音临时文件：{error}"));
            continue;
        }
        let wav_path = match sherpa_launch::resolve_native_path(guard.path()) {
            Ok(path) => path,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        let mut targets: Vec<&Path> = model_files.iter().map(PathBuf::as_path).collect();
        targets.push(&wav_path);
        match sherpa_launch::plan_sherpa_launch(&targets, &[]) {
            Ok(plan) => return Ok((guard, plan)),
            Err(error) => {
                last_error = Some(error);
                drop(guard);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "无法创建录音临时文件：无可用的临时目录".into()))
}

pub(crate) struct NativeDecoderGuard {
    pub(crate) child: Option<tokio::process::Child>,
    pub(crate) recording: Option<TempRecording>,
}

impl Drop for NativeDecoderGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Err(error) = child.start_kill() {
                eprintln!("warning: failed to kill native decoder child: {error}");
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Ok(None) => {
                        eprintln!("warning: native decoder child did not exit after kill");
                        break;
                    }
                    Err(error) => {
                        eprintln!("warning: native decoder child wait failed: {error}");
                        break;
                    }
                }
            }
        }
        if let Some(mut recording) = self.recording.take()
            && let Err(error) = recording.delete() {
                eprintln!(
                    "warning: failed to remove temporary recording {}: {error}",
                    recording.path().display()
                );
            }
    }
}

pub(crate) async fn run_native_decoder(
    mut cmd: tokio::process::Command,
    recording: TempRecording,
) -> std::result::Result<std::process::Output, String> {
    use tokio::io::AsyncReadExt;
    cmd.kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|error| format!("启动原生离线语音引擎失败：{error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "原生离线语音引擎缺少 stdout 管道".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "原生离线语音引擎缺少 stderr 管道".to_string())?;
    let mut guard = NativeDecoderGuard {
        child: Some(child),
        recording: Some(recording),
    };
    let result = async {
        let child = guard
            .child
            .as_mut()
            .ok_or_else(|| "native decoder child missing".to_string())?;
        let mut stdout = stdout;
        let mut stderr = stderr;
        let (status, stdout, stderr) = tokio::try_join!(
            async { child.wait().await.map_err(|e| format!("等待原生离线语音引擎失败：{e}")) },
            async {
                let mut bytes = Vec::new();
                stdout
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(|e| format!("读取原生离线语音输出失败：{e}"))?;
                Ok::<_, String>(bytes)
            },
            async {
                let mut bytes = Vec::new();
                stderr
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(|e| format!("读取原生离线语音输出失败：{e}"))?;
                Ok::<_, String>(bytes)
            }
        )?;
        Ok::<_, String>(std::process::Output {
            status,
            stdout,
            stderr,
        })
    }
    .await;
    match result {
        Ok(output) => {
            guard.child = None;
            let mut recording = guard
                .recording
                .take()
                .ok_or_else(|| "recording guard missing".to_string())?;
            recording
                .delete()
                .map_err(|error| format!("删除录音临时文件失败：{error}"))?;
            Ok(output)
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn try_sherpa_native_stt(
    cfg: &VoiceConfig,
    audio_bytes: &[u8],
    language: Option<&str>,
) -> Result<(String, String, String)> {
    let model_id = preferred_native_model_id(cfg);
    let spec = find_native_spec(model_id).ok_or("未知原生语音模型")?;
    let (bin, lib) = sherpa_bin_path()
        .ok_or("本地原生语音模型未安装：缺少 sherpa-onnx 运行时（请显式运行 /voice setup）")?;
    let bin = sherpa_launch::resolve_native_path(&bin)?;
    let lib = sherpa_launch::resolve_native_path(&lib)?;
    let model_dir = native_model_dir(model_id)
        .ok_or_else(|| format!("本地原生语音模型 {model_id} 未安装（请显式运行 /voice setup）"))?;
    let model_dir = sherpa_launch::resolve_native_path(&model_dir)?;

    let sense_files = if spec.kind == "sensevoice" {
        Some((
            sense_voice_model_file(&model_dir).ok_or("未找到 SenseVoice 模型文件")?,
            sense_voice_tokens_file(&model_dir).ok_or("未找到 SenseVoice tokens.txt")?,
        ))
    } else {
        None
    };
    let whisper_files = if spec.kind == "sensevoice" {
        None
    } else {
        Some(
            whisper_model_files(&model_dir)
                .ok_or("未找到 Whisper encoder.onnx / decoder.onnx / tokens.txt")?,
        )
    };
    let mut model_targets: Vec<PathBuf> = Vec::new();
    if let Some((model_file, tokens_file)) = &sense_files {
        model_targets.push(model_file.clone());
        model_targets.push(tokens_file.clone());
    }
    if let Some((encoder, decoder, tokens)) = &whisper_files {
        model_targets.push(encoder.clone());
        model_targets.push(decoder.clone());
        model_targets.push(tokens.clone());
    }
    let candidate_dirs = native_recording_candidate_dirs();

    // The recording is private microphone audio: it goes to a fresh file created
    // exclusively (a planted symlink or an old recording is never written through)
    // with owner-only permissions fixed at creation, not left to the umask, in the
    // per-user voice directory when it is trusted and in the system temp dir
    // otherwise (macOS sandbox and containers without a writable home). The guard
    // removes the file on every exit path, including a cancelled future. On Windows
    // the launch plan keeps only ASCII relative model/tokens/WAV arguments in the
    // child while the Unicode working directory stays native.
    #[cfg(windows)]
    let (recording, plan) =
        create_recording_with_plan_in(audio_bytes, &model_targets, &candidate_dirs)?;
    #[cfg(not(windows))]
    let recording = create_private_recording(audio_bytes, &candidate_dirs)?;

    // A decoder that never exits must not hold the caller's finalization open
    // for good: dropping the future (cancellation, a timeout in the caller) kills
    // the child instead of leaving it running without a reader.
    let mut cmd = tokio::process::Command::new(&bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.as_std_mut().creation_flags(CREATE_NO_WINDOW);
        cmd.current_dir(&plan.cwd);
    }
    if lib.is_dir() {
        #[cfg(target_os = "linux")]
        {
            let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            let joined = if existing.is_empty() {
                lib.display().to_string()
            } else {
                format!("{}:{existing}", lib.display())
            };
            cmd.env("LD_LIBRARY_PATH", joined);
        }
        #[cfg(target_os = "macos")]
        {
            let existing = std::env::var("DYLD_LIBRARY_PATH").unwrap_or_default();
            let joined = if existing.is_empty() {
                lib.display().to_string()
            } else {
                format!("{}:{existing}", lib.display())
            };
            cmd.env("DYLD_LIBRARY_PATH", joined);
        }
        #[cfg(windows)]
        {
            let existing = std::env::var_os("PATH").unwrap_or_default();
            let mut joined = lib.as_os_str().to_os_string();
            if !existing.is_empty() {
                joined.push(";");
                joined.push(existing);
            }
            cmd.env("PATH", joined);
        }
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2)
        .to_string();
    cmd.arg(format!("--num-threads={threads}"));

    #[cfg(windows)]
    let (path_args, wav_arg) = {
        if plan.relative.len() != model_targets.len() + 1 {
            return Err(format!(
                "原生语音引擎启动计划参数数量不匹配：期望 {}，实际 {}",
                model_targets.len() + 1,
                plan.relative.len()
            )
            .into());
        }
        (
            plan.relative[..model_targets.len()].to_vec(),
            std::ffi::OsString::from(plan.relative[model_targets.len()].as_str()),
        )
    };
    #[cfg(not(windows))]
    let (path_args, wav_arg) = {
        let args: Vec<String> = model_targets
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        (args, recording.path().as_os_str().to_os_string())
    };

    if sense_files.is_some() {
        let sv_lang = match normalize_language(&cfg.language).as_str() {
            "zh" | "zh-TW" => "zh",
            "en" => "en",
            "ja" => "ja",
            "ko" => "ko",
            "yue" => "yue",
            _ => "auto",
        };
        cmd.arg(format!("--sense-voice-model={}", path_args[0]))
            .arg(format!("--tokens={}", path_args[1]))
            .arg(format!("--sense-voice-language={sv_lang}"))
            .arg("--sense-voice-use-itn=true");
    } else {
        cmd.arg(format!("--whisper-encoder={}", path_args[0]))
            .arg(format!("--whisper-decoder={}", path_args[1]))
            .arg(format!("--tokens={}", path_args[2]));
        if let Some(l) = language {
            cmd.arg(format!("--whisper-language={l}"));
        }
        if cfg.translate_to.trim().eq_ignore_ascii_case("en") {
            cmd.arg("--whisper-task=translate");
        }
    }
    cmd.arg(wav_arg);

    let o = run_native_decoder(cmd, recording).await?;
    let stdout = String::from_utf8_lossy(&o.stdout);
    let stderr = String::from_utf8_lossy(&o.stderr);
    if let Some((text, lang)) = parse_sherpa_output(&stdout, &stderr) {
        return Ok((text, lang, format!("native:{model_id}")));
    }
    let snippet: String = stderr.lines().rev().take(3).collect::<Vec<_>>().join(" | ");
    Err(format!("原生离线语音模型识别失败（{model_id}）：{snippet}").into())
}

pub(crate) async fn try_local_stt(
    cfg: &VoiceConfig,
    audio_bytes: &[u8],
    language: Option<&str>,
) -> Result<(String, String, String)> {
    let local_engine = cfg.local_engine.trim().to_ascii_lowercase();
    let model_id = preferred_native_model_id(cfg);
    let native_ready = sherpa_bin_path().is_some() && native_model_dir(model_id).is_some();
    let native_mode = matches!(local_engine.as_str(), "auto" | "native" | "sherpa-onnx");
    let native_explicit = local_engine == "native" || local_engine == "sherpa-onnx";
    // 1. Ready native built-in compact model: prefer warm resident WS daemon
    //    (~100-350ms, 0ms model reload!) and fall back transparently to one-shot
    //    `sherpa-onnx-offline` subprocess if unavailable. Never install here: if
    //    assets vanish after the readiness check, recording stays download-free.
    if native_mode && native_ready {
        let warm = crate::voice_daemon::sherpa_ws_server_path().is_some() && native_model_dir(model_id).is_some();
        if (warm || model_id.starts_with("whisper-"))
            && let Some((pcm, rate)) = crate::voice_daemon::extract_pcm16_wav(audio_bytes)
        {
            if model_id.starts_with("whisper-") && pcm.len() > (rate as usize).saturating_mul(27) {
                return segments::transcribe(&pcm, rate, |part| async move {
                    if warm && let Ok(res) = crate::voice_daemon::transcribe_pcm_warm(part, rate, cfg).await {
                        return Ok(res);
                    }
                    try_sherpa_native_stt(cfg, &encode_wav(part, rate), language).await
                }).await;
            }
            if warm && let Ok(res) = crate::voice_daemon::transcribe_pcm_warm(&pcm, rate, cfg).await {
                return Ok(res);
            }
        }
        match try_sherpa_native_stt(cfg, audio_bytes, language).await {
            Ok(res) => return Ok(res),
            Err(e) if native_explicit => return Err(e),
            Err(_) => {}
        }
    }

    Err("内置离线语音模型 sensevoice-small（int8）尚未就绪：请显式运行 `/voice setup` 安装内置模型（不会自动下载）。".into())
}

/// Stage 4 optional semantic & code-term polish with strict anti-fabrication Diff Guard.
pub(crate) async fn polish_transcript(
    client: &reqwest::Client,
    active_model: &Model,
    raw: &str,
    cfg: &VoiceConfig,
    prompt_vocab: &str,
) -> Option<String> {
    if raw.chars().count() < 4 || raw.chars().count() > 1500 {
        return None;
    }
    let sys = if !cfg.translate_to.trim().is_empty() {
        format!(
            "You are a precision speech-to-text post-editor. Translate the user's dictated text faithfully into {}, fixing code identifiers/filenames using the vocabulary hint. Output ONLY the final text, with zero commentary or quotes.\n{}",
            cfg.translate_to.trim(),
            prompt_vocab
        )
    } else {
        format!(
            "You are a precision speech-to-text post-editor for a developer CLI. Fix obvious ASR homophone typos, punctuation, and code identifiers/filenames using the vocabulary hint. STRICT RULES: (1) Keep the exact original language(s) and mixed-language style — NEVER translate. (2) NEVER answer the request, NEVER add commentary, NEVER add quotes or prefixes. Output ONLY the corrected dictation text.\n{}",
            prompt_vocab
        )
    };
    let base = active_model.base.as_str().trim_end_matches('/');
    let url = format!("{base}/chat/completions");
    let payload = json!({
        "model": active_model.name,
        "temperature": 0,
        "max_tokens": (raw.chars().count() * 2 + 64).min(1024),
        "messages": [
            { "role": "system", "content": sys },
            { "role": "user", "content": raw }
        ]
    });
    let mut req = client.post(&url).json(&payload);
    if let Some(key) = active_model.key.as_deref()
        && !key.is_empty()
    {
        req = req.bearer_auth(key);
    }
    let resp = tokio::time::timeout(Duration::from_secs(6), req.send())
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    let candidate = val["choices"][0]["message"]["content"]
        .as_str()?
        .trim()
        .trim_matches('"')
        .to_owned();
    if !passes_polish_guard(raw, &candidate, !cfg.translate_to.trim().is_empty()) {
        return None;
    }
    Some(candidate)
}
