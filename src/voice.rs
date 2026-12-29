//! Lyon Voice: cross-platform zero-dependency audio capture, DSP/VAD conditioning,
//! workspace vocabulary priming, 99+ language multilingual STT routing, hallucination
//! filtering, and optional two-pass code-term semantic polish.

use crate::{Result, model::Model, platform};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

mod segments;
#[cfg_attr(not(test), allow(unused_imports))]
pub use segments::{PAUSE_COMMIT_MS, PREVIEW_INTERVAL_MS};

pub const SAMPLE_RATE: u32 = 16_000;

/// Shared by the settings command and both PCM capture backends.
pub(crate) fn clamp_vad_ms(ms: u32) -> u32 { ms.clamp(600, 15_000) }
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const MAX_AUDIO_BYTES: usize = 20 * 1024 * 1024;

pub const VOICE_MODELS_TAG: &str = "voice-models-v1";
pub const VOICE_GITHUB_REPO: &str = "king-ly01/lyon";
pub const VOICE_GITEE_REPO: &str = "https://gitee.com/lin_yang1234/lyon.git";

#[derive(Clone, Copy, Debug)]
pub struct NativeModelSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub size_mb: u32,
    pub archive_name: &'static str,
    pub extracted_dir: &'static str,
    pub kind: &'static str, // "sensevoice" | "whisper"
    /// Pinned SHA-256 of the published archive; installers refuse anything else.
    pub sha256: &'static str,
}

/// The one built-in model Lyon ships with. There is no second model to pick.
pub const BUILTIN_MODEL_ID: &str = "sensevoice-small";
pub const NATIVE_MODELS: &[NativeModelSpec] = &[
    NativeModelSpec {
        id: BUILTIN_MODEL_ID,
        label: "SenseVoice-Small-INT8（内置离线模型 · 中/英/日/韩/粤 + 中英混说 + 70ms 极速）",
        size_mb: 156,
        archive_name: "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2",
        extracted_dir: "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17",
        kind: "sensevoice",
        sha256: SENSEVOICE_SHA256,
    },
];

/// SHA-256 of `sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2`
/// as published under github.com/k2-fsa/sherpa-onnx/releases/tag/asr-models
/// (pinned by the installers; the same constant is inlined in install.sh / install.ps1).
pub const SENSEVOICE_SHA256: &str =
    "7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e";

/// SHA-256 digests of the pinned `sherpa-onnx-v2.0.4` runtime archives per host,
/// as published by github.com/k2-fsa/sherpa-onnx/releases/tag/v2.0.4 (the release
/// API exposes each asset's `digest`; the same digests are inlined in install.sh /
/// install.ps1 and are re-checked by `voice_v3_runtime_digests_match_release`).
#[cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), allow(dead_code))]
pub const SHERPA_RUNTIME_SHA256_LINUX_X64: &str =
    "cfcec5d93bf52bd3d4653fe766a6cf6018ca2986563a4245617b9353c1eb1327";
#[cfg_attr(not(all(target_os = "linux", target_arch = "aarch64")), allow(dead_code))]
pub const SHERPA_RUNTIME_SHA256_LINUX_AARCH64: &str =
    "e17a7c8a8871863f7d6ea5521d33b1ac9700dbf5ee131772834fbe17a1eced4e";
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const SHERPA_RUNTIME_SHA256_MACOS_UNIVERSAL2: &str =
    "45b7e718e7cc33421b1f19351578b8fbe74badc7672e58eb1f61314254c93a0d";
#[cfg_attr(not(all(target_os = "windows", target_arch = "x86_64")), allow(dead_code))]
pub const SHERPA_RUNTIME_SHA256_WINDOWS_X64: &str =
    "ea2b0073475b8d410564e7ba42d56cfa5b64d2c023316335ca8515070ce2f9de";

/// SHA-256 of the runtime archive for the host this binary runs on.
pub fn runtime_sha256_for_host() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        SHERPA_RUNTIME_SHA256_LINUX_X64
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        SHERPA_RUNTIME_SHA256_LINUX_AARCH64
    }
    #[cfg(target_os = "macos")]
    {
        SHERPA_RUNTIME_SHA256_MACOS_UNIVERSAL2
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        SHERPA_RUNTIME_SHA256_WINDOWS_X64
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        target_os = "macos",
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    {
        ""
    }
}

pub fn find_native_spec(id: &str) -> Option<&'static NativeModelSpec> {
    NATIVE_MODELS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(id.trim()))
}

pub fn voice_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("LYON_VOICE_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir.trim());
    }
    voice_data_dir_default()
}

/// Whether `dir` is the predictable per-user fallback below the temp dir (no
/// `LYON_VOICE_DIR` override and no home configuration), the only data root
/// another local user could try to pre-create.
fn is_temp_fallback_dir(dir: &Path) -> bool {
    let set = |name: &str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
    let configured = set("LYON_VOICE_DIR") || set("XDG_DATA_HOME") || home_dir().is_some() || (cfg!(windows) && set("LOCALAPPDATA"));
    !configured && temp_parent_of(dir).is_some()
}

/// The user's home directory, or `None` when no home is configured. An empty
/// `HOME`/`USERPROFILE` is "no home", exactly like `install.sh`'s `-n "${HOME:-}"`
/// test: a blank value must not turn into a working-directory-relative voice root
/// (`.local/share/lyon/voice` below the cwd) that skips the ownership checks the
/// per-user temp fallback goes through.
fn home_dir() -> Option<std::ffi::OsString> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.to_string_lossy().trim().is_empty())
}

/// The data root for runtime/model discovery and installation, refusing an
/// untrusted fallback before anything below it is looked up or written: a
/// pre-existing `/tmp/lyon-voice-<user>` must be a real directory (not a link)
/// owned by us, exactly 0700, with a temp dir that passes `fallback_parent_safe`.
/// A missing fallback root is fine for lookups (nothing is found) and is created
/// privately by `private_dir` on installation; explicit `LYON_VOICE_DIR` and
/// home-based roots are the user's own configuration and are not re-validated.
pub(crate) fn voice_data_dir_checked() -> Result<PathBuf> {
    let dir = voice_data_dir();
    if !is_temp_fallback_dir(&dir) {
        return Ok(dir);
    }
    fallback_parent_safe(&std::env::temp_dir())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) => {
                let uid = unsafe { libc::getuid() };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!("{} 不是当前用户的真实目录，拒绝使用", dir.display()).into());
                }
                if meta.uid() != uid {
                    return Err(format!("{} 不属于当前用户，拒绝使用", dir.display()).into());
                }
                let mode = meta.permissions().mode() & 0o7777;
                if mode & 0o077 != 0 {
                    return Err(format!("{} 允许其他用户访问 (mode {mode:o})，拒绝使用", dir.display()).into());
                }
                if mode != 0o700 {
                    return Err(format!("{} 权限不是 0700 (mode {mode:o})，拒绝使用", dir.display()).into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} 不可用：{e}", dir.display()).into()),
        }
    }
    Ok(dir)
}

/// The platform default data dir (no `LYON_VOICE_DIR` override).
fn voice_data_dir_default() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("lyon").join("voice");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("lyon").join("voice");
    }
    if let Some(home) = home_dir() {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("lyon")
            .join("voice");
    }
    // No home configuration at all (stripped service accounts, `env -i`): a shared,
    // predictable `/tmp/lyon-voice` would let another local user pre-create or read
    // the model/runtime/log tree. Use a per-user directory below the temp dir that
    // `private_dir` only accepts when it is owned by us, not a link and 0700, and
    // only when the temp dir itself passes `fallback_parent_safe`.
    let user = std::env::var_os("USER")
        .or_else(|| std::env::var_os("USERNAME"))
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            #[cfg(unix)]
            { unsafe { libc::getuid() }.to_string() }
            #[cfg(not(unix))]
            { "user".to_owned() }
        });
    let safe: String = user.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    std::env::temp_dir().join(format!("lyon-voice-{safe}"))
}

/// A directory that holds a per-user fallback data dir (anything directly below
/// the temp dir) is only accepted when it is a real directory owned by us or
/// root, and not writable by group/other unless it carries the sticky bit (the
/// classic root-owned 1777 `/tmp`, where the sticky bit stops other users from
/// renaming or replacing our child), so nobody can swap or pre-create the fallback
/// tree. Fails closed on any doubt.
pub(crate) fn fallback_parent_safe(parent: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(parent).map_err(|e| format!("{} 不可用：{e}", parent.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} 不是目录，拒绝作为临时目录", parent.display()).into());
        }
        let uid = unsafe { libc::getuid() };
        let mode = meta.permissions().mode();
        let sticky = mode & 0o1000 != 0;
        // Ubuntu User Private Groups: a 0775 dir whose group is the owner's own
        // private group grants nothing to anyone else, so the group write bit is
        // ignored. World-write, or group-write by any other group (a shared one,
        // or the owner's primary group when other accounts are members too),
        // still needs sticky.
        let group_write_harmless = meta.uid() == uid && gid_is_exclusively_ours(meta.gid());
        let writable_by_others = mode & 0o002 != 0 || (mode & 0o020 != 0 && !group_write_harmless);
        if meta.uid() != uid && meta.uid() != 0 {
            return Err(format!("{} 不属于当前用户或 root，拒绝使用", parent.display()).into());
        }
        if writable_by_others && !sticky {
            return Err(format!("{} 允许其他用户写入且无粘滞位保护，拒绝使用 (mode {:o})", parent.display(), mode & 0o7777).into());
        }
    }
    #[cfg(not(unix))]
    let _ = parent;
    Ok(())
}

/// The temp dir itself when `dir` is equal to or nested anywhere below it, else
/// `None`. Every level below the temp dir (the fallback voice dir and its
/// `daemon/` child alike) re-validates the temp root, so nesting cannot bypass
/// `fallback_parent_safe`.
pub(crate) fn temp_parent_of(dir: &Path) -> Option<PathBuf> {
    let temp = std::env::temp_dir();
    (dir != temp && dir.starts_with(&temp)).then_some(temp)
}

/// Whether `gid` is a group only the calling user belongs to: it is one of the
/// user's own groups (primary or supplementary) and no other account holds it as
/// its primary group or lists it among `/etc/group`'s members. Only then does a
/// group-write bit on a directory owned by us grant nothing to anyone else; a
/// shared group (`users`, `staff`, a project group) keeps needing the sticky bit.
/// Unknown groups and unreadable databases fail closed (`false`).
#[cfg(unix)]
fn gid_is_exclusively_ours(gid: u32) -> bool {
    let uid = unsafe { libc::getuid() };
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if count < 0 {
        return false;
    }
    let mut mine: Vec<libc::gid_t> = vec![unsafe { libc::getgid() }; count as usize + 1];
    let got = unsafe { libc::getgroups(count, mine.as_mut_ptr().add(1)) };
    if got < 0 {
        return false;
    }
    mine.truncate(got as usize + 1);
    if !mine.contains(&gid) {
        return false;
    }
    // The group is shared when another account's primary gid is this group, or
    // `/etc/group` lists any member other than ourselves. Unreadable or absent
    // databases and unknown groups fail closed.
    let (Some(passwd), Some(group)) = (
        std::fs::read_to_string("/etc/passwd").ok(),
        std::fs::read_to_string("/etc/group").ok(),
    ) else {
        return false;
    };
    group_exclusive_to(uid, gid, &passwd, &group)
}

/// The database part of `gid_is_exclusively_ours`: `gid` is exclusive when the
/// group exists in the group database, no other account's primary gid is `gid`,
/// our account name is known from the passwd file, and the group's member list
/// holds nobody but us. A gid with no `/etc/group` entry is unknown, not
/// exclusive: nothing says who else may be granted it, so it fails closed.
#[cfg(unix)]
fn group_exclusive_to(uid: u32, gid: u32, passwd: &str, group: &str) -> bool {
    fn field(line: &str, index: usize) -> Option<&str> {
        line.split(':').nth(index).map(str::trim)
    }
    fn num(line: &str, index: usize) -> Option<u32> {
        field(line, index).and_then(|s| s.parse().ok())
    }
    let Some(entry) = group.lines().find(|line| num(line, 2) == Some(gid) && !field(line, 0).is_some_and(str::is_empty)) else {
        return false;
    };
    let other_primary = passwd.lines().any(|line| {
        matches!((num(line, 2), num(line, 3)), (Some(u), Some(g)) if g == gid && u != uid)
    });
    if other_primary {
        return false;
    }
    // Our own account name comes from the passwd database (uid → name), so the
    // decision does not depend on `$USER`, which a stripped environment lacks.
    let Some(me) = passwd
        .lines()
        .find(|line| num(line, 2) == Some(uid))
        .and_then(|line| field(line, 0))
    else {
        return false;
    };
    // Duplicate entries for one gid are contradictory data: fail closed rather
    // than trust whichever line happens to be read first.
    let mut entries = group.lines().filter(|line| num(line, 2) == Some(gid));
    entries.next();
    if entries.next().is_some() {
        return false;
    }
    !field(entry, 3).is_some_and(|members| members.split(',').filter(|m| !m.is_empty()).any(|m| m != me))
}

/// Ensures `dir` exists as a real directory owned by the current user with mode
/// 0700 (unix), following no symlink on the final component. `Err` when the path
/// is a link, owned by someone else, not a directory, or its mode cannot be made
/// private; callers must then refuse to store anything there.
pub(crate) fn private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
        let missing = match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!("{} 是符号链接，拒绝使用", dir.display()).into());
                }
                !meta.is_dir()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => return Err(e.into()),
        };
        if missing {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .or_else(|e| if e.kind() == std::io::ErrorKind::AlreadyExists { Ok(()) } else { Err(e) })?;
        }
        // Check and tighten through a descriptor opened with O_NOFOLLOW so a
        // swapped-in link between the check and the chmod is not followed.
        let fd = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)?;
        let meta = fd.metadata()?;
        if meta.uid() != unsafe { libc::getuid() } {
            return Err(format!("{} 不属于当前用户", dir.display()).into());
        }
        if let Some(temp) = temp_parent_of(dir) {
            fallback_parent_safe(&temp)?;
        }
        if meta.permissions().mode() & 0o7777 != 0o700 {
            fd.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).map_err(Into::into)
    }
}

/// Curated multilingual presets shown in `/voice lang` (plus any valid ISO-639-1 code).
pub const VOICE_LANGUAGES: &[(&str, &str)] = &[
    (
        "auto",
        "自动检测 · 支持中英等多国语言混说 (Auto-detect / Multilingual)",
    ),
    ("zh", "中文 · 普通话 (Chinese Simplified)"),
    ("zh-TW", "中文 · 繁體 (Chinese Traditional)"),
    ("yue", "粤语 (Cantonese)"),
    ("en", "English (英语)"),
    ("ja", "日本語 (Japanese)"),
    ("ko", "한국어 (Korean)"),
    ("fr", "Français (法语)"),
    ("de", "Deutsch (德语)"),
    ("es", "Español (西班牙语)"),
    ("ru", "Русский (俄语)"),
    ("pt", "Português (葡萄牙语)"),
    ("it", "Italiano (意大利语)"),
    ("ar", "العربية (阿拉伯语)"),
    ("hi", "हिन्दी (印地语)"),
    ("th", "ไทย (泰语)"),
    ("vi", "Tiếng Việt (越南语)"),
    ("id", "Bahasa Indonesia (印尼语)"),
];

/// Current `voice.json` schema version. Configs loaded with a lower version
/// (including legacy files with no `schema_version` field, which deserialize as `0`)
/// receive one-time v3 defaults (`streaming_subtitles = true`, `polish = false`):
/// the legacy default-on polish is never treated as informed consent, while
/// explicit toggles made after upgrading to v3 are preserved.
pub const VOICE_SCHEMA_VERSION: u32 = 3;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VoiceConfig {
    /// Stored config schema version (defaults to `0` when absent in legacy JSON so
    /// one-time v3 migration runs; `VoiceConfig::default()` starts at `VOICE_SCHEMA_VERSION`).
    #[serde(default)]
    pub schema_version: u32,
    /// Selected voice source: "" (unset -> prompt user to pick local vs external on first /voice),
    /// "local" (native compact offline model), or "external" (a model connected via `/connect`).
    pub source: String,
    /// Legacy/override backend routing: "auto" | "local" | "external" | "multimodal"
    pub backend: String,
    /// Spec of a `/connect` profile/model chosen for external voice (e.g. "openai/gpt-4o-transcribe" or "my-groq").
    /// Credentials are resolved dynamically from `/connect` profiles.json — never duplicated here.
    pub external_profile: String,
    /// Optional explicit URL override (only via env `LYON_VOICE_URL` or tests).
    pub base_url: String,
    /// Optional explicit key override (only via env `LYON_VOICE_KEY` or tests).
    pub api_key: String,
    /// Preferred STT model id when calling an external profile.
    pub model: String,
    /// "auto" for multilingual auto-detect & code-switching, or ISO-639-1/BCP-47 tag (zh/en/ja/ko/...).
    pub language: String,
    /// Empty = preserve original spoken language; non-empty ISO code = transcribe & translate to target.
    pub translate_to: String,
    /// Automatically finish recording after trailing silence once speech is detected.
    pub vad_auto_stop: bool,
    /// Silence duration (ms) before VAD triggers auto-stop.
    pub vad_silence_ms: u32,
    /// Maximum single utterance duration (seconds).
    pub max_duration_secs: u32,
    /// Optional stage-4 fast LLM semantic & code-term polish (with strict anti-fabrication guard).
    pub polish: bool,
    /// Endpoint identity the user explicitly confirmed for transcript polish/translation.
    #[serde(default)]
    pub consent_endpoint: String,
    /// Model name bound to the confirmed endpoint.
    #[serde(default)]
    pub consent_model: String,
    /// False (default) = insert into prompt box for review; True = send immediately after recognition.
    pub autosend: bool,
    /// Local engine selector: "auto" | "native" | "sherpa-onnx". Legacy values
    /// "whisper-cli" and "http" are tolerated in saved configs but never route
    /// anywhere: microphone audio only ever reaches the bundled native runtime.
    pub local_engine: String,
    /// Legacy ggml model path; ignored (kept so older configs still parse).
    pub local_model_path: String,
    /// Legacy local HTTP STT URL; ignored — no audio is ever sent to it.
    pub local_http_url: String,
    /// Preferred native compact offline model id (`sensevoice-small` | `whisper-base` | `whisper-turbo`).
    pub native_model: String,
    /// Continuous hands-free voice conversation mode (`/voice live`).
    pub live_mode: bool,
    /// Speak concise 1-2 sentence summaries of replies using OS native TTS (off by default).
    pub speak_replies: bool,
    /// Enable `<10ms` local colloquial voice/desktop reflex routing (scroll/zoom/notes/windows/barge-in).
    pub reflex_enabled: bool,
    /// Show live simulated-streaming partial subtitles in the HUD while speaking.
    pub streaming_subtitles: bool,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            schema_version: VOICE_SCHEMA_VERSION,
            source: "local".into(),
            backend: "local".into(),
            external_profile: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            model: BUILTIN_MODEL_ID.into(),
            language: "auto".into(),
            translate_to: String::new(),
            vad_auto_stop: true,
            vad_silence_ms: 3200,
            max_duration_secs: 60,
            polish: false,
            consent_endpoint: String::new(),
            consent_model: String::new(),
            autosend: false,
            local_engine: "native".into(),
            local_model_path: String::new(),
            local_http_url: String::new(),
            native_model: BUILTIN_MODEL_ID.into(),
            live_mode: false,
            speak_replies: false,
            reflex_enabled: true,
            streaming_subtitles: true,
        }
    }
}

pub fn config_path() -> Option<PathBuf> {
    crate::profiles::config_path()
        .ok()
        .map(|p| p.with_file_name("voice.json"))
}

pub fn glossary_path() -> Option<PathBuf> {
    crate::profiles::config_path()
        .ok()
        .map(|p| p.with_file_name("voice-glossary.txt"))
}

impl VoiceConfig {
    pub fn load() -> Self {
        #[cfg(not(test))]
        cleanup_legacy_voice_assets_once();
        let stored = config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<VoiceConfig>(&s).ok());
        let mut cfg = stored.clone().unwrap_or_default();
        if cfg.normalize_legacy() {
            let _ = cfg.save();
        }
        if let Ok(v) = std::env::var("LYON_VOICE_BACKEND")
            && !v.trim().is_empty()
        {
            // The built-in model is the only engine; the legacy switch is read so
            // old scripts keep working but can no longer route elsewhere.
            let _ = v;
        }
        if let Ok(v) = std::env::var("LYON_VOICE_URL")
            && !v.trim().is_empty()
        {
            let _ = v;
        }
        if let Ok(v) = std::env::var("LYON_VOICE_KEY")
            && !v.trim().is_empty()
        {
            let _ = v;
        }
        if let Ok(v) = std::env::var("LYON_VOICE_MODEL")
            && !v.trim().is_empty()
        {
            let _ = v;
        }
        if let Ok(v) = std::env::var("LYON_VOICE_LANG")
            && !v.trim().is_empty()
        {
            cfg.language = normalize_language(&v);
        }
        cfg
    }

    /// Brings a stored config in line with the single built-in model: every
    /// `whisper-*` id, an external STT source and any stale endpoint become
    /// `local` + `sensevoice-small`. Returns whether anything changed.
    pub fn normalize_legacy(&mut self) -> bool {
        let mut changed = false;
        if find_native_spec(&self.native_model).is_none_or(|spec| spec.id != BUILTIN_MODEL_ID) {
            self.native_model = BUILTIN_MODEL_ID.to_owned();
            changed = true;
        }
        if self.model != BUILTIN_MODEL_ID {
            self.model = BUILTIN_MODEL_ID.to_owned();
            changed = true;
        }
        if !self.source.eq_ignore_ascii_case("local") {
            self.source = "local".into();
            changed = true;
        }
        if !self.backend.eq_ignore_ascii_case("local") {
            self.backend = "local".into();
            changed = true;
        }
        if !self.external_profile.is_empty() || !self.base_url.is_empty() || !self.api_key.is_empty() {
            self.external_profile.clear();
            self.base_url.clear();
            self.api_key.clear();
            changed = true;
        }
        if !self.local_engine.eq_ignore_ascii_case("native") {
            self.local_engine = "native".into();
            changed = true;
        }
        if !self.local_model_path.trim().is_empty() {
            self.local_model_path.clear();
            changed = true;
        }
        if !self.local_http_url.trim().is_empty() {
            self.local_http_url.clear();
            changed = true;
        }
        if self.schema_version < VOICE_SCHEMA_VERSION {
            self.schema_version = VOICE_SCHEMA_VERSION;
            self.streaming_subtitles = true;
            self.polish = false;
            self.consent_endpoint.clear();
            self.consent_model.clear();
            changed = true;
        }
        changed
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path().ok_or("无法解析 Lyon 配置目录")?;
        // Runtime credentials and endpoint overrides must not become persistent
        // just because a user changes a preference (e.g. the VAD threshold).
        let mut saved = self.clone();
        let runtime = |name: &str, value: &str| !value.is_empty()
            && std::env::var(name).is_ok_and(|s| s.trim() == value);
        let key = runtime("LYON_VOICE_KEY", &self.api_key);
        let url = runtime("LYON_VOICE_URL", &self.base_url);
        if key || url {
            let previous = match std::fs::read(&path) {
                Ok(bytes) => serde_json::from_slice::<Self>(&bytes)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
                Err(e) => return Err(e.into()),
            };
            if key { saved.api_key = previous.api_key; }
            if url { saved.base_url = previous.base_url; }
        }
        let data = serde_json::to_vec_pretty(&saved)?;
        platform::atomic_config(&path, &data)?;
        Ok(())
    }

    /// True ONLY when the user explicitly selected a `/connect` external model for voice
    /// (`source == "external"` + `external_profile`) or set `LYON_VOICE_URL`.
    /// Never silently leaks audio to the active chat LLM endpoint!
    #[allow(dead_code)]
    pub fn external_configured(&self) -> bool {
        false
    }

    pub fn needs_initial_setup(&self) -> bool {
        false
    }

    pub fn resolved_api_key(&self) -> Option<String> {
        let raw = self.api_key.trim();
        if let Some(var) = raw.strip_prefix("env:") {
            return std::env::var(var.trim())
                .ok()
                .filter(|v| !v.trim().is_empty());
        }
        if !raw.is_empty() {
            return Some(raw.to_owned());
        }
        None
    }

    pub fn lang_badge(&self) -> String {
        let lang = normalize_language(&self.language);
        let base = if lang == "auto" {
            "AUTO".to_owned()
        } else {
            lang.to_ascii_uppercase()
        };
        if !self.translate_to.trim().is_empty() {
            format!("{base}→{}", self.translate_to.trim().to_ascii_uppercase())
        } else {
            base
        }
    }
}

/// Whether the external voice route `cfg` names can be used: a valid http(s)
/// custom URL, or an exact saved `/connect` profile (or `profile/model`) that
/// exists as written. A stale or unknown spec is never reinterpreted through
/// the chat default or last profile.
#[cfg(test)]
pub(crate) fn voice_external_route_ready(cfg: &VoiceConfig) -> bool {
    let custom = cfg.base_url.trim();
    if !custom.is_empty() {
        return external_url(custom).is_some();
    }
    cfg.source.eq_ignore_ascii_case("external")
        && resolve_external_profile(cfg.external_profile.trim(), true).is_ok()
}

/// Whether the external voice route `cfg` names is available for a local
/// preflight before capture or selection. It is stricter than
/// [`voice_external_route_ready`], which stays metadata-only for display:
/// credentials are resolved here too. A custom URL with no key is available,
/// while an `env:` key must name a set variable; a saved profile's `key_env` or
/// `key_file` must resolve. Only local files and environment are read — nothing
/// is sent over the network and no key value is logged.
pub(crate) fn voice_external_route_available(cfg: &VoiceConfig) -> bool {
    let custom = cfg.base_url.trim();
    if !custom.is_empty() {
        if external_url(custom).is_none() {
            return false;
        }
        let key = cfg.api_key.trim();
        return !key.starts_with("env:") || cfg.resolved_api_key().is_some();
    }
    cfg.source.eq_ignore_ascii_case("external")
        && resolve_external_profile(cfg.external_profile.trim(), false).is_ok()
}

/// Strictly resolves an external voice route spec to the model that will be
/// used, with its credential, without consulting the chat default or last
/// profile as fallbacks. Production V3 never routes to an external STT model;
/// the terminal contract tests use it to prove a saved route stays unresolved.
#[cfg(test)]
pub(crate) fn voice_resolve_external_route(spec: &str) -> std::result::Result<Model, String> {
    resolve_external_profile(spec, false)
}

/// Whether the configured local speech-to-text route can run capture. Only the
/// bundled native sherpa-onnx runtime counts: the legacy HTTP and whisper-cli
/// routes no longer exist, so a config naming them is simply not ready.
pub(crate) fn voice_local_capture_ready(cfg: &VoiceConfig) -> bool {
    let engine = cfg.local_engine.trim().to_ascii_lowercase();
    let native = || {
        sherpa_bin_path().is_some()
            && native_model_dir(preferred_native_model_id(cfg)).is_some()
    };
    match engine.as_str() {
        "native" | "sherpa-onnx" => native(),
        "auto" => native(),
        _ => false,
    }
}

/// The trimmed custom external base URL when it is an http(s) URL with a host
/// and no whitespace or control characters; `None` otherwise.
fn external_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let url = reqwest::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(raw.trim_end_matches('/').to_owned())
}

/// Resolves an external voice route spec exactly as saved: a `/connect` profile
/// name, or `profile/model` whose profile exists. `metadata_only` checks that
/// the route exists without reading key files; otherwise the resolved model
/// carries its credential for a request. A bare model id, a missing profile or
/// a malformed spec is an error: the chat default and last profile are never
/// consulted to reinterpret the spec.
fn resolve_external_profile(spec: &str, metadata_only: bool) -> std::result::Result<Model, String> {
    let spec = spec.trim();
    // `@profile/model` is the explicit picker qualifier when `profile/model`
    // collides with a literal model id; profile names cannot start with `@`.
    let spec = match spec.strip_prefix('@') {
        Some(rest) if rest.contains('/') => rest,
        _ => spec,
    };
    if spec.is_empty() {
        return Err("未配置 /connect 外部语音模型".to_owned());
    }
    let config = crate::profiles::selection(metadata_only).map_err(|e| e.to_string())?;
    let split = spec
        .split_once('/')
        .filter(|(profile, model)| !profile.trim().is_empty() && !model.trim().is_empty());
    match split {
        Some((profile, model)) => config
            .selected(profile, Some(model.trim()))
            .map_err(|e| e.to_string()),
        None => config.named(spec).map_err(|e| e.to_string()),
    }
}

pub fn normalize_language(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("auto") || t == "自动" {
        return "auto".into();
    }
    let lower = t.to_ascii_lowercase().replace('_', "-");
    match lower.as_str() {
        "cn" | "zh-cn" | "chinese" | "中文" | "普通话" => "zh".into(),
        "tw" | "zh-tw" | "zh-hant" | "繁体" | "繁體" => "zh-TW".into(),
        "hk" | "cantonese" | "粤语" => "yue".into(),
        "english" | "英文" | "英语" => "en".into(),
        "japanese" | "jp" | "日语" | "日本語" => "ja".into(),
        "korean" | "kr" | "韩语" | "한국어" => "ko".into(),
        "french" | "法语" => "fr".into(),
        "german" | "德语" => "de".into(),
        "spanish" | "西班牙语" => "es".into(),
        "russian" | "俄语" => "ru".into(),
        "portuguese" | "葡萄牙语" => "pt".into(),
        "italian" | "意大利语" => "it".into(),
        "arabic" | "阿拉伯语" => "ar".into(),
        "hindi" | "印地语" => "hi".into(),
        "thai" | "泰语" => "th".into(),
        "vietnamese" | "越南语" => "vi".into(),
        "indonesian" | "印尼语" => "id".into(),
        _ => t.to_owned(),
    }
}

/// Validates ISO-639-1 / BCP-47 language codes (`auto`, `zh`, `en`, `zh-TW`, `yue`, etc.).
pub fn is_valid_language_code(code: &str) -> bool {
    let c = code.trim();
    if c.eq_ignore_ascii_case("auto") {
        return true;
    }
    let parts: Vec<&str> = c.split('-').collect();
    if parts.is_empty() || parts.len() > 2 {
        return false;
    }
    (2..=3).contains(&parts[0].len())
        && parts[0].chars().all(|ch| ch.is_ascii_alphabetic())
        && (parts.len() == 1
            || ((2..=4).contains(&parts[1].len())
                && parts[1].chars().all(|ch| ch.is_ascii_alphanumeric())))
}

/// ISO-639-1 code passed to OpenAI `/v1/audio/transcriptions` `language` field
/// (None in `auto` mode so the ASR engine performs native multilingual detection).
pub fn iso639_param(language: &str) -> Option<String> {
    let norm = normalize_language(language);
    if norm == "auto" {
        return None;
    }
    let primary = norm.split('-').next().unwrap_or(&norm).to_ascii_lowercase();
    if primary == "yue" {
        Some("zh".into())
    } else {
        Some(primary)
    }
}

// ============================================================================
// Stage 1: Pure-Rust DSP, VAD, Normalization & WAV Encoding
// ============================================================================

#[derive(Clone, Debug)]
pub struct AudioStats {
    #[allow(dead_code)]
    pub raw_duration_ms: u32,
    pub speech_duration_ms: u32,
    #[allow(dead_code)]
    pub peak_level: f32,
    #[allow(dead_code)]
    pub rms_level: f32,
}

/// First-order high-pass filter (~80 Hz at 16 kHz) removing DC bias and fan/AC rumble.
pub fn highpass_80hz(samples: &mut [i16]) {
    if samples.len() < 2 {
        return;
    }
    // RC = 1 / (2*pi*80) = 0.001989s, dt = 1/16000 = 0.0000625s -> alpha = RC/(RC+dt) ≈ 0.9695
    const ALPHA: f32 = 0.9695;
    let mut prev_x = samples[0] as f32;
    let mut prev_y = 0.0f32;
    samples[0] = 0;
    for s in samples.iter_mut().skip(1) {
        let x = *s as f32;
        let y = ALPHA * (prev_y + x - prev_x);
        prev_x = x;
        prev_y = y;
        *s = y.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}

/// Computes normalized RMS energy in `[0.0, 1.0]` for a PCM16 frame.
pub fn frame_rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let f = s as f64 / 32768.0;
            f * f
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Renders an 8-bar animated VU meter for the bottom-pinned recording HUD.
pub fn vu_meter(level: f32, tick: usize) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let clamped = (level * 4.5).clamp(0.0, 1.0);
    let mut out = String::with_capacity(24);
    for i in 0..7 {
        let phase = ((tick + i * 2) % 6) as f32 / 6.0;
        let shape = 0.55 + 0.45 * (phase * std::f32::consts::PI).sin().abs();
        let idx = ((clamped * shape * 7.0).round() as usize).min(7);
        out.push(BARS[idx]);
    }
    out
}

/// Stage 1 audio conditioning: high-pass filter, adaptive VAD silence trim (preserving
/// 250 ms onset/tail padding), and automatic gain normalization to -3 dBFS.
pub fn condition_audio(mut samples: Vec<i16>, sample_rate: u32) -> Result<(Vec<i16>, AudioStats)> {
    if sample_rate < 50 {
        return Err("无效的录音采样率".into());
    }
    let raw_ms = ((samples.len() as u64 * 1000) / u64::from(sample_rate.max(1))) as u32;
    if samples.len() < (sample_rate as usize / 4) {
        return Err("录音过短，未检测到有效人声，请靠近麦克风重试。".into());
    }
    highpass_80hz(&mut samples);

    let frame_len = (sample_rate as usize * 20) / 1000; // 20 ms frames
    let frame_energies: Vec<f32> = samples.chunks(frame_len).map(frame_rms).collect();
    if frame_energies.is_empty() {
        return Err("未检测到有效人声，请靠近麦克风重试。".into());
    }
    let mut sorted = frame_energies.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let noise_floor = sorted[sorted.len() / 6].min(0.03);
    let mut speech_thresh = (noise_floor * 2.8).max(0.010);
    // With no quiet gaps, require modulation or correlated PCM before
    // lowering the gate. Stationary broadband noise also has a high floor.
    let low = sorted[sorted.len() / 6];
    let high = sorted[sorted.len() * 5 / 6];
    if low >= 0.010 && high < speech_thresh {
        let mut power = 0.0;
        let mut cross = 0.0;
        for pair in samples.windows(2) {
            power += f64::from(pair[0]).powi(2);
            cross += f64::from(pair[0]) * f64::from(pair[1]);
        }
        if high >= low * 1.15 || cross > 0.6 * power {
            speech_thresh = 0.010;
        }
    }

    let active_frames: Vec<usize> = frame_energies
        .iter()
        .enumerate()
        .filter(|&(_, &e)| e >= speech_thresh)
        .map(|(i, _)| i)
        .collect();
    if active_frames.len() < 4 {
        return Err("未检测到有效人声（音量过低或纯静音），请检查麦克风后重试。".into());
    }
    let pad_frames = 13usize; // ~260 ms onset/tail margin so first/last syllables never clip
    let first_frame = active_frames[0].saturating_sub(pad_frames);
    let last_frame = (*active_frames.last().unwrap() + pad_frames + 1).min(frame_energies.len());
    let start = (first_frame * frame_len).min(samples.len());
    let end = (last_frame * frame_len).min(samples.len());
    let mut trimmed = samples[start..end].to_vec();

    // Peak + RMS automatic gain normalization (target peak -3 dBFS ≈ 0.707, max gain 12x)
    let peak = trimmed
        .iter()
        .map(|&s| (s as f32).abs() / 32768.0)
        .fold(0.0f32, f32::max);
    if peak > 0.002 {
        let gain = (0.707 / peak).clamp(0.5, 12.0);
        for s in &mut trimmed {
            let scaled = (*s as f32) * gain;
            *s = scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        }
    }
    let rms = frame_rms(&trimmed);
    let final_peak = trimmed
        .iter()
        .map(|&s| (s as f32).abs() / 32768.0)
        .fold(0.0f32, f32::max);
    let speech_ms = ((trimmed.len() as u64 * 1000) / u64::from(sample_rate.max(1))) as u32;
    Ok((
        trimmed,
        AudioStats {
            raw_duration_ms: raw_ms,
            speech_duration_ms: speech_ms,
            peak_level: final_peak,
            rms_level: rms,
        },
    ))
}

/// The format chunk of a RIFF/WAVE file, found by walking the chunks.
#[derive(Debug, PartialEq, Eq)]
pub struct WavFormat {
    pub format: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    /// Byte range of the `data` chunk's payload within the file.
    pub data: std::ops::Range<usize>,
}

/// Walks the chunks of a RIFF/WAVE file: `fmt ` and `data` wherever they sit, each
/// size bounded by the file, and every odd-sized chunk padded to an even offset as
/// the format requires. A fixed 44-byte header layout is only one of the legal ones,
/// so a `LIST` or `INFO` chunk ahead of `fmt ` is read correctly instead of as samples.
pub fn wav_format(bytes: &[u8]) -> Option<WavFormat> {
    let u16_at = |at: usize| Some(u16::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]));
    let u32_at =
        |at: usize| Some(u32::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?, *bytes.get(at + 2)?, *bytes.get(at + 3)?]));
    bytes.get(..12)?;
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    // The RIFF size can be stale (streamed writers); the chunks themselves are what count.
    let end = bytes.len();
    let mut pos = 12;
    let mut fmt: Option<WavFormat> = None;
    while pos + 8 <= end {
        let id = &bytes[pos..pos + 4];
        let size = u32_at(pos + 4)? as usize;
        let body = pos + 8;
        let stop = body.checked_add(size).filter(|stop| *stop <= end)?;
        let padded = body.checked_add(size + (size & 1))?;
        if id == b"fmt " {
            if size < 16 {
                return None;
            }
            fmt = Some(WavFormat {
                format: u16_at(body)?,
                channels: u16_at(body + 2)?,
                sample_rate: u32_at(body + 4)?,
                bits_per_sample: u16_at(body + 14)?,
                data: 0..0,
            });
        } else if id == b"data" {
            let fmt = fmt?;
            return Some(WavFormat { data: body..stop, ..fmt });
        }
        pos = padded;
    }
    None
}

/// The 16-bit mono PCM samples of a WAV file and their sample rate; anything but
/// uncompressed mono 16-bit (float, stereo, 8-bit, a truncated `data` chunk) is `None`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn pcm16_mono(bytes: &[u8]) -> Option<(Vec<i16>, u32)> {
    let fmt = wav_format(bytes)?;
    if fmt.format != 1 || fmt.channels != 1 || fmt.bits_per_sample != 16 || fmt.sample_rate == 0 {
        return None;
    }
    let slice = bytes.get(fmt.data)?;
    let samples = slice
        .as_chunks::<2>().0.iter()
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    Some((samples, fmt.sample_rate))
}

/// Encodes 16-bit mono PCM samples into a standard 44-byte RIFF/WAVE payload.
pub fn encode_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let byte_rate = sample_rate * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8);
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

// ============================================================================
// Stage 2: Workspace-Aware Vocabulary Priming & User Glossary
// ============================================================================

pub fn load_glossary() -> Vec<String> {
    glossary_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn add_glossary_terms(terms: &str) -> Result<usize> {
    let path = glossary_path().ok_or("无法解析 Lyon 配置目录")?;
    let mut existing = load_glossary();
    let mut added = 0usize;
    for raw in terms.split([',', '，', '\n', ';']) {
        let term = raw.trim();
        if !term.is_empty() && !existing.iter().any(|e| e.eq_ignore_ascii_case(term)) {
            existing.push(term.to_owned());
            added += 1;
        }
    }
    let content = existing.join("\n") + if existing.is_empty() { "" } else { "\n" };
    platform::atomic_config(&path, content.as_bytes())?;
    Ok(added)
}

pub fn clear_glossary() -> Result<()> {
    let path = glossary_path().ok_or("无法解析 Lyon 配置目录")?;
    platform::atomic_config(&path, b"")?;
    Ok(())
}

/// Builds a concise (~180 token) workspace- & language-aware prompt to prime STT
/// for exact filenames, coding terms, mixed Chinese-English code-switching, and punctuation.
pub fn build_stt_prompt(workspace: Option<&Path>, cfg: &VoiceConfig) -> String {
    let mut terms: Vec<String> = Vec::new();
    let mut push_term = |t: String| {
        let t = t.trim().to_owned();
        if t.is_empty() || t.len() > 48 || terms.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
            return;
        }
        terms.push(t);
    };

    // 1. User's explicit custom glossary first (highest priority)
    for term in load_glossary().into_iter().take(24) {
        push_term(term);
    }

    // 2. Workspace top-level files/directories & common source files
    if let Some(root) = workspace
        && let Ok(rd) = std::fs::read_dir(root)
    {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.')
                    || matches!(name.as_str(), "target" | "node_modules" | "dist" | "build")
                {
                    None
                } else {
                    Some(name)
                }
            })
            .collect();
        names.sort();
        for name in names.into_iter().take(20) {
            push_term(name);
        }
    }

    // 3. Core developer & Lyon domain lexicon
    for core in [
        "Lyon",
        "Rust",
        "Go",
        "Cargo",
        "GitHub",
        "Gitee",
        "SSH",
        "MCP",
        "API",
        "Docker",
        "PowerShell",
        "macOS",
        "Linux",
        "Windows",
        "DECSTBM",
        "PTY",
        "/voice",
        "/model",
        "/effort",
        "/skills",
        "/resume",
        "/doctor",
    ] {
        push_term(core.to_owned());
    }

    let mut prompt = String::new();
    match normalize_language(&cfg.language).as_str() {
        "zh" => prompt.push_str("使用简体中文和准确标点，保留英文技术术语与代码标识符。"),
        "zh-TW" => prompt.push_str("使用繁體中文和準確標點，保留英文技術術語與程式碼識別字。"),
        "ja" => prompt.push_str("自然な日本語と句読点で書き起こし、英語の技術用語や識別子はそのまま保持してください。"),
        "ko" => prompt.push_str("자연스러운 한국어와 문장부호로 받아쓰고, 영어 기술 용어와 코드 식별자는 그대로 유지하세요."),
        "auto" => prompt.push_str("Transcribe accurately in the exact spoken language(s), preserving mixed-language code-switching and code identifiers."),
        _ => prompt.push_str("Transcribe accurately with proper punctuation, preserving code identifiers and technical terms."),
    }
    if !terms.is_empty() {
        prompt.push_str(" Vocabulary: ");
        for (i, t) in terms.iter().enumerate() {
            if prompt.len() + t.len() + 2 > 640 {
                break;
            }
            if i > 0 {
                prompt.push_str(", ");
            }
            prompt.push_str(t);
        }
        prompt.push('.');
    }
    prompt
}

// ============================================================================
// Stage 3: Cross-Platform Zero-Dependency Live Recorder
// ============================================================================

pub struct LiveRecorder {
    stop_flag: Arc<AtomicBool>,
    cancel_flag: Arc<AtomicBool>,
    vad_done: Arc<AtomicBool>,
    level_milli: Arc<AtomicU32>,
    elapsed_ms: Arc<AtomicU32>,
    samples: Arc<Mutex<Vec<i16>>>,
    error: Arc<Mutex<Option<String>>>,
    backend_name: String,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LiveRecorder {
    pub fn start(cfg: &VoiceConfig) -> Result<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let vad_done = Arc::new(AtomicBool::new(false));
        let level_milli = Arc::new(AtomicU32::new(0));
        let elapsed_ms = Arc::new(AtomicU32::new(0));
        let samples = Arc::new(Mutex::new(Vec::<i16>::with_capacity(
            SAMPLE_RATE as usize * 10,
        )));
        let error = Arc::new(Mutex::new(None));

        let vad_auto = cfg.vad_auto_stop;
        let vad_silence_ms = cfg.vad_silence_ms;
        let max_ms = cfg.max_duration_secs.clamp(5, 180) * 1000;

        let backend_name = platform_capture::probe_capture_backend()
            .ok_or_else(platform_capture::missing_capture_help)?;

        let s_stop = stop_flag.clone();
        let s_cancel = cancel_flag.clone();
        let s_vad = vad_done.clone();
        let s_level = level_milli.clone();
        let s_elapsed = elapsed_ms.clone();
        let s_buf = samples.clone();
        let s_err = error.clone();
        let bname = backend_name.clone();

        let handle = std::thread::Builder::new()
            .name("lyon-voice-capture".into())
            .spawn(move || {
                if let Err(e) = platform_capture::record_loop(
                    &bname,
                    s_stop,
                    s_cancel,
                    s_vad,
                    s_level,
                    s_elapsed,
                    s_buf,
                    vad_auto,
                    vad_silence_ms,
                    max_ms,
                )
                    && let Ok(mut guard) = s_err.lock() {
                        *guard = Some(e.to_string());
                    }
            })?;

        Ok(Self {
            stop_flag,
            cancel_flag,
            vad_done,
            level_milli,
            elapsed_ms,
            samples,
            error,
            backend_name,
            handle: Some(handle),
        })
    }

    pub fn level(&self) -> f32 {
        self.level_milli.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn elapsed_ms(&self) -> u32 {
        self.elapsed_ms.load(Ordering::Relaxed)
    }

    pub fn auto_stopped(&self) -> bool {
        self.vad_done.load(Ordering::Relaxed)
    }

    /// The samples from absolute offset `start` (the committed cursor) to the
    /// end of the capture, whole 20 ms frames only. The slice always begins
    /// exactly at `start`, so a `ClauseCommitter` fed it can index the slice
    /// with the offsets it reports and its frame history stays contiguous. The
    /// uncommitted tail is bounded in practice by `MAX_CLAUSE_MS` (9 s), not by
    /// a shorter window that would make the tail invisible. Returns the
    /// absolute start and the slice; `None` when nothing new has arrived.
    pub fn snapshot_pcm_from(&self, start: usize, _max: usize) -> Option<(usize, Vec<i16>)> {
        let frame = SAMPLE_RATE as usize / 50;
        let guard = self.samples.lock().ok()?;
        let end = guard.len() / frame * frame;
        if end <= start {
            return None;
        }
        Some((start, guard[start..end].to_vec()))
    }

    pub fn backend(&self) -> &str {
        &self.backend_name
    }

    pub fn failed(&self) -> Option<String> {
        self.error.lock().ok().and_then(|g| g.clone())
    }

    pub fn cancel(mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    pub fn finish(mut self) -> Result<Vec<i16>> {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if let Some(err) = self.error.lock().ok().and_then(|mut g| g.take()) {
            return Err(err.into());
        }
        let data = self
            .samples
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        Ok(data)
    }
}

impl Drop for LiveRecorder {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct VadTracker {
    heard_speech: bool,
    speech_ms: u32,
    trailing_silence_ms: u32,
    auto_stop: bool,
    silence_limit_ms: u32,
}

impl VadTracker {
    fn new(auto_stop: bool, silence_limit_ms: u32) -> Self {
        Self {
            heard_speech: false,
            speech_ms: 0,
            trailing_silence_ms: 0,
            auto_stop,
            silence_limit_ms: clamp_vad_ms(silence_limit_ms),
        }
    }

    /// Feeds a chunk of PCM16 samples; returns `true` when VAD trailing silence triggers stop.
    fn push(&mut self, chunk: &[i16]) -> (f32, bool) {
        let rms = frame_rms(chunk);
        let chunk_ms = ((chunk.len() as u64 * 1000) / u64::from(SAMPLE_RATE)) as u32;
        if rms >= segments::SPEECH_RMS {
            self.speech_ms = self.speech_ms.saturating_add(chunk_ms);
            if self.speech_ms >= 220 {
                self.heard_speech = true;
            }
            self.trailing_silence_ms = 0;
        } else if self.heard_speech {
            self.trailing_silence_ms = self.trailing_silence_ms.saturating_add(chunk_ms);
            if self.auto_stop && self.trailing_silence_ms >= self.silence_limit_ms {
                return (rms, true);
            }
        }
        (rms, false)
    }
}

#[cfg(any(windows, test))]
mod winmm_capture {
    use super::*;
    use std::collections::VecDeque;

    pub(crate) const WAVE_FORMAT_PCM: u16 = 1;
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) const WHDR_DONE: u32 = 0x0000_0001;
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) const CALLBACK_NULL: u32 = 0;
    pub(crate) const BUF_COUNT: usize = 4;
    pub(crate) const BUF_BYTES: usize = 1600;

    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct WaveFormatEx {
        pub w_format_tag: u16,
        pub n_channels: u16,
        pub n_samples_per_sec: u32,
        pub n_avg_bytes_per_sec: u32,
        pub n_block_align: u16,
        pub w_bits_per_sample: u16,
        pub cb_size: u16,
    }

    impl WaveFormatEx {
        pub(crate) fn pcm16_mono() -> Self {
            Self {
                w_format_tag: WAVE_FORMAT_PCM,
                n_channels: CHANNELS,
                n_samples_per_sec: SAMPLE_RATE,
                n_avg_bytes_per_sec: SAMPLE_RATE * u32::from(CHANNELS) * 2,
                n_block_align: CHANNELS * 2,
                w_bits_per_sample: BITS_PER_SAMPLE,
                cb_size: 0,
            }
        }
    }

    /// WinMM's `WAVEHDR` ABI with atomics for the fields the driver updates while
    /// it owns the buffer. The layout is unchanged; polling uses acquire loads.
    #[repr(C)]
    pub(crate) struct WaveHdr {
        pub lp_data: *mut u8,
        pub dw_buffer_length: u32,
        pub dw_bytes_recorded: AtomicU32,
        pub dw_user: usize,
        pub dw_flags: AtomicU32,
        pub dw_loops: u32,
        pub lp_next: *mut WaveHdr,
        pub reserved: usize,
    }

    pub(crate) trait WinmmDriver {
        fn open(&mut self, format: &WaveFormatEx) -> std::result::Result<(), u32>;
        fn prepare(&mut self, index: usize) -> std::result::Result<(), u32>;
        fn add_buffer(&mut self, index: usize) -> std::result::Result<(), u32>;
        fn start(&mut self) -> std::result::Result<(), u32>;
        fn reset(&mut self) -> std::result::Result<(), u32>;
        fn unprepare(&mut self, index: usize) -> std::result::Result<(), u32>;
        fn close(&mut self) -> std::result::Result<(), u32>;
        /// Copies a completed buffer into `out` and returns the driver's recorded
        /// byte count, or `None` while the buffer is still owned by the driver.
        fn completed(&mut self, index: usize, out: &mut [u8]) -> Option<usize>;
        fn sleep(&mut self, duration: Duration);
        fn elapsed_ms(&mut self) -> u32;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct WinmmFailure {
        pub operation: String,
        pub code: u32,
    }

    impl std::fmt::Display for WinmmFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{} failed (winmm error {})", self.operation, self.code)
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct WinmmSessionError {
        pub first: WinmmFailure,
        pub additional: Vec<WinmmFailure>,
    }

    impl std::fmt::Display for WinmmSessionError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.first)?;
            for failure in &self.additional {
                write!(f, "; {failure}")?;
            }
            Ok(())
        }
    }

    impl std::error::Error for WinmmSessionError {}

    fn failure(operation: impl Into<String>, code: u32) -> WinmmFailure {
        WinmmFailure {
            operation: operation.into(),
            code,
        }
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn record_capture<D: WinmmDriver>(
        driver: &mut D,
        stop_flag: &AtomicBool,
        cancel_flag: &AtomicBool,
        vad_done: &AtomicBool,
        level_milli: &AtomicU32,
        elapsed_ms: &AtomicU32,
        samples: &Mutex<Vec<i16>>,
        vad_auto: bool,
        vad_silence_ms: u32,
        max_ms: u32,
    ) -> std::result::Result<(), WinmmSessionError> {
        let format = WaveFormatEx::pcm16_mono();
        let mut prepared = [false; BUF_COUNT];
        let mut order: VecDeque<usize> = VecDeque::with_capacity(BUF_COUNT);
        let mut opened = false;
        let mut started = false;
        let mut first: Option<WinmmFailure> = None;

        if let Err(code) = driver.open(&format) {
            first = Some(failure("waveInOpen", code));
        } else {
            opened = true;
            for (index, slot) in prepared.iter_mut().enumerate() {
                if let Err(code) = driver.prepare(index) {
                    first = Some(failure(format!("waveInPrepareHeader[{index}]"), code));
                    break;
                }
                *slot = true;
                if let Err(code) = driver.add_buffer(index) {
                    first = Some(failure(format!("waveInAddBuffer[{index}]"), code));
                    break;
                }
                order.push_back(index);
            }
            if first.is_none() {
                match driver.start() {
                    Ok(()) => started = true,
                    Err(code) => first = Some(failure("waveInStart", code)),
                }
            }
        }

        if opened && first.is_none() {
            let mut vad = VadTracker::new(vad_auto, vad_silence_ms);
            let mut scratch = [0u8; BUF_BYTES];
            'outer: loop {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let ms = driver.elapsed_ms();
                elapsed_ms.store(ms, Ordering::Relaxed);
                if ms >= max_ms {
                    vad_done.store(true, Ordering::Relaxed);
                    stop_flag.store(true, Ordering::SeqCst);
                    break;
                }
                let mut processed_any = false;
                while let Some(&index) = order.front() {
                    let Some(recorded) = driver.completed(index, &mut scratch) else {
                        break;
                    };
                    order.pop_front();
                    processed_any = true;
                    let valid = recorded.min(BUF_BYTES);
                    let mut chunk = Vec::with_capacity(valid / 2);
                    for pair in scratch[..valid].as_chunks::<2>().0 {
                        chunk.push(i16::from_le_bytes([pair[0], pair[1]]));
                    }
                    let (rms, trigger) = vad.push(&chunk);
                    level_milli.store((rms * 1000.0).min(1000.0) as u32, Ordering::Relaxed);
                    if !cancel_flag.load(Ordering::Relaxed)
                        && let Ok(mut guard) = samples.lock()
                    {
                        guard.extend_from_slice(&chunk);
                    }
                    if trigger {
                        vad_done.store(true, Ordering::Relaxed);
                        stop_flag.store(true, Ordering::SeqCst);
                        break 'outer;
                    }
                    if stop_flag.load(Ordering::Relaxed) || cancel_flag.load(Ordering::Relaxed) {
                        break 'outer;
                    }
                    let ms = driver.elapsed_ms();
                    elapsed_ms.store(ms, Ordering::Relaxed);
                    if ms >= max_ms {
                        vad_done.store(true, Ordering::Relaxed);
                        stop_flag.store(true, Ordering::SeqCst);
                        break 'outer;
                    }
                    match driver.add_buffer(index) {
                        Ok(()) => order.push_back(index),
                        Err(code) => {
                            first = Some(failure(format!("waveInAddBuffer[{index}]"), code));
                            break 'outer;
                        }
                    }
                }
                if !processed_any {
                    driver.sleep(Duration::from_millis(12));
                }
            }
        }

        let mut cleanup = Vec::new();
        if opened {
            let any_queued = !order.is_empty();
            let mut reset_ok = true;
            if started || any_queued {
                match driver.reset() {
                    Ok(()) => order.clear(),
                    Err(code) => {
                        reset_ok = false;
                        cleanup.push(failure("waveInReset", code));
                    }
                }
            }
            if reset_ok {
                for (index, slot) in prepared.iter_mut().enumerate() {
                    if *slot {
                        match driver.unprepare(index) {
                            Ok(()) => *slot = false,
                            Err(code) => cleanup.push(failure(
                                format!("waveInUnprepareHeader[{index}]"),
                                code,
                            )),
                        }
                    }
                }
            }
            if let Err(code) = driver.close() {
                cleanup.push(failure("waveInClose", code));
            }
        }

        let mut failures = first.into_iter().chain(cleanup).collect::<Vec<_>>();
        if failures.is_empty() {
            Ok(())
        } else {
            stop_flag.store(true, Ordering::SeqCst);
            let first = failures.remove(0);
            Err(WinmmSessionError {
                first,
                additional: failures,
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::collections::VecDeque;

        #[derive(Clone)]
        struct Frame {
            data: Vec<u8>,
            reported: Option<usize>,
        }

        impl Frame {
            fn pcm(amplitude: i16, samples: usize) -> Self {
                let mut data = Vec::with_capacity(samples * 2);
                for _ in 0..samples {
                    data.extend_from_slice(&amplitude.to_le_bytes());
                }
                Self {
                    data,
                    reported: None,
                }
            }
        }

        struct FakeWinmm {
            frames: VecDeque<Frame>,
            indexed_frames: Option<Vec<VecDeque<Frame>>>,
            release_wave: Option<(usize, Vec<(usize, Frame)>)>,
            in_driver: [bool; BUF_COUNT],
            calls: Vec<String>,
            submissions: usize,
            add_attempts: usize,
            frames_done: usize,
            elapsed: u32,
            frame_ms: u32,
            format_seen: Option<WaveFormatEx>,
            fail_open: Option<u32>,
            fail_prepare: Option<(usize, u32)>,
            fail_add_at: Option<(usize, u32)>,
            fail_start: Option<u32>,
            fail_reset: Option<u32>,
            fail_unprepare: Option<(usize, u32)>,
            fail_close: Option<u32>,
            stop_on_frame: Option<usize>,
            cancel_on_frame: Option<usize>,
            stop: Arc<AtomicBool>,
            cancel: Arc<AtomicBool>,
            max_sleeps: usize,
        }

        impl FakeWinmm {
            fn new(frames: Vec<Frame>) -> Self {
                Self {
                    frames: frames.into(),
                    indexed_frames: None,
                    release_wave: None,
                    in_driver: [false; BUF_COUNT],
                    calls: Vec::new(),
                    submissions: 0,
                    add_attempts: 0,
                    frames_done: 0,
                    elapsed: 0,
                    frame_ms: 50,
                    format_seen: None,
                    fail_open: None,
                    fail_prepare: None,
                    fail_add_at: None,
                    fail_start: None,
                    fail_reset: None,
                    fail_unprepare: None,
                    fail_close: None,
                    stop_on_frame: None,
                    cancel_on_frame: None,
                    stop: Arc::new(AtomicBool::new(false)),
                    cancel: Arc::new(AtomicBool::new(false)),
                    max_sleeps: 10_000,
                }
            }

            fn schedule_indexed(&mut self, index: usize, frame: Frame) {
                let queues = self.indexed_frames.get_or_insert_with(|| {
                    (0..BUF_COUNT).map(|_| VecDeque::new()).collect()
                });
                queues[index].push_back(frame);
            }

            fn schedule_wave_after(&mut self, after: usize, frames: Vec<(usize, Frame)>) {
                self.release_wave = Some((after, frames));
            }
        }

        impl WinmmDriver for FakeWinmm {
            fn open(&mut self, format: &WaveFormatEx) -> std::result::Result<(), u32> {
                self.calls.push("open".into());
                self.format_seen = Some(*format);
                if let Some(code) = self.fail_open {
                    return Err(code);
                }
                Ok(())
            }

            fn prepare(&mut self, index: usize) -> std::result::Result<(), u32> {
                self.calls.push(format!("prepare[{index}]"));
                if let Some((fail_index, code)) = self.fail_prepare
                    && fail_index == index
                {
                    return Err(code);
                }
                Ok(())
            }

            fn add_buffer(&mut self, index: usize) -> std::result::Result<(), u32> {
                self.calls.push(format!("add[{index}]"));
                self.add_attempts += 1;
                if let Some((at, code)) = self.fail_add_at
                    && self.add_attempts == at
                {
                    return Err(code);
                }
                self.in_driver[index] = true;
                self.submissions += 1;
                Ok(())
            }

            fn start(&mut self) -> std::result::Result<(), u32> {
                self.calls.push("start".into());
                if let Some(code) = self.fail_start {
                    return Err(code);
                }
                Ok(())
            }

            fn reset(&mut self) -> std::result::Result<(), u32> {
                self.calls.push("reset".into());
                if let Some(code) = self.fail_reset {
                    return Err(code);
                }
                self.in_driver = [false; BUF_COUNT];
                Ok(())
            }

            fn unprepare(&mut self, index: usize) -> std::result::Result<(), u32> {
                self.calls.push(format!("unprepare[{index}]"));
                if let Some((fail_index, code)) = self.fail_unprepare
                    && fail_index == index
                {
                    return Err(code);
                }
                Ok(())
            }

            fn close(&mut self) -> std::result::Result<(), u32> {
                self.calls.push("close".into());
                if let Some(code) = self.fail_close {
                    return Err(code);
                }
                Ok(())
            }

            fn completed(&mut self, index: usize, out: &mut [u8]) -> Option<usize> {
                if !self.in_driver[index] {
                    return None;
                }
                let frame = if let Some(queues) = self.indexed_frames.as_mut() {
                    queues[index].pop_front()?
                } else {
                    self.frames.pop_front()?
                };
                self.in_driver[index] = false;
                self.frames_done += 1;
                self.elapsed += self.frame_ms;
                if matches!(self.release_wave.as_ref(), Some((after, _)) if *after == self.frames_done)
                {
                    let (_, pending) = self.release_wave.take().expect("wave matched");
                    let queues = self.indexed_frames.get_or_insert_with(|| {
                        (0..BUF_COUNT).map(|_| VecDeque::new()).collect()
                    });
                    for (queued_index, pending_frame) in pending {
                        queues[queued_index].push_back(pending_frame);
                    }
                }
                let valid = frame.data.len().min(out.len());
                out[..valid].copy_from_slice(&frame.data[..valid]);
                if self.stop_on_frame == Some(self.frames_done) {
                    self.stop.store(true, Ordering::SeqCst);
                }
                if self.cancel_on_frame == Some(self.frames_done) {
                    self.cancel.store(true, Ordering::SeqCst);
                }
                Some(frame.reported.unwrap_or(frame.data.len()))
            }

            fn sleep(&mut self, duration: Duration) {
                self.calls.push("sleep".into());
                self.elapsed += duration.as_millis() as u32;
                self.max_sleeps = self.max_sleeps.saturating_sub(1);
                assert!(self.max_sleeps > 0, "capture loop failed to terminate");
            }

            fn elapsed_ms(&mut self) -> u32 {
                self.elapsed
            }
        }

        struct FakeRun {
            result: std::result::Result<(), WinmmSessionError>,
            stop: bool,
            cancel: bool,
            vad_done: bool,
            elapsed: u32,
            samples: Vec<i16>,
            calls: Vec<String>,
            submissions: usize,
            frames_done: usize,
            format: WaveFormatEx,
        }

        fn run_fake(
            fake: &mut FakeWinmm,
            vad_auto: bool,
            vad_silence_ms: u32,
            max_ms: u32,
        ) -> FakeRun {
            let stop = fake.stop.clone();
            let cancel = fake.cancel.clone();
            let vad_done = Arc::new(AtomicBool::new(false));
            let level = Arc::new(AtomicU32::new(0));
            let elapsed = Arc::new(AtomicU32::new(0));
            let samples = Arc::new(Mutex::new(Vec::new()));
            let result = record_capture(
                fake,
                &stop,
                &cancel,
                &vad_done,
                &level,
                &elapsed,
                &samples,
                vad_auto,
                vad_silence_ms,
                max_ms,
            );
            let samples = std::mem::take(&mut *samples.lock().unwrap());
            FakeRun {
                result,
                stop: stop.load(Ordering::SeqCst),
                cancel: cancel.load(Ordering::SeqCst),
                vad_done: vad_done.load(Ordering::SeqCst),
                elapsed: elapsed.load(Ordering::SeqCst),
                samples,
                calls: fake.calls.clone(),
                submissions: fake.submissions,
                frames_done: fake.frames_done,
                format: fake.format_seen.expect("open called"),
            }
        }

        #[test]
        fn wavehdr_abi_and_format_are_preserved() {
            let format = WaveFormatEx::pcm16_mono();
            assert_eq!(format.w_format_tag, WAVE_FORMAT_PCM);
            assert_eq!(format.n_channels, 1);
            assert_eq!(format.n_samples_per_sec, 16_000);
            assert_eq!(format.n_avg_bytes_per_sec, 32_000);
            assert_eq!(format.n_block_align, 2);
            assert_eq!(format.w_bits_per_sample, 16);
            assert_eq!(format.cb_size, 0);
            #[cfg(target_pointer_width = "64")]
            {
                assert_eq!(std::mem::size_of::<WaveHdr>(), 48);
                assert_eq!(std::mem::align_of::<WaveHdr>(), 8);
                assert_eq!(std::mem::offset_of!(WaveHdr, lp_data), 0);
                assert_eq!(std::mem::offset_of!(WaveHdr, dw_buffer_length), 8);
                assert_eq!(std::mem::offset_of!(WaveHdr, dw_bytes_recorded), 12);
                assert_eq!(std::mem::offset_of!(WaveHdr, dw_user), 16);
                assert_eq!(std::mem::offset_of!(WaveHdr, dw_flags), 24);
                assert_eq!(std::mem::offset_of!(WaveHdr, dw_loops), 28);
                assert_eq!(std::mem::offset_of!(WaveHdr, lp_next), 32);
                assert_eq!(std::mem::offset_of!(WaveHdr, reserved), 40);
            }
        }

        #[test]
        fn win_p1_15_vad_fake_driver_contract_captures_13600_samples_in_20_submissions() {
            let mut frames = vec![Frame::pcm(1200, 800); 5];
            frames.extend((0..12).map(|_| Frame::pcm(0, 800)));
            let mut fake = FakeWinmm::new(frames);
            let run = run_fake(&mut fake, true, 600, 30_000);
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!(run.format, WaveFormatEx::pcm16_mono());
            assert_eq!(run.samples.len(), 13_600);
            assert!(run.samples[..4000].iter().all(|&s| s == 1200));
            assert!(run.samples[4000..].iter().all(|&s| s == 0));
            assert_eq!(run.frames_done, 17);
            assert_eq!(run.submissions, 20, "4 initial + 16 requeues, trigger buffer not requeued");
            assert!(run.vad_done);
            assert!(run.stop);
            assert_eq!(run.calls.iter().filter(|c| *c == "reset").count(), 1);
            assert_eq!(run.calls.iter().filter(|c| *c == "close").count(), 1);
            for idx in 0..BUF_COUNT {
                assert_eq!(
                    run.calls.iter().filter(|c| *c == &format!("unprepare[{idx}]")).count(),
                    1
                );
            }
            let reset_pos = run.calls.iter().position(|c| c == "reset").unwrap();
            let unprepare_first = run
                .calls
                .iter()
                .position(|c| c == "unprepare[0]")
                .unwrap();
            let close_pos = run.calls.iter().position(|c| c == "close").unwrap();
            assert!(reset_pos < unprepare_first && unprepare_first < close_pos);
        }

        #[test]
        fn win_p1_15_startup_failures_report_first_error_and_clean_partial_init() {
            let mut fake = FakeWinmm::new(vec![]);
            fake.fail_open = Some(10);
            let run = run_fake(&mut fake, true, 600, 5_000);
            let error = run.result.unwrap_err();
            assert_eq!(error.first, failure("waveInOpen", 10));
            assert_eq!(run.calls, ["open"]);
            assert!(run.stop);

            let mut fake = FakeWinmm::new(vec![]);
            fake.fail_prepare = Some((2, 11));
            let run = run_fake(&mut fake, true, 600, 5_000);
            let error = run.result.unwrap_err();
            assert_eq!(error.first, failure("waveInPrepareHeader[2]", 11));
            assert_eq!(run.submissions, 2);
            assert_eq!(
                run.calls,
                [
                    "open",
                    "prepare[0]",
                    "add[0]",
                    "prepare[1]",
                    "add[1]",
                    "prepare[2]",
                    "reset",
                    "unprepare[0]",
                    "unprepare[1]",
                    "close"
                ]
            );

            let mut fake = FakeWinmm::new(vec![]);
            fake.fail_add_at = Some((2, 12));
            let run = run_fake(&mut fake, true, 600, 5_000);
            let error = run.result.unwrap_err();
            assert_eq!(error.first, failure("waveInAddBuffer[1]", 12));
            assert_eq!(run.submissions, 1);
            assert!(!run.calls.contains(&"start".to_string()));
            assert!(run.calls.contains(&"reset".to_string()));
            assert!(run.calls.contains(&"unprepare[1]".to_string()));
            assert_eq!(run.calls.last().map(String::as_str), Some("close"));

            let mut fake = FakeWinmm::new(vec![]);
            fake.fail_start = Some(13);
            let run = run_fake(&mut fake, true, 600, 5_000);
            let error = run.result.unwrap_err();
            assert_eq!(error.first, failure("waveInStart", 13));
            assert_eq!(run.submissions, 4);
            assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 4);
            assert_eq!(run.calls.last().map(String::as_str), Some("close"));
        }

        #[test]
        fn win_p1_15_requeue_failure_preserves_first_error_and_cleanup_failures_follow() {
            let mut fake = FakeWinmm::new(vec![Frame::pcm(1200, 800); 6]);
            fake.fail_add_at = Some((5, 33));
            let run = run_fake(&mut fake, true, 600, 5_000);
            let error = run.result.unwrap_err();
            assert_eq!(error.first, failure("waveInAddBuffer[0]", 33));
            assert_eq!(run.samples.len(), 800);
            assert_eq!(run.frames_done, 1);
            assert_eq!(run.submissions, 4);
            assert!(run.calls.contains(&"reset".to_string()));
            assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 4);
            assert_eq!(run.calls.last().map(String::as_str), Some("close"));
            assert!(run.stop);

            let mut fake = FakeWinmm::new(vec![Frame::pcm(1200, 800); 6]);
            fake.fail_add_at = Some((5, 33));
            fake.fail_reset = Some(21);
            fake.fail_close = Some(22);
            let run = run_fake(&mut fake, true, 600, 5_000);
            let error = run.result.unwrap_err();
            assert_eq!(error.first, failure("waveInAddBuffer[0]", 33));
            assert_eq!(
                error.additional,
                vec![failure("waveInReset", 21), failure("waveInClose", 22)]
            );
            assert_eq!(
                run.calls.iter().filter(|c| c.starts_with("unprepare")).count(),
                0,
                "reset failure means buffers may still be owned by WinMM"
            );
        }

        #[test]
        fn win_p1_15_cleanup_failures_are_reported_and_unprepare_attempts_continue() {
            let mut fake = FakeWinmm::new(vec![]);
            fake.stop.store(true, Ordering::SeqCst);
            fake.fail_reset = Some(21);
            let run = run_fake(&mut fake, true, 600, 5_000);
            let error = run.result.unwrap_err();
            assert_eq!(error.first, failure("waveInReset", 21));
            assert_eq!(run.calls.iter().filter(|c| *c == "close").count(), 1);
            assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 0);

            let mut fake = FakeWinmm::new(vec![]);
            fake.stop.store(true, Ordering::SeqCst);
            fake.fail_unprepare = Some((1, 31));
            let run = run_fake(&mut fake, true, 600, 5_000);
            let error = run.result.unwrap_err();
            assert_eq!(error.first, failure("waveInUnprepareHeader[1]", 31));
            assert_eq!(
                run.calls
                    .iter()
                    .filter(|c| c.starts_with("unprepare"))
                    .cloned()
                    .collect::<Vec<_>>(),
                [
                    "unprepare[0]",
                    "unprepare[1]",
                    "unprepare[2]",
                    "unprepare[3]"
                ]
            );
            assert_eq!(run.calls.last().map(String::as_str), Some("close"));
        }

        #[test]
        fn win_p1_15_cancel_stop_odd_lengths_max_duration_and_vad_disabled() {
            let mut fake = FakeWinmm::new(vec![Frame::pcm(1200, 800); 6]);
            fake.cancel_on_frame = Some(2);
            let run = run_fake(&mut fake, true, 600, 5_000);
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!(run.samples, vec![1200; 800], "canceled in-flight chunk not retained");
            assert_eq!(run.submissions, 5, "first frame requeued, canceled frame not");
            assert!(run.cancel);
            assert!(run.calls.contains(&"reset".to_string()));
            assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 4);

            let odd = Frame {
                data: vec![0x34, 0x12, 0x7f],
                reported: None,
            };
            let mut data = Vec::with_capacity(BUF_BYTES);
            for _ in 0..(BUF_BYTES / 2) {
                data.extend_from_slice(&4660i16.to_le_bytes());
            }
            let oversized = Frame {
                data,
                reported: Some(99_999),
            };
            let mut fake = FakeWinmm::new(vec![odd, oversized]);
            fake.stop_on_frame = Some(2);
            let run = run_fake(&mut fake, true, 600, 5_000);
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!(run.samples.len(), 801);
            assert!(run.samples.iter().all(|&sample| sample == 4660));

            let mut fake = FakeWinmm::new((0..40).map(|_| Frame::pcm(1200, 800)).collect());
            let run = run_fake(&mut fake, true, 600, 200);
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!(run.samples.len(), 3200);
            assert_eq!(run.submissions, 7);
            assert_eq!(run.elapsed, 200);
            assert!(run.vad_done);
            assert!(run.stop);

            let mut fake = FakeWinmm::new(vec![
                Frame::pcm(1200, 800);
                5
            ]
            .into_iter()
            .chain((0..15).map(|_| Frame::pcm(0, 800)))
            .collect());
            fake.stop_on_frame = Some(20);
            let run = run_fake(&mut fake, false, 600, 30_000);
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert_eq!(run.samples.len(), 16_000);
            assert!(!run.vad_done, "manual mode must ignore trailing silence");
            assert!(run.stop);
            assert_eq!(run.submissions, 23);
        }

        #[test]
        fn win_p1_15_completed_buffers_are_consumed_in_fifo_order_across_ring_wrap() {
            let mut fake = FakeWinmm::new(vec![]);
            fake.schedule_indexed(0, Frame::pcm(111, 10));
            fake.schedule_indexed(1, Frame::pcm(222, 10));
            fake.schedule_wave_after(
                2,
                vec![
                    (2, Frame::pcm(333, 10)),
                    (3, Frame::pcm(444, 10)),
                    (0, Frame::pcm(555, 10)),
                    (1, Frame::pcm(666, 10)),
                ],
            );
            fake.stop_on_frame = Some(6);
            let run = run_fake(&mut fake, false, 600, 60_000);
            assert!(run.result.is_ok(), "{:?}", run.result);
            let chunks: Vec<Vec<i16>> = run.samples.as_chunks::<10>().0.iter().map(|chunk| chunk.to_vec()).collect();
            assert_eq!(chunks.len(), 6, "{:?}", run.samples);
            for (chunk, expected) in chunks.iter().zip([111, 222, 333, 444, 555, 666]) {
                assert!(chunk.iter().all(|&sample| sample == expected), "{chunks:?}");
            }
        }

        #[test]
        fn win_p1_15_no_completed_buffers_reaches_max_duration_and_releases_cleanly() {
            let mut fake = FakeWinmm::new(vec![]);
            let run = run_fake(&mut fake, true, 600, 48);
            assert!(run.result.is_ok(), "{:?}", run.result);
            assert!(run.samples.is_empty());
            assert_eq!(run.submissions, 4);
            assert_eq!(run.elapsed, 48);
            assert!(run.vad_done);
            assert!(run.stop);
            assert_eq!(run.calls.iter().filter(|c| *c == "reset").count(), 1);
            assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 4);
            assert_eq!(run.calls.iter().filter(|c| *c == "close").count(), 1);
        }
    }
}

#[cfg(unix)]
mod platform_capture {
    use super::*;
    use std::collections::HashMap;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;

    fn which_in_path(bin: &str) -> Option<PathBuf> {
        #[allow(unused_mut)]
        let mut search_paths: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        {
            for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
                search_paths.push(PathBuf::from(extra));
            }
        }
        for dir in search_paths {
            let full = dir.join(bin);
            if full.is_file() {
                return Some(full);
            }
        }
        None
    }

    pub fn probe_capture_backend() -> Option<String> {
        let cands: &[&str] = if cfg!(target_os = "macos") {
            &["ffmpeg", "rec", "sox"]
        } else {
            &["pw-record", "parecord", "arecord", "ffmpeg", "rec"]
        };
        pick_capture_backend(cands, which_in_path, pw_record_streams_raw)
    }

    /// Selection step kept free of environment access so tests can drive it with fixture
    /// recorders: `which` resolves a candidate name, `raw_ok` tells whether a resolved
    /// pw-record can stream `--raw` PCM.
    fn pick_capture_backend(
        cands: &[&str],
        which: impl Fn(&str) -> Option<PathBuf>,
        raw_ok: impl Fn(&Path) -> bool,
    ) -> Option<String> {
        for cand in cands {
            let Some(exe) = which(cand) else { continue };
            // A pw-record without --raw cannot stream raw PCM (see pw_record_streams_raw):
            // skip it so parecord/arecord/ffmpeg are used instead of decoding a WAV/AU header.
            if *cand == "pw-record" && !raw_ok(&exe) {
                continue;
            }
            return Some((*cand).to_owned());
        }
        None
    }

    /// Whether the installed pw-record can write headerless PCM to stdout, which needs
    /// `--raw`.
    ///
    /// PipeWire added that flag in 1.4.0 (commit 19f4fac1 "pw-cat: add support for
    /// streaming"). Releases still shipped by Ubuntu 24.04 LTS (1.0.5), Ubuntu 25.04 /
    /// Fedora 40-41 / Debian 12 (1.0.7-1.2.7) reject it, and without it `pw-record -`
    /// wraps stdout in a libsndfile container: WAV (unusable for streaming, PipeWire
    /// #4629: doubled header + "Illegal seek") or, since 1.6.0 (commit dda60fb3), a
    /// big-endian AU file with a 24-byte header. Decoded as raw little-endian PCM16
    /// either one is full-scale noise. `--help` returns before pw-record connects to
    /// the sound server in every version, so probing it neither records nor touches
    /// the daemon; the version is never assumed, only the advertised option.
    fn pw_record_streams_raw(exe: &Path) -> bool {
        pw_record_streams_raw_within(exe, PW_RECORD_HELP_DEADLINE)
    }

    /// Time `pw-record --help` may take; a build that cannot answer within it is treated
    /// as unusable so the voice UI moves on to the next recorder.
    const PW_RECORD_HELP_DEADLINE: Duration = Duration::from_secs(3);

    /// Same probe with an explicit deadline, so fixture tests stay deterministic on a
    /// loaded machine (they answer immediately; the deadline itself is tested separately).
    fn pw_record_streams_raw_within(exe: &Path, deadline: Duration) -> bool {
        static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(known) = cache.lock().ok().and_then(|c| c.get(exe).copied()) {
            return known;
        }
        let ok = probe_help_lists_raw(exe, deadline);
        if let Ok(mut c) = cache.lock() {
            c.insert(exe.to_path_buf(), ok);
        }
        ok
    }

    /// Runs `exe --help` and reports whether it advertises `--raw`. The deadline only
    /// guards against a broken binary that would otherwise block the voice UI.
    fn probe_help_lists_raw(exe: &Path, timeout: Duration) -> bool {
        let Ok(mut child) = Command::new(exe)
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return false; // cannot run it at all: recording would fail the same way
        };
        let deadline = Instant::now() + timeout;
        while child.try_wait().ok().flatten().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let Ok(out) = child.wait_with_output() else {
            return false;
        };
        let mut text = out.stdout;
        text.extend_from_slice(&out.stderr);
        text.windows(b"--raw".len()).any(|w| w == b"--raw")
    }

    pub fn missing_capture_help() -> String {
        #[cfg(target_os = "macos")]
        {
            "未找到麦克风录音工具（ffmpeg / sox）。请运行 `brew install ffmpeg` 或 `brew install sox`，也可直接用 `/voice <音频路径>` 转写本地音频文件。".into()
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Some(exe) = which_in_path("pw-record")
                && !pw_record_streams_raw(&exe)
            {
                return "检测到 pw-record，但系统 PipeWire 版本过旧（< 1.4，不支持 --raw，stdout 只能输出 WAV/AU 容器而非原始 PCM）。请安装 pulseaudio-utils（parecord）、alsa-utils（arecord）或 ffmpeg 任一，或升级 PipeWire ≥ 1.4；若在无麦 SSH 服务器上，可直接用 `/voice <音频路径>` 转写本地音频文件。".into();
            }
            "未找到麦克风录音工具（pw-record / parecord / arecord / ffmpeg）。若在无麦 SSH 服务器上，可直接用 `/voice <音频路径>` 转写本地音频文件。".into()
        }
    }

    fn spawn_recorder(backend: &str) -> Result<std::process::Child> {
        let exe = which_in_path(backend).ok_or_else(|| format!("未找到录音程序 {backend}"))?;
        let mut cmd = recorder_command(&exe, backend)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(cmd.spawn()?)
    }

    /// Builds the command that makes `backend` stream headerless little-endian mono
    /// PCM16 @ 16 kHz on stdout.
    fn recorder_command(exe: &Path, backend: &str) -> Result<Command> {
        let mut cmd = Command::new(exe);
        match backend {
            "pw-record" => {
                // `--raw` is mandatory: without it pw-record wraps stdout in a container
                // (WAV before 1.6.0, big-endian AU since). probe_capture_backend only
                // picks pw-record when the installed build advertises this flag.
                cmd.args([
                    "--raw",
                    "--format",
                    "s16",
                    "--rate",
                    "16000",
                    "--channels",
                    "1",
                    "-",
                ]);
            }
            "parecord" => {
                cmd.args(["--raw", "--format=s16le", "--rate=16000", "--channels=1"]);
            }
            "arecord" => {
                cmd.args(["-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1"]);
            }
            "rec" => {
                cmd.args([
                    "-q",
                    "-t",
                    "raw",
                    "-b",
                    "16",
                    "-e",
                    "signed-integer",
                    "-r",
                    "16000",
                    "-c",
                    "1",
                    "-",
                ]);
            }
            "sox" => {
                cmd.args([
                    "-q",
                    "-d",
                    "-t",
                    "raw",
                    "-b",
                    "16",
                    "-e",
                    "signed-integer",
                    "-r",
                    "16000",
                    "-c",
                    "1",
                    "-",
                ]);
            }
            "ffmpeg" => {
                #[cfg(target_os = "macos")]
                cmd.args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "avfoundation",
                    "-i",
                    ":0",
                    "-ac",
                    "1",
                    "-ar",
                    "16000",
                    "-f",
                    "s16le",
                    "-",
                ]);
                #[cfg(not(target_os = "macos"))]
                {
                    let (input, env) = ffmpeg_linux_input(
                        detect_linux_pulse_server(),
                        has_linux_alsa_capture(),
                        pulse_server_is_explicit(),
                    )?;
                    if let Some((key, value)) = env {
                        cmd.env(key, value);
                    }
                    cmd.args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        input,
                        "-i",
                        "default",
                        "-ac",
                        "1",
                        "-ar",
                        "16000",
                        "-f",
                        "s16le",
                        "-",
                    ]);
                }
            }
            _ => return Err(format!("不支持的录音后端: {backend}").into()),
        }
        Ok(cmd)
    }

    #[cfg(not(target_os = "macos"))]
    fn pulse_server_is_explicit() -> bool {
        std::env::var_os("PULSE_SERVER")
            .is_some_and(|v| !v.as_encoded_bytes().iter().all(u8::is_ascii_whitespace))
    }

    /// Chooses ffmpeg's Linux input: a Pulse endpoint (plus the `PULSE_SERVER` to inject
    /// for it) or ALSA when none exists. A `PULSE_SERVER` the user set explicitly is left
    /// in the environment untouched, so it is never overridden by a discovered socket.
    #[cfg(not(target_os = "macos"))]
    fn ffmpeg_linux_input(
        pulse: Option<String>,
        alsa: bool,
        explicit_pulse: bool,
    ) -> Result<(&'static str, Option<(&'static str, String)>)> {
        let input = linux_input(pulse.as_deref(), alsa);
        let env = match (pulse, explicit_pulse) {
            (Some(server), false) => Some(("PULSE_SERVER", server)),
            _ => None,
        };
        Ok((input, env))
    }

    #[cfg(not(target_os = "macos"))]
    fn detect_linux_pulse_server() -> Option<String> {
        if let Ok(ps) = std::env::var("PULSE_SERVER")
            && !ps.trim().is_empty()
        {
            return Some(ps);
        }
        if Path::new("/mnt/wslg/PulseServer").exists() {
            return Some("unix:/mnt/wslg/PulseServer".into());
        }
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
            && !xdg.trim().is_empty()
        {
            return xdg_pulse_server(Path::new(&xdg));
        }
        None
    }

    /// The socket pipewire-pulse and PulseAudio both expose under `XDG_RUNTIME_DIR`.
    /// Only `pulse/native` speaks the Pulse protocol; the native `pipewire-0` socket
    /// does not and must never be handed to `ffmpeg -f pulse` as `PULSE_SERVER` (the
    /// handshake fails and, with a "server" detected, the ALSA fallback is skipped).
    #[cfg(not(target_os = "macos"))]
    fn xdg_pulse_server(xdg: &Path) -> Option<String> {
        let native = xdg.join("pulse").join("native");
        native
            .exists()
            .then(|| format!("unix:{}", native.display()))
    }

    #[cfg(not(target_os = "macos"))]
    fn linux_input(pulse: Option<&str>, alsa: bool) -> &'static str {
        if pulse.is_none() && alsa {
            "alsa"
        } else {
            "pulse"
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_input_allows_client_discovery() {
        assert_eq!(linux_input(None, false), "pulse");
        assert_eq!(linux_input(Some("tcp:server"), true), "pulse");
        assert_eq!(linux_input(None, true), "alsa");
    }

    #[cfg(not(target_os = "macos"))]
    fn has_linux_alsa_capture() -> bool {
        std::fs::read_to_string("/proc/asound/pcm")
            .map(|s| s.contains("capture"))
            .unwrap_or(false)
    }

    /// Fixture recorders (same shape as the Go twin `fakeRecorderScript`): `--help`
    /// prints the given usage before touching any sound server, raw invocations copy
    /// `pcm` to stdout, anything else prepends a container header like a recorder that
    /// was not asked for raw output. Every invocation is appended to `<dir>/<name>.log`.
    #[cfg(test)]
    mod fixtures {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        pub const PW_RECORD_NEW_HELP: &str = "pw-record [options] [<file>|-]\n  -a, --raw   RAW mode\n  --format   Sample format (default s16)\n";
        /// PipeWire 1.0.x / 1.2.x (Ubuntu 24.04, Ubuntu 25.04, Fedora 40-41, Debian 12).
        pub const PW_RECORD_OLD_HELP: &str = "pw-record [options] [<file>|-]\n  -R, --remote   Remote daemon name\n  --latency   Node latency\n  --format   Sample format (default s16)\n";

        pub fn temp_dir(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "lyon-voice-capture-{}-{}",
                std::process::id(),
                name
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// A deterministic ramp in little-endian mono S16: plain bytes on disk, no audio
        /// is played or captured.
        pub fn pcm_fixture(dir: &Path) -> (PathBuf, Vec<i16>) {
            let samples: Vec<i16> = (0..600).map(|i| (i * 37) as i16 - 1000).collect();
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            let path = dir.join("fixture.pcm");
            std::fs::write(&path, bytes).unwrap();
            (path, samples)
        }

        pub fn fake_recorder(dir: &Path, name: &str, help: &str, pcm: &Path) -> PathBuf {
            let log = dir.join(format!("{name}.log"));
            let script = format!(
                r#"#!/bin/sh
PATH=/usr/bin:/bin
printf '%s\n' "$0 $* | PULSE_SERVER=${{PULSE_SERVER-}}" >> "{}"
case " $* " in
  *" --help "*)
    printf '%s\n' "{help}"
    exit 0;;
esac
case " $* " in
  *" --raw "*|*" -t raw "*|*" --format=s16le "*|*" -f s16le "*)
    cat "{}"
    exit 0;;
esac
printf 'RIFFxxxxWAVEfmt '
cat "{}"
exit 1
"#,
                log.display(),
                pcm.display(),
                pcm.display()
            );
            let path = dir.join(name);
            std::fs::write(&path, script).unwrap();
            executable(&path);
            path
        }

        pub fn executable(path: &Path) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// The argv (and PULSE_SERVER) each invocation of `dir/name` received.
        pub fn invocations(dir: &Path, name: &str) -> Vec<String> {
            let prefix = format!("{}/{} ", dir.display(), name);
            std::fs::read_to_string(dir.join(format!("{name}.log")))
                .unwrap()
                .lines()
                .filter_map(|l| Some(l.strip_prefix(&prefix)?.to_owned()))
                .collect()
        }

        /// The production probe with a deadline generous enough to survive a test run on
        /// an oversubscribed machine; the fixtures answer `--help` immediately either way.
        pub fn raw_ok(exe: &Path) -> bool {
            pw_record_streams_raw_within(exe, Duration::from_secs(30))
        }
    }

    // LNX-P0-1: pw-record only streams raw PCM with --raw, and that flag exists solely
    // in PipeWire >= 1.4.0. An older build must be skipped rather than run with
    // (rejected) or without (WAV/AU header) the flag.
    #[test]
    fn pw_record_raw_probe_follows_advertised_options() {
        let dir = fixtures::temp_dir("probe");
        let (pcm, _) = fixtures::pcm_fixture(&dir);
        let new =
            fixtures::fake_recorder(&dir, "pw-record-new", fixtures::PW_RECORD_NEW_HELP, &pcm);
        let old =
            fixtures::fake_recorder(&dir, "pw-record-old", fixtures::PW_RECORD_OLD_HELP, &pcm);
        assert!(
            fixtures::raw_ok(&new),
            "pw-record advertising --raw must stream raw"
        );
        assert!(
            !fixtures::raw_ok(&old),
            "pw-record without --raw cannot stream raw"
        );
        assert!(!fixtures::raw_ok(&dir.join("missing")));
        // The probe may only ever ask for help: it must not start a recording.
        for line in fixtures::invocations(&dir, "pw-record-new") {
            assert!(line.starts_with("--help |"), "probe ran {line:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pw_record_raw_probe_gives_up_on_silent_help() {
        let dir = fixtures::temp_dir("silent");
        let stuck = dir.join("pw-record-stuck");
        std::fs::write(&stuck, "#!/bin/sh\nPATH=/usr/bin:/bin\nexec sleep 30\n").unwrap();
        fixtures::executable(&stuck);
        let started = Instant::now();
        assert!(!probe_help_lists_raw(&stuck, Duration::from_millis(100)));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "deadline was not enforced"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pick_capture_backend_skips_pw_record_without_raw() {
        let dir = fixtures::temp_dir("pick");
        let (pcm, _) = fixtures::pcm_fixture(&dir);
        let new =
            fixtures::fake_recorder(&dir, "pw-record-new", fixtures::PW_RECORD_NEW_HELP, &pcm);
        let old =
            fixtures::fake_recorder(&dir, "pw-record-old", fixtures::PW_RECORD_OLD_HELP, &pcm);
        let parecord = fixtures::fake_recorder(&dir, "parecord", "", &pcm);
        let linux = ["pw-record", "parecord", "arecord", "ffmpeg", "rec"];

        // Resolves exactly the given candidates, so the host's real recorders never interfere.
        fn only(names: Vec<(&'static str, PathBuf)>) -> impl Fn(&str) -> Option<PathBuf> {
            move |cand: &str| {
                names
                    .iter()
                    .find(|(n, _)| *n == cand)
                    .map(|(_, p)| p.clone())
            }
        }
        // New pw-record (PipeWire >= 1.4): preferred.
        assert_eq!(
            pick_capture_backend(
                &linux,
                only(vec![("pw-record", new.clone())]),
                fixtures::raw_ok
            ),
            Some("pw-record".into())
        );
        // Old pw-record (Ubuntu 24.04 & co): yields to the next usable recorder.
        assert_eq!(
            pick_capture_backend(
                &linux,
                only(vec![
                    ("pw-record", old.clone()),
                    ("parecord", parecord.clone())
                ]),
                fixtures::raw_ok
            ),
            Some("parecord".into())
        );
        // Old pw-record alone: no usable backend.
        assert_eq!(
            pick_capture_backend(
                &linux,
                only(vec![("pw-record", old.clone())]),
                fixtures::raw_ok
            ),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// LNX-P0-1 end to end: the chosen pw-record receives `--raw` and its stdout decodes
    /// to exactly the fixture bytes.
    #[test]
    fn recorder_command_pw_record_gets_raw_flag() {
        let dir = fixtures::temp_dir("raw-flag");
        let (pcm, samples) = fixtures::pcm_fixture(&dir);
        let exe = fixtures::fake_recorder(&dir, "pw-record", fixtures::PW_RECORD_NEW_HELP, &pcm);
        let mut cmd = recorder_command(&exe, "pw-record").unwrap();
        assert_eq!(
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            [
                "--raw",
                "--format",
                "s16",
                "--rate",
                "16000",
                "--channels",
                "1",
                "-"
            ]
        );
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let decoded: Vec<i16> = out
            .stdout
            .as_chunks::<2>().0.iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(decoded, samples, "stdout was not raw little-endian PCM16");
        let calls = fixtures::invocations(&dir, "pw-record");
        assert_eq!(
            calls.len(),
            1,
            "pw-record must be started exactly once: {calls:?}"
        );
        assert!(
            calls[0].starts_with("--raw --format s16 --rate 16000 --channels 1 - |"),
            "pw-record argv was {:?}",
            calls[0]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// LNX-P0-2: ffmpeg input selection. A discovered Pulse socket is injected as
    /// PULSE_SERVER, an explicit one is left alone, and without any Pulse endpoint the
    /// input falls back to ALSA.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn ffmpeg_linux_input_prefers_pulse_and_keeps_explicit_server() {
        let socket = Some("unix:/run/user/1000/pulse/native".to_owned());
        assert_eq!(
            ffmpeg_linux_input(socket.clone(), true, false).unwrap(),
            (
                "pulse",
                Some((
                    "PULSE_SERVER",
                    "unix:/run/user/1000/pulse/native".to_owned()
                ))
            )
        );
        assert_eq!(
            ffmpeg_linux_input(socket, true, true).unwrap(),
            ("pulse", None)
        );
        assert_eq!(
            ffmpeg_linux_input(None, true, false).unwrap(),
            ("alsa", None)
        );
        assert_eq!(
            ffmpeg_linux_input(None, false, false).unwrap(),
            ("pulse", None)
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn xdg_pulse_server_ignores_native_pipewire_socket() {
        let dir = fixtures::temp_dir("xdg");
        std::fs::create_dir_all(dir.join("pipewire-0")).unwrap();
        assert_eq!(
            xdg_pulse_server(&dir),
            None,
            "pipewire-0 is not a Pulse server"
        );
        std::fs::create_dir_all(dir.join("pulse").join("native")).unwrap();
        assert_eq!(
            xdg_pulse_server(&dir),
            Some(format!(
                "unix:{}",
                dir.join("pulse").join("native").display()
            ))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_loop(
        backend: &str,
        stop_flag: Arc<AtomicBool>,
        cancel_flag: Arc<AtomicBool>,
        vad_done: Arc<AtomicBool>,
            level_milli: Arc<AtomicU32>,
        elapsed_ms: Arc<AtomicU32>,
        samples: Arc<Mutex<Vec<i16>>>,
        vad_auto: bool,
        vad_silence_ms: u32,
        max_ms: u32,
    ) -> Result<()> {
        let mut child = spawn_recorder(backend)?;
        let mut stdout = child.stdout.take().ok_or("无法打开录音输出流")?;
        let started = Instant::now();
        let mut vad = VadTracker::new(vad_auto, vad_silence_ms);
        // 40 ms chunks = 640 samples = 1280 bytes
        let mut buf = [0u8; 1280];
        let mut leftover: Option<u8> = None;

        // Watchdog thread kills the recorder cleanly once stop_flag is set so blocking read returns immediately.
        let pid = child.id();
        let watch_stop = stop_flag.clone();
        let watch_done = Arc::new(AtomicBool::new(false));
        let watch_done2 = watch_done.clone();
        let _watchdog = std::thread::spawn(move || {
            while !watch_done2.load(Ordering::Relaxed) {
                if watch_stop.load(Ordering::Relaxed) {
                    unsafe {
                        let _ = libc::kill(pid as libc::pid_t, libc::SIGTERM);
                    }
                    std::thread::sleep(Duration::from_millis(80));
                    if !watch_done2.load(Ordering::Relaxed) {
                        unsafe {
                            let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        loop {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let ms = started.elapsed().as_millis() as u32;
            elapsed_ms.store(ms, Ordering::Relaxed);
            if ms >= max_ms {
                vad_done.store(true, Ordering::Relaxed);
                stop_flag.store(true, Ordering::SeqCst);
                break;
            }
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut chunk = Vec::with_capacity(n.div_ceil(2));
                    let mut idx = 0;
                    if let Some(lo) = leftover.take() {
                        chunk.push(i16::from_le_bytes([lo, buf[0]]));
                        idx = 1;
                    }
                    while idx + 1 < n {
                        chunk.push(i16::from_le_bytes([buf[idx], buf[idx + 1]]));
                        idx += 2;
                    }
                    if idx < n {
                        leftover = Some(buf[idx]);
                    }
                    let (rms, trigger) = vad.push(&chunk);
                    level_milli.store((rms * 1000.0).min(1000.0) as u32, Ordering::Relaxed);
                    if !cancel_flag.load(Ordering::Relaxed)
                        && let Ok(mut guard) = samples.lock()
                    {
                        guard.extend_from_slice(&chunk);
                    }
                    if trigger {
                        vad_done.store(true, Ordering::Relaxed);
                        stop_flag.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        watch_done.store(true, Ordering::SeqCst);
        let _ = child.kill();
        let out = child.wait_with_output();
        let has_samples = samples.lock().map(|g| !g.is_empty()).unwrap_or(false);
        if !has_samples && !cancel_flag.load(Ordering::Relaxed) {
            if let Ok(o) = out {
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                if !stderr.is_empty() {
                    let first = stderr.lines().next().unwrap_or(&stderr);
                    return Err(format!("麦克风采集失败（{backend}）：{first}").into());
                }
            }
            return Err("未采集到麦克风音频（请检查麦克风设备与系统录音权限，或使用 `/voice <音频文件>`）。".into());
        }
        Ok(())
    }
}

#[cfg(windows)]
mod platform_capture {
    use super::*;
    use super::winmm_capture::{
        BUF_BYTES, BUF_COUNT, CALLBACK_NULL, WAVE_MAPPER, WaveFormatEx, WaveHdr, WHDR_DONE,
        WinmmDriver,
    };
    use std::cell::UnsafeCell;
    use std::ffi::c_void;

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn waveInGetNumDevs() -> u32;
        fn waveInOpen(
            phwi: *mut *mut c_void,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveInPrepareHeader(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInUnprepareHeader(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInAddBuffer(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInStart(hwi: *mut c_void) -> u32;
        fn waveInReset(hwi: *mut c_void) -> u32;
        fn waveInClose(hwi: *mut c_void) -> u32;
    }

    pub fn probe_capture_backend() -> Option<String> {
        let count = unsafe { waveInGetNumDevs() };
        if count > 0 {
            Some("winmm".into())
        } else {
            None
        }
    }

    pub fn missing_capture_help() -> String {
        "Windows 未检测到可用麦克风输入设备（waveInGetNumDevs = 0）。请检查系统声音输入设置，或使用 `/voice <音频路径>` 转写本地文件。".into()
    }

    struct RealWinmm {
        hwi: *mut c_void,
        backing: Option<Vec<Box<UnsafeCell<[u8; BUF_BYTES]>>>>,
        hdrs: Option<Vec<Box<UnsafeCell<WaveHdr>>>>,
        hdr_size: u32,
        opened: bool,
        prepared: usize,
        any_added: bool,
        reset_ok: bool,
        closed: bool,
        started: Option<Instant>,
    }

    impl RealWinmm {
        fn new() -> Self {
            let backing: Vec<Box<UnsafeCell<[u8; BUF_BYTES]>>> = (0..BUF_COUNT)
                .map(|_| Box::new(UnsafeCell::new([0u8; BUF_BYTES])))
                .collect();
            let hdrs = backing
                .iter()
                .map(|buffer| {
                    Box::new(UnsafeCell::new(WaveHdr {
                        lp_data: buffer.get().cast::<u8>(),
                        dw_buffer_length: BUF_BYTES as u32,
                        dw_bytes_recorded: AtomicU32::new(0),
                        dw_user: 0,
                        dw_flags: AtomicU32::new(0),
                        dw_loops: 0,
                        lp_next: std::ptr::null_mut(),
                        reserved: 0,
                    }))
                })
                .collect();
            Self {
                hwi: std::ptr::null_mut(),
                backing: Some(backing),
                hdrs: Some(hdrs),
                hdr_size: std::mem::size_of::<WaveHdr>() as u32,
                opened: false,
                prepared: 0,
                any_added: false,
                reset_ok: false,
                closed: false,
                started: None,
            }
        }

        // The driver owns the headers while buffers are queued; hand it raw pointers
        // only after clearing completion fields through atomics, never a live &mut.
        fn hdr_ptr(&self, index: usize) -> *mut WaveHdr {
            self.hdrs
                .as_ref()
                .map(|headers| headers[index].get())
                .unwrap_or(std::ptr::null_mut())
        }
    }

    impl WinmmDriver for RealWinmm {
        fn open(&mut self, format: &WaveFormatEx) -> std::result::Result<(), u32> {
            let mut hwi: *mut c_void = std::ptr::null_mut();
            let rc = unsafe {
                waveInOpen(
                    &mut hwi,
                    WAVE_MAPPER,
                    format as *const WaveFormatEx,
                    0,
                    0,
                    CALLBACK_NULL,
                )
            };
            if rc != 0 {
                return Err(rc);
            }
            if hwi.is_null() {
                return Err(0);
            }
            self.hwi = hwi;
            self.opened = true;
            Ok(())
        }

        fn prepare(&mut self, index: usize) -> std::result::Result<(), u32> {
            let header = self.hdr_ptr(index);
            let rc = unsafe { waveInPrepareHeader(self.hwi, header, self.hdr_size) };
            if rc == 0 {
                self.prepared += 1;
                Ok(())
            } else {
                Err(rc)
            }
        }

        fn add_buffer(&mut self, index: usize) -> std::result::Result<(), u32> {
            let header = self.hdr_ptr(index);
            if header.is_null() {
                return Err(0);
            }
            unsafe {
                (*header).dw_bytes_recorded.store(0, Ordering::Release);
                let flags = (*header).dw_flags.load(Ordering::Acquire);
                (*header).dw_flags.store(flags & !WHDR_DONE, Ordering::Release);
            }
            let rc = unsafe { waveInAddBuffer(self.hwi, header, self.hdr_size) };
            if rc == 0 {
                self.any_added = true;
                Ok(())
            } else {
                Err(rc)
            }
        }

        fn start(&mut self) -> std::result::Result<(), u32> {
            let rc = unsafe { waveInStart(self.hwi) };
            if rc == 0 {
                self.started = Some(Instant::now());
                Ok(())
            } else {
                Err(rc)
            }
        }

        fn reset(&mut self) -> std::result::Result<(), u32> {
            let rc = unsafe { waveInReset(self.hwi) };
            if rc == 0 {
                self.reset_ok = true;
                Ok(())
            } else {
                Err(rc)
            }
        }

        fn unprepare(&mut self, index: usize) -> std::result::Result<(), u32> {
            let header = self.hdr_ptr(index);
            let rc = unsafe { waveInUnprepareHeader(self.hwi, header, self.hdr_size) };
            if rc == 0 {
                self.prepared = self.prepared.saturating_sub(1);
                Ok(())
            } else {
                Err(rc)
            }
        }

        fn close(&mut self) -> std::result::Result<(), u32> {
            if self.hwi.is_null() {
                self.closed = true;
                return Ok(());
            }
            let rc = unsafe { waveInClose(self.hwi) };
            if rc == 0 {
                self.hwi = std::ptr::null_mut();
                self.closed = true;
                Ok(())
            } else {
                Err(rc)
            }
        }

        fn completed(&mut self, index: usize, out: &mut [u8]) -> Option<usize> {
            if self.hwi.is_null() || index >= BUF_COUNT {
                return None;
            }
            let headers = self.hdrs.as_ref()?;
            let header = headers[index].get();
            if unsafe { (*header).dw_flags.load(Ordering::Acquire) } & WHDR_DONE == 0 {
                return None;
            }
            let recorded =
                unsafe { (*header).dw_bytes_recorded.load(Ordering::Acquire) } as usize;
            let valid = recorded.min(BUF_BYTES).min(out.len());
            let backing = self.backing.as_ref()?;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    backing[index].get().cast::<u8>(),
                    out.as_mut_ptr(),
                    valid,
                );
            }
            Some(recorded)
        }

        fn sleep(&mut self, duration: Duration) {
            std::thread::sleep(duration);
        }

        fn elapsed_ms(&mut self) -> u32 {
            self.started
                .map(|started| started.elapsed().as_millis() as u32)
                .unwrap_or(0)
        }
    }

    impl Drop for RealWinmm {
        fn drop(&mut self) {
            // If WinMM never released the headers, freeing their memory could let the
            // driver write into freed buffers. Leak the allocations deliberately.
            let safe_to_free = !self.opened
                || (self.closed
                    && self.prepared == 0
                    && (!self.any_added || self.reset_ok));
            if !safe_to_free {
                if let Some(headers) = self.hdrs.take() {
                    std::mem::forget(headers);
                }
                if let Some(backing) = self.backing.take() {
                    std::mem::forget(backing);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_loop(
        _backend: &str,
        stop_flag: Arc<AtomicBool>,
        cancel_flag: Arc<AtomicBool>,
        vad_done: Arc<AtomicBool>,
        level_milli: Arc<AtomicU32>,
        elapsed_ms: Arc<AtomicU32>,
        samples: Arc<Mutex<Vec<i16>>>,
        vad_auto: bool,
        vad_silence_ms: u32,
        max_ms: u32,
    ) -> Result<()> {
        let mut driver = RealWinmm::new();
        winmm_capture::record_capture(
            &mut driver,
            &stop_flag,
            &cancel_flag,
            &vad_done,
            &level_milli,
            &elapsed_ms,
            &samples,
            vad_auto,
            vad_silence_ms,
            max_ms,
        )
        .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
    }
}
// Stage 4 & 5: Multi-Backend Multilingual STT, Hallucination Guard & Polish
// ============================================================================

#[derive(Clone, Debug)]
pub struct TranscriptionResult {
    pub text: String,
    #[allow(dead_code)]
    pub raw_text: String,
    pub detected_language: String,
    #[allow(dead_code)]
    pub backend_used: String,
    pub audio_ms: u32,
    pub stt_ms: u32,
    pub polished: bool,
    /// Diagnostic about speech that could not be recognized (`〔有 N 句未能识别〕`),
    /// kept apart from `text` so that it is shown but never submitted or spoken
    /// as if it were dictation. `None` when everything was recognized.
    pub notice: Option<String>,
}

/// Filters common Whisper silence hallucinations and degenerate repetition loops across languages.
pub fn filter_hallucination(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let norm = text
        .to_ascii_lowercase()
        .trim_matches(|c: char| {
            c.is_ascii_punctuation() || c.is_whitespace() || "。！？，、…·「」【】".contains(c)
        })
        .to_owned();
    if norm.is_empty() {
        return None;
    }
    const HALLUCINATIONS: &[&str] = &[
        "thank you",
        "thank you for watching",
        "thanks for watching",
        "please subscribe",
        "subtitles by",
        "captions by",
        "amara.org",
        "you",
        "bye",
        "谢谢观看本视频",
        "感谢观看本视频",
        "谢谢观看本期视频",
        "感谢观看本期视频",
        "谢谢观看",
        "感谢观看",
        "感谢收看",
        "请不吝点赞",
        "字幕由",
        "字幕提供",
        "中文字幕",
        "ご視聴ありがとうございました",
        "チャンネル登録",
        "시청해 주셔서 감사합니다",
        "sous-titres réalisés",
        "untertitel von",
        "subtítulos realizados",
    ];
    let mut sentences = norm
        .split(['.', '!', '?', '。', '！', '？'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .peekable();
    if HALLUCINATIONS.contains(&norm.as_str())
        || (sentences.peek().is_some() && sentences.all(|part| HALLUCINATIONS.contains(&part)))
        || ["subtitles by ", "captions by ", "字幕由", "字幕提供", "チャンネル登録",
            "sous-titres réalisés ", "untertitel von ", "subtítulos realizados "]
            .iter().any(|prefix| norm.starts_with(prefix))
    {
        return None;
    }
    // Reject degenerate 5x repeated identical token/phrase loops (e.g. "谢谢 谢谢 谢谢 谢谢 谢谢")
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() >= 5 && words.iter().all(|&w| w == words[0]) {
        return None;
    }
    Some(text.to_owned())
}

fn detect_audio_mime(path: &Path) -> (&'static str, &'static str) {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "wav" => ("audio.wav", "audio/wav"),
        "mp3" => ("audio.mp3", "audio/mpeg"),
        "m4a" | "mp4" => ("audio.m4a", "audio/mp4"),
        "ogg" | "opus" => ("audio.ogg", "audio/ogg"),
        "flac" => ("audio.flac", "audio/flac"),
        "webm" => ("audio.webm", "audio/webm"),
        _ => ("audio.wav", "audio/wav"),
    }
}

/// Loads an audio file from disk; if it is a 16-bit PCM WAV we can inspect/condition it,
/// otherwise passes the bounded raw bytes directly (or converts via ffmpeg if available).
pub fn load_audio_file(path: &Path) -> Result<(Vec<u8>, &'static str, &'static str, u32)> {
    let meta = std::fs::metadata(path)?;
    if meta.len() as usize > MAX_AUDIO_BYTES {
        return Err(format!(
            "音频文件过大（超过 {} MiB 上限）。",
            MAX_AUDIO_BYTES / (1024 * 1024)
        )
        .into());
    }
    let (fname, mime) = detect_audio_mime(path);
    let data = std::fs::read(path)?;
    if data.is_empty() {
        return Err("音频文件为空。".into());
    }
    // Estimate WAV duration from the format and data chunks, wherever they sit.
    let est_ms = match wav_format(&data) {
        Some(fmt) => {
            let byte_rate = u64::from(fmt.sample_rate) * u64::from(fmt.channels.max(1)) * u64::from(fmt.bits_per_sample / 8).max(1);
            ((fmt.data.len() as u64 * 1000) / byte_rate) as u32
        }
        None => 0,
    };
    Ok((data, fname, mime, est_ms))
}

// ============================================================================
// Native Compact Local Voice Runtime & Model Manager (sherpa-onnx + SenseVoice/Whisper)
// ============================================================================

const SHERPA_RELEASE_TAG: &str = "v2.0.4";

fn runtime_archive_for_host() -> Option<(&'static str, &'static str)> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some((
            "sherpa-onnx-v2.0.4-linux-x64-shared-no-tts.tar.bz2",
            "sherpa-onnx-v2.0.4-linux-x64-shared-no-tts",
        ))
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Some((
            "sherpa-onnx-v2.0.4-linux-aarch64-shared-cpu.tar.bz2",
            "sherpa-onnx-v2.0.4-linux-aarch64-shared-cpu",
        ))
    }
    #[cfg(target_os = "macos")]
    {
        Some((
            "sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts.tar.bz2",
            "sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts",
        ))
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some((
            "sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts.tar.bz2",
            "sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts",
        ))
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        target_os = "macos",
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    {
        None
    }
}

/// Shared launch-path planning for Sherpa's C++ entry points. On Windows the
/// runtime's `main(argv)` receives ANSI arguments, so every model/tokens/WAV
/// argument must be ASCII while the child working directory keeps the native
/// Unicode path (CreateProcessW current_dir). No 8.3 short names are consulted.
pub(crate) mod sherpa_launch {
    use std::path::{Component, Path, PathBuf};

    #[derive(Debug, Clone, PartialEq, Eq)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) struct SherpaLaunchPlan {
        pub cwd: PathBuf,
        pub relative: Vec<String>,
    }

    pub(crate) fn resolve_native_path(path: &Path) -> std::result::Result<PathBuf, String> {
        let absolute = std::path::absolute(path)
            .map_err(|error| format!("无法解析绝对路径 {}：{error}", path.display()))?;
        if !cfg!(windows) {
            return Ok(absolute);
        }
        let mut clean: Vec<Component<'_>> = Vec::new();
        for component in absolute.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    if matches!(clean.last(), Some(Component::Normal(_))) {
                        clean.pop();
                    } else if !matches!(
                        clean.last(),
                        Some(Component::RootDir | Component::Prefix(_))
                    ) {
                        clean.push(component);
                    }
                }
                _ => clean.push(component),
            }
        }
        let mut resolved = PathBuf::new();
        for component in clean {
            resolved.push(component.as_os_str());
        }
        Ok(resolved)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn relative_ascii(from: &Path, to: &Path) -> Option<String> {
        let from_components: Vec<Component<'_>> = from.components().collect();
        let to_components: Vec<Component<'_>> = to.components().collect();
        let mut common = 0;
        while common < from_components.len()
            && common < to_components.len()
            && from_components[common] == to_components[common]
        {
            common += 1;
        }
        if common == 0 {
            return None;
        }
        // Moving up from the working directory only needs `..`; the skipped
        // directory names may be Unicode because they never enter argv.
        for component in &from_components[common..] {
            if !matches!(component, Component::Normal(_)) {
                return None;
            }
        }
        let mut parts: Vec<String> = Vec::new();
        for _ in &from_components[common..] {
            parts.push("..".into());
        }
        for component in &to_components[common..] {
            let Component::Normal(name) = component else {
                return None;
            };
            let text = name.to_str()?;
            if text.is_empty() || !text.is_ascii() {
                return None;
            }
            parts.push(text.to_owned());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("/"))
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn common_ancestor(paths: &[PathBuf]) -> Option<PathBuf> {
        let first = paths.first()?;
        let mut common: Vec<Component<'_>> = first.components().collect();
        for path in &paths[1..] {
            let components: Vec<Component<'_>> = path.components().collect();
            let mut same = 0;
            while same < common.len()
                && same < components.len()
                && common[same] == components[same]
            {
                same += 1;
            }
            common.truncate(same);
        }
        if common.is_empty() {
            return None;
        }
        let mut ancestor = PathBuf::new();
        for component in common {
            ancestor.push(component.as_os_str());
        }
        Some(ancestor)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn plan_sherpa_launch(
        targets: &[&Path],
        extra_cwd_candidates: &[&Path],
    ) -> std::result::Result<SherpaLaunchPlan, String> {
        if targets.is_empty() {
            return Err("原生语音引擎启动计划缺少文件参数".into());
        }
        let resolved = targets
            .iter()
            .map(|path| resolve_native_path(path))
            .collect::<std::result::Result<Vec<PathBuf>, String>>()?;
        let mut candidates = Vec::new();
        for target in &resolved {
            if let Some(parent) = target.parent() {
                push_unique(&mut candidates, parent.to_path_buf());
            }
        }
        for extra in extra_cwd_candidates {
            push_unique(&mut candidates, resolve_native_path(extra)?);
        }
        if let Some(ancestor) = common_ancestor(&resolved) {
            push_unique(&mut candidates, ancestor);
        }
        let mut rejected = Vec::new();
        for candidate in candidates {
            if !candidate.is_dir() {
                rejected.push(format!("{}（不是目录）", candidate.display()));
                continue;
            }
            let mut relative = Vec::with_capacity(resolved.len());
            let mut ok = true;
            for target in &resolved {
                match relative_ascii(&candidate, target) {
                    Some(path) => relative.push(path),
                    None => {
                        rejected.push(format!(
                            "{} 相对 {} 含非 ASCII 分量或不在同一根目录",
                            target.display(),
                            candidate.display()
                        ));
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return Ok(SherpaLaunchPlan {
                    cwd: candidate,
                    relative,
                });
            }
        }
        Err(format!(
            "无法为原生语音引擎构造纯 ASCII 相对参数路径（不依赖 8.3 短名或 ANSI 转换）：{}",
            rejected.join("; ")
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn test_root(tag: &str) -> PathBuf {
            let root = std::env::temp_dir().join(format!(
                "lyon-sherpa-plan-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            root
        }

        #[test]
        fn win_p1_16_planner_uses_unicode_cwd_and_ascii_relative_paths() {
            let root = test_root("unicode");
            let voice = root.join("张三 with space").join("voice");
            let model_dir = voice.join("models").join("sensevoice-small");
            std::fs::create_dir_all(&model_dir).unwrap();
            let model = model_dir.join("model.int8.onnx");
            let tokens = model_dir.join("tokens.txt");
            let wav = voice.join(".lyon-recording-1.wav");
            std::fs::write(&model, b"m").unwrap();
            std::fs::write(&tokens, b"t").unwrap();
            std::fs::write(&wav, b"w").unwrap();

            let plan = plan_sherpa_launch(&[&model, &tokens, &wav], &[]).unwrap();
            assert!(plan.cwd.ends_with("sensevoice-small"));
            assert!(plan.cwd.to_string_lossy().contains("张三 with space"));
            assert_eq!(
                plan.relative,
                [
                    "model.int8.onnx".to_owned(),
                    "tokens.txt".to_owned(),
                    "../../.lyon-recording-1.wav".to_owned()
                ]
            );
            assert!(plan.relative.iter().all(|arg| arg.is_ascii()));
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn win_p1_16_planner_fails_explicitly_when_both_roots_need_non_ascii_names() {
            let root = test_root("nonascii");
            let model_dir = root.join("模型目录");
            let wav_dir = root.join("临时目录");
            std::fs::create_dir_all(&model_dir).unwrap();
            std::fs::create_dir_all(&wav_dir).unwrap();
            let model = model_dir.join("model.int8.onnx");
            let wav = wav_dir.join("record.wav");
            std::fs::write(&model, b"m").unwrap();
            std::fs::write(&wav, b"w").unwrap();

            let error = plan_sherpa_launch(&[&model, &wav], &[]).unwrap_err();
            assert!(error.contains("ASCII"), "{error}");
            assert!(error.contains("8.3"), "{error}");
            assert!(error.contains("ANSI"), "{error}");

            // A writable private directory inside the model dir would still work:
            // moving up out of a Unicode cwd only needs `..`.
            let local_wav = root.join("临时目录").join("记录.wav");
            assert!(plan_sherpa_launch(&[&model, &local_wav], &[]).is_err());
            let inside = model_dir.join("record.wav");
            std::fs::write(&inside, b"w").unwrap();
            let plan = plan_sherpa_launch(&[&model, &inside], &[]).unwrap();
            assert_eq!(plan.cwd, model_dir);
            assert_eq!(plan.relative, ["model.int8.onnx", "record.wav"]);
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn win_p1_16_relative_paths_resolve_before_planning() {
            let root = test_root("relative");
            let model_dir = root.join("models").join("sensevoice-small");
            std::fs::create_dir_all(&model_dir).unwrap();
            let model = model_dir.join("model.onnx");
            let tokens = model_dir.join("tokens.txt");
            std::fs::write(&model, b"m").unwrap();
            std::fs::write(&tokens, b"t").unwrap();

            let resolved = resolve_native_path(Path::new("some/../relative/model.onnx")).unwrap();
            assert!(resolved.is_absolute());
            #[cfg(windows)]
            assert_eq!(
                resolved,
                std::env::current_dir().unwrap().join("relative/model.onnx")
            );
            #[cfg(not(windows))]
            assert_eq!(
                resolved,
                std::path::absolute(Path::new("some/../relative/model.onnx")).unwrap()
            );

            #[cfg(windows)]
            {
                let cwd = std::env::current_dir().unwrap();
                let depth = cwd
                    .components()
                    .filter(|component| matches!(component, Component::Normal(_)))
                    .count();
                let mut relative = PathBuf::new();
                for _ in 0..depth {
                    relative.push("..");
                }
                let absolute_model = std::path::absolute(&model).unwrap();
                let stripped = absolute_model.strip_prefix("/").unwrap();
                relative.push(stripped);
                let plan = plan_sherpa_launch(&[&relative, &tokens], &[]).unwrap();
                assert_eq!(plan.cwd, model_dir);
                assert_eq!(plan.relative, ["model.onnx", "tokens.txt"]);
            }
            let _ = std::fs::remove_dir_all(&root);
        }

        #[cfg(unix)]
        #[test]
        fn win_p1_16_unix_resolve_preserves_symlink_parent_component() {
            let root = test_root("symlink");
            let actual = root.join("actual");
            let selected = root.join("selected");
            std::fs::create_dir_all(actual.join("deep")).unwrap();
            std::fs::create_dir_all(&selected).unwrap();
            let validated = actual.join("model.onnx");
            let shadow = selected.join("model.onnx");
            std::fs::write(&validated, b"validated-model").unwrap();
            std::fs::write(&shadow, b"shadow-model").unwrap();
            std::os::unix::fs::symlink(actual.join("deep"), selected.join("link")).unwrap();

            let path = selected.join("link").join("..").join("model.onnx");
            let resolved = resolve_native_path(&path).unwrap();
            assert!(resolved.is_absolute());
            assert_eq!(resolved, std::path::absolute(&path).unwrap());
            assert!(
                resolved.to_string_lossy().contains("link/.."),
                "lexical parent collapse would bypass the symlink: {}",
                resolved.display()
            );
            assert_ne!(resolved, shadow, "the shadow model must not be selected");
            assert_eq!(std::fs::read(&resolved).unwrap(), b"validated-model");
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

pub fn sherpa_bin_path() -> Option<(PathBuf, PathBuf)> {
    sherpa_bin_in(&voice_data_dir_checked().ok()?.join("runtime"))
}

/// The desktop hosts the runtime archives are built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Host {
    Linux,
    MacOs,
    Windows,
}

fn host() -> Host {
    if cfg!(windows) {
        Host::Windows
    } else if cfg!(target_os = "macos") {
        Host::MacOs
    } else {
        Host::Linux
    }
}

impl Host {
    /// The `sherpa-onnx-offline` executable's name in this host's archive.
    fn exe(self) -> &'static str {
        match self {
            Host::Windows => "sherpa-onnx-offline.exe",
            _ => "sherpa-onnx-offline",
        }
    }

    /// Whether `name`, already lower case, is a shared library of this host's
    /// release: `.so` (with its version suffix) on Linux, `.dylib` on macOS,
    /// `.dll` on Windows.
    fn is_library(self, name: &str) -> bool {
        match self {
            Host::Linux => name.contains(".so"),
            Host::MacOs => name.ends_with(".dylib"),
            Host::Windows => name.ends_with(".dll"),
        }
    }

    /// Whether `place` holds the shared libraries a Unix release needs from
    /// there: onnxruntime and the sherpa-onnx API library of the host's format,
    /// each with bytes. Windows checks the exact `onnxruntime.dll` in
    /// [`runtime_complete_for`], where the loader's search order matters.
    fn has_dependencies(self, place: &Path) -> bool {
        let library = |needle: &'static str| {
            nonempty_entry(place, move |name| {
                self.is_library(name) && name.contains(needle)
            })
        };
        library("onnxruntime") && library("sherpa-onnx")
    }
}

/// The `sherpa-onnx-offline` executable below `base`, with the `lib` directory beside it.
fn sherpa_bin_in(base: &Path) -> Option<(PathBuf, PathBuf)> {
    runtime_dir_in(base).map(|dir| (dir.join("bin").join(host().exe()), dir.join("lib")))
}

/// The directory below `base` that holds a complete `sherpa-onnx-offline` for
/// the host the installer runs on: `base` itself or one of its children.
fn runtime_dir_in(base: &Path) -> Option<PathBuf> {
    runtime_dir_in_for(base, host())
}

/// The directory below `base` that holds a complete `sherpa-onnx-offline` for
/// `host`: `base` itself or one of its children.
fn runtime_dir_in_for(base: &Path, host: Host) -> Option<PathBuf> {
    std::iter::once(base.to_path_buf())
        .chain(
            std::fs::read_dir(base)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path()),
        )
        .find(|dir| runtime_complete_for(dir, host))
}

/// Whether `dir` holds `host`'s executable and, for every dependency the
/// loader needs from that host's release layout, a non-empty file where the
/// loader looks (in `bin`, the executable's directory, or in `lib`, which the
/// launcher puts on `PATH`): a stub, a half-unpacked archive or another
/// platform's libraries is not installed. `bin` and `lib` themselves must be
/// real directories: a linked one is never followed, whatever it points at.
fn runtime_complete_for(dir: &Path, host: Host) -> bool {
    if !is_real_directory(dir) {
        return false;
    }
    let bin = dir.join("bin");
    let lib = dir.join("lib");
    if !is_real_directory(&bin) || !nonempty_file(&bin.join(host.exe())) {
        return false;
    }
    if host == Host::Windows {
        // The loader takes bin/onnxruntime.dll from the executable's own directory
        // before anything on PATH, so a copy that is present but empty shadows a
        // valid lib/onnxruntime.dll: lib is only accepted when bin has no copy.
        let beside = bin.join("onnxruntime.dll");
        return if std::fs::symlink_metadata(&beside).is_ok() {
            nonempty_file(&beside)
        } else {
            is_real_directory(&lib) && nonempty_file(&lib.join("onnxruntime.dll"))
        };
    }
    [bin, lib]
        .iter()
        .any(|place| is_real_directory(place) && host.has_dependencies(place))
}

/// `path` is itself a regular file with bytes in it. The link is never followed:
/// a symbolic link — even one pointing at a real file — is not a payload file.
fn nonempty_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type().is_file() && meta.len() > 0
    })
}

/// Whether `dir` directly holds a non-empty file whose lower-case name passes `wanted`.
fn nonempty_entry(dir: &Path, wanted: impl Fn(&str) -> bool) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            wanted(&name)
                && entry
                    // The link is never followed: only the entry itself counts.
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
                && std::fs::symlink_metadata(entry.path()).is_ok_and(|meta| meta.file_type().is_file())
        })
}

pub fn native_model_dir(id: &str) -> Option<PathBuf> {
    let spec = find_native_spec(id)?;
    let models_root = voice_data_dir_checked().ok()?.join("models");
    [
        models_root.join(spec.id),
        models_root.join(spec.extracted_dir),
    ]
    .into_iter()
    .find(|cand| is_real_directory(cand) && has_native_model_files(cand, spec.kind))
}

/// The SenseVoice INT8 model file in `dir`, when it has bytes. The fixed
/// requirement is the INT8 model: the FP `model.onnx` is never used as a
/// fallback, so a directory holding only the FP model is not a usable model.
pub(crate) fn sense_voice_model_file(dir: &Path) -> Option<PathBuf> {
    let path = dir.join("model.int8.onnx");
    nonempty_file(&path).then_some(path)
}

/// The SenseVoice tokens file in `dir`, when it has bytes.
pub(crate) fn sense_voice_tokens_file(dir: &Path) -> Option<PathBuf> {
    let tokens = dir.join("tokens.txt");
    nonempty_file(&tokens).then_some(tokens)
}

/// The Whisper encoder, decoder and tokens files in `dir`, each with bytes: a
/// non-empty INT8 encoder or decoder wins, and an empty file never wins.
pub(crate) fn whisper_model_files(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
    fn pick(dir: &Path, wanted: impl Fn(&str) -> bool) -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let Some(name) = path.file_name() else {
                    return false;
                };
                let name = name.to_string_lossy().to_ascii_lowercase();
                wanted(&name) && nonempty_file(path)
            })
            .collect();
        // A non-empty INT8 file wins; then by name, so the choice is stable.
        candidates.sort_by_cached_key(|path| {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            (!name.contains("int8"), name)
        });
        candidates.into_iter().next()
    }
    let enc = pick(dir, |name| {
        name.contains("encoder") && name.ends_with(".onnx")
    })?;
    let dec = pick(dir, |name| {
        name.contains("decoder") && name.ends_with(".onnx")
    })?;
    let tok = pick(dir, |name| name.contains("tokens"))?;
    Some((enc, dec, tok))
}

/// The files `sherpa-onnx-offline` needs for `kind`, chosen by the same
/// non-empty selectors inference uses: a SenseVoice model and its tokens, or a
/// Whisper encoder, decoder and tokens.
fn has_native_model_files(dir: &Path, kind: &str) -> bool {
    if !is_real_directory(dir) {
        return false;
    }
    if kind == "sensevoice" {
        sense_voice_model_file(dir).is_some() && sense_voice_tokens_file(dir).is_some()
    } else {
        whisper_model_files(dir).is_some()
    }
}

/// The directory below `unpacked` that holds `spec`'s files: the one the archive is named for, else any child.
fn model_dir_in(unpacked: &Path, spec: &NativeModelSpec) -> Option<PathBuf> {
    let named = unpacked.join(spec.extracted_dir);
    if has_native_model_files(&named, spec.kind) {
        return Some(named);
    }
    std::fs::read_dir(unpacked)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|dir| is_real_directory(dir) && has_native_model_files(dir, spec.kind))
}

/// Whether `path` is a directory and not a link to one: the payload directories
/// are unpacked by [`unpack`], which never creates links, so a link here is an
/// archive trying to have its contents recognised somewhere else.
fn is_real_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
}

/// The one native model Lyon uses, whatever a legacy config or language says.
pub fn preferred_native_model_id(cfg: &VoiceConfig) -> &'static str {
    let _ = cfg;
    BUILTIN_MODEL_ID
}

// ---------------------------------------------------------------------------
// Fetching the runtime and the models: which source goes first, and failover
// ---------------------------------------------------------------------------

/// What one source's attempt returns: `Err` carries what the user should read.
type Attempt<T> = std::result::Result<T, String>;

/// A source may take this long to connect, this long in all, and this long
/// without delivering anything: a source that neither fails nor finishes is
/// the hang the user sees.
const CONNECT: Duration = Duration::from_secs(12);
const STALL: Duration = Duration::from_secs(60);
const TOTAL: Duration = Duration::from_secs(600);
/// Unpacking the largest model takes a while, but not forever.
const UNPACK: Duration = Duration::from_secs(300);
/// Above every published archive: a source that sends more is not sending the archive.
const ARCHIVE_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
/// Above every published archive once expanded: a stream that keeps expanding
/// past this is a decompression bomb, not a payload.
const UNPACKED_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
/// A real release has a few hundred entries below a modest path depth.
const MAX_MEMBER_COUNT: usize = 20_000;
const MAX_MEMBER_PATH_LEN: usize = 4096;
/// The time zones of mainland China.
const MAINLAND_ZONES: &[&str] = &[
    "Asia/Shanghai",
    "Asia/Urumqi",
    "Asia/Kashgar",
    "Asia/Chongqing",
    "Asia/Harbin",
];

/// The bounds one installation runs under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    connect: Duration,
    stall: Duration,
    total: Duration,
    unpack: Duration,
    unpacked_limit: u64,
    member_limit: usize,
}

const LIMITS: Limits = Limits {
    connect: CONNECT,
    stall: STALL,
    total: TOTAL,
    unpack: UNPACK,
    unpacked_limit: UNPACKED_LIMIT,
    member_limit: MAX_MEMBER_COUNT,
};

/// Where the user seems to be, which decides whether Gitee or GitHub is tried first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Region {
    Mainland,
    Overseas,
}

/// Local hints to the region: `true` for mainland China, `None` where a hint says nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RegionHints {
    /// The Windows "Country or region" setting.
    geo: Option<bool>,
    /// The territory of the Windows user locale, the `CN` of `zh-CN`.
    locale: Option<bool>,
    /// The territory of the POSIX locale: `LC_ALL`, then `LC_MESSAGES`, then `LANG`.
    posix: Option<bool>,
    /// The system time zone.
    zone: Option<bool>,
    /// Whether the UI language is Simplified Chinese. It is the default for everyone,
    /// so it only decides when no other hint does.
    ui_chinese: bool,
}

/// The first hint that says anything decides; the UI language is the last resort.
fn region_from(hints: &RegionHints) -> Region {
    let mainland = [hints.geo, hints.locale, hints.posix, hints.zone]
        .into_iter()
        .flatten()
        .next()
        .unwrap_or(hints.ui_chinese);
    if mainland {
        Region::Mainland
    } else {
        Region::Overseas
    }
}

/// The territory of a locale name: the last two-letter part of `zh_CN.UTF-8`,
/// `zh-CN` or `sr-Latn-RS`, and nothing for `C`, `zh` or `zh-Hans`.
fn territory(locale: &str) -> Option<&str> {
    let name = locale.split(['.', '@']).next()?;
    let (language, territory) = name.rsplit_once(['_', '-'])?;
    (!language.is_empty()
        && territory.len() == 2
        && territory.bytes().all(|b| b.is_ascii_alphabetic()))
    .then_some(territory)
}

/// The user's home region and locale as Windows names them, such as `CN` and `zh-CN`.
#[cfg(windows)]
mod win_names {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultGeoName(name: *mut u16, count: i32) -> i32;
        fn GetUserDefaultLocaleName(name: *mut u16, count: i32) -> i32;
    }

    fn wide(read: unsafe extern "system" fn(*mut u16, i32) -> i32) -> Option<String> {
        let mut buffer = [0u16; 85];
        // SAFETY: the buffer is as long as it is said to be and outlives the call.
        let len =
            usize::try_from(unsafe { read(buffer.as_mut_ptr(), buffer.len() as i32) }).ok()?;
        (len > 1).then(|| String::from_utf16_lossy(&buffer[..len - 1]))
    }

    pub(super) fn names() -> (Option<String>, Option<String>) {
        (wide(GetUserDefaultGeoName), wide(GetUserDefaultLocaleName))
    }
}

#[cfg(windows)]
fn windows_names() -> (Option<String>, Option<String>) {
    win_names::names()
}

#[cfg(not(windows))]
fn windows_names() -> (Option<String>, Option<String>) {
    (None, None)
}

/// The system time zone: `TZ` when it names one, else what the OS is set to.
fn system_zone() -> Option<String> {
    if let Some(zone) = std::env::var("TZ")
        .ok()
        .filter(|z| z.contains('/') && !z.starts_with(':'))
    {
        return Some(zone);
    }
    system_zone_file()
}

#[cfg(unix)]
fn system_zone_file() -> Option<String> {
    if let Ok(name) = std::fs::read_to_string("/etc/timezone") {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    let link = std::fs::read_link("/etc/localtime").ok()?;
    Some(
        link.to_string_lossy()
            .rsplit_once("zoneinfo/")?
            .1
            .to_owned(),
    )
}

#[cfg(not(unix))]
fn system_zone_file() -> Option<String> {
    None
}

/// The user's region from local hints only, in the order [`RegionHints`] lists
/// them. Nothing is asked of the network.
fn region() -> Region {
    let (geo, locale) = windows_names();
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let zone = system_zone();
    region_from(&RegionHints {
        geo: geo.as_deref().map(|g| g.eq_ignore_ascii_case("CN")),
        locale: locale
            .as_deref()
            .and_then(territory)
            .map(|t| t.eq_ignore_ascii_case("CN")),
        posix: ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|name| env(name))
            .as_deref()
            .and_then(territory)
            .map(|t| t.eq_ignore_ascii_case("CN")),
        zone: zone.as_deref().map(|z| MAINLAND_ZONES.contains(&z)),
        ui_chinese: crate::i18n::current() == crate::i18n::Lang::ZhCn,
    })
}

/// The user's explicit choices of where voice files come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Settings {
    /// `LYON_VOICE_MIRROR`: a trusted root tried before every default, at `<root>/<archive>`.
    mirror: Option<String>,
    /// `LYON_VOICE_SKIP_GITEE=1`: Gitee is never tried.
    skip_gitee: bool,
}

/// Reads the choices from `LYON_VOICE_MIRROR` and `LYON_VOICE_SKIP_GITEE`.
fn settings_from(mirror: Option<String>, skip_gitee: Option<String>) -> Settings {
    Settings {
        mirror: mirror
            .map(|m| m.trim().trim_end_matches('/').to_owned())
            .filter(|m| !m.is_empty()),
        skip_gitee: skip_gitee.is_some_and(|v| v == "1"),
    }
}

fn settings() -> Settings {
    settings_from(
        std::env::var("LYON_VOICE_MIRROR").ok(),
        std::env::var("LYON_VOICE_SKIP_GITEE").ok(),
    )
}

/// One place an archive is fetched from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    /// The user's `LYON_VOICE_MIRROR`.
    Mirror(String),
    /// The project's Gitee branch [`VOICE_MODELS_TAG`] of `repo`, read with git.
    Gitee { repo: String },
    /// The project's GitHub release [`VOICE_GITHUB_REPO`] at [`VOICE_MODELS_TAG`].
    ProjectRelease,
    /// The upstream sherpa-onnx release.
    Upstream(String),
}

impl Source {
    /// How the user knows the source. A mirror is named by its origin only:
    /// no credentials, path or query.
    fn label(&self) -> String {
        match self {
            Source::Mirror(root) => format!("镜像 {}", origin(root)),
            Source::Gitee { .. } => "Gitee".to_owned(),
            Source::ProjectRelease => "GitHub 项目发布".to_owned(),
            Source::Upstream(_) => "GitHub 上游发布".to_owned(),
        }
    }
}

/// The project's GitHub release URL for `archive`.
fn project_url(archive: &str) -> String {
    format!("https://github.com/{VOICE_GITHUB_REPO}/releases/download/{VOICE_MODELS_TAG}/{archive}")
}

/// Where to try the archive, best first: the user's mirror; then the two default
/// channels, Gitee first in mainland China and GitHub first elsewhere, with
/// Gitee left out when `LYON_VOICE_SKIP_GITEE=1`; then the upstream release,
/// which is only reached once both channels have failed.
fn sources(settings: &Settings, region: Region, upstream: Option<String>) -> Vec<Source> {
    let mut sources = Vec::new();
    if let Some(root) = &settings.mirror {
        sources.push(Source::Mirror(root.clone()));
    }
    let gitee = Source::Gitee {
        repo: VOICE_GITEE_REPO.to_owned(),
    };
    let (first, second) = match region {
        Region::Mainland => (gitee, Source::ProjectRelease),
        Region::Overseas => (Source::ProjectRelease, gitee),
    };
    for source in [first, second] {
        if settings.skip_gitee && matches!(source, Source::Gitee { .. }) {
            continue;
        }
        sources.push(source);
    }
    sources.extend(upstream.map(Source::Upstream));
    sources
}

/// What an archive holds, which decides how its contents are recognised and named.
#[derive(Clone, Copy, Debug)]
enum Payload {
    /// The runtime for `host`, whose dependency layout must match it.
    Runtime(Host),
    Model(&'static NativeModelSpec),
}

impl Payload {
    /// The unpacked directory that holds the payload, if the archive holds it.
    fn recognize(&self, unpacked: &Path) -> Option<PathBuf> {
        match self {
            Payload::Runtime(host) => runtime_dir_in_for(unpacked, *host),
            Payload::Model(spec) => model_dir_in(unpacked, spec),
        }
    }

    /// What the recognised directory is installed as below the root.
    fn install_as(&self, recognized: &Path) -> Option<String> {
        match self {
            Payload::Runtime(_) => recognized
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            Payload::Model(spec) => Some(spec.id.to_owned()),
        }
    }

    /// What the user calls it.
    fn noun(&self) -> String {
        match self {
            Payload::Runtime(_) => "sherpa-onnx 运行时".to_owned(),
            Payload::Model(spec) => format!("{} 模型", spec.id),
        }
    }
}

/// One archive to install: which sources to try, what it holds and where that goes.
struct Plan {
    archive: String,
    sources: Vec<Source>,
    payload: Payload,
    /// The directory the payload is installed below.
    root: PathBuf,
    /// The pinned SHA-256 (hex) the downloaded archive must hash to; `None` only
    /// for fixture-driven tests whose bytes are made up on the spot.
    sha256: Option<String>,
}

impl Plan {
    fn runtime(archive: &str, settings: &Settings, region: Region, root: &Path) -> Plan {
        let upstream = format!(
            "https://github.com/k2-fsa/sherpa-onnx/releases/download/{SHERPA_RELEASE_TAG}/{archive}"
        );
        Plan {
            archive: archive.to_owned(),
            sources: sources(settings, region, Some(upstream)),
            payload: Payload::Runtime(host()),
            root: root.to_path_buf(),
            sha256: Some(pinned_digest(archive, runtime_sha256_for_host())),
        }
    }

    fn model(
        spec: &'static NativeModelSpec,
        settings: &Settings,
        region: Region,
        root: &Path,
    ) -> Plan {
        let upstream = format!(
            "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/{}",
            spec.archive_name
        );
        Plan {
            archive: spec.archive_name.to_owned(),
            sources: sources(settings, region, Some(upstream)),
            payload: Payload::Model(spec),
            root: root.to_path_buf(),
            sha256: Some(pinned_digest(spec.archive_name, spec.sha256)),
        }
    }
}

/// The digest a downloaded `archive` must hash to: the pinned release digest.
///
/// Only in the test binary, `LYON_VOICE_FIXTURE_DIGESTS=<dir>` lets a loopback mirror
/// that serves fixture archives pin them: `<dir>/<archive>.sha256` holds the expected
/// 64-hex digest, and anything else is ignored so the real pin stays in force.
/// Returns the digest a downloaded archive must hash to: the pinned release digest.
#[cfg(not(test))]
fn pinned_digest(archive: &str, pinned: &'static str) -> String {
    let _ = archive;
    pinned.to_owned()
}

#[cfg(test)]
fn pinned_digest(archive: &str, pinned: &'static str) -> String {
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
trait Fetcher: Send + Sync {
    fn fetch<'a>(
        &'a self,
        source: &'a Source,
        archive: &'a str,
        dest: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Attempt<()>> + Send + 'a>>;
}

/// Fetches from the real network: HTTP for mirrors and releases, git for Gitee.
struct Network<'a> {
    client: &'a reqwest::Client,
    limits: Limits,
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
async fn fetch_http(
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
fn request_failed(error: &reqwest::Error, limits: Limits) -> String {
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
fn origin(url: &str) -> String {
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
fn redact(text: &str) -> String {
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
struct Staging(PathBuf);

impl Staging {
    /// Makes a new staging directory below `parent`. `parent` must exist: a
    /// missing parent is an error, not something to create on the user's behalf.
    fn create(parent: &Path, what: &str) -> std::io::Result<Staging> {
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

    fn path(&self) -> &Path {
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
struct CancelOnDrop(Option<Arc<AtomicBool>>);

impl CancelOnDrop {
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self(Some(flag))
    }

    fn disarm(mut self) {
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
fn hex(bytes: &[u8]) -> String {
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
fn private_create_dir(path: &Path) -> std::io::Result<()> {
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
async fn run_bounded(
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
fn last_stderr(stderr: &Path) -> Option<String> {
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
async fn fetch_gitee_within(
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
async fn fetch_gitee(repo: &str, archive: &str, dest: &Path, limits: Limits) -> Attempt<()> {
    fetch_gitee_within(&std::env::temp_dir(), repo, archive, dest, limits).await
}

/// Copies `input` into `output`, adding what it read to `hasher`.
fn write_hashed(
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
fn parts_in(dir: &Path, archive: &str) -> Attempt<Vec<PathBuf>> {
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
fn check_sum(sums: &Path, archive: &str, digest: impl std::fmt::LowerHex) -> Attempt<()> {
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
fn unpack_error(error: impl std::fmt::Display) -> String {
    format!("解压原生语音包失败：{error}")
}

/// Fails once the extraction deadline has passed; checked between members and
/// between chunks so a decompression bomb cannot run without bound.
fn check_unpack_deadline(deadline: Instant) -> Attempt<()> {
    if Instant::now() >= deadline {
        Err("解压超时".to_owned())
    } else {
        Ok(())
    }
}

fn check_unpack_cancel(cancel: &AtomicBool) -> Attempt<()> {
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
struct CheckedReader {
    inner: bzip2::read::BzDecoder<BufReader<std::fs::File>>,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    total: u64,
    limit: u64,
}

impl CheckedReader {
    fn new(file: std::fs::File, limits: Limits, deadline: Instant, cancel: Arc<AtomicBool>) -> Self {
        Self {
            inner: bzip2::read::BzDecoder::new(BufReader::new(file)),
            deadline,
            cancel,
            total: 0,
            limit: limits.unpacked_limit,
        }
    }

    fn check_bounds(&self) -> std::io::Result<()> {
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
type TarStream = tar::Archive<CheckedReader>;
type TarMember<'a> = tar::Entry<'a, CheckedReader>;

fn open_tar(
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
fn drain_tar(stream: TarStream) -> Attempt<()> {
    let mut reader = stream.into_inner();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if reader.read(&mut buffer).map_err(unpack_error)? == 0 {
            return Ok(());
        }
    }
}

const MAX_MEMBER_META_LEN: usize = MAX_MEMBER_PATH_LEN + 1024;

#[derive(Default)]
struct PendingMeta {
    long_name: Option<String>,
    long_link: bool,
    pax_path: Option<String>,
    pax_size: Option<u64>,
    pax_seen: bool,
}

impl PendingMeta {
    fn has_any(&self) -> bool {
        self.long_name.is_some()
            || self.long_link
            || self.pax_path.is_some()
            || self.pax_size.is_some()
            || self.pax_seen
    }
}

fn read_extension_data(mut entry: TarMember<'_>) -> Attempt<Vec<u8>> {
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

fn parse_pending_pax(data: &[u8], pending: &mut PendingMeta) -> Attempt<()> {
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
fn next_member<'a>(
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
fn member_of(entry: &TarMember<'_>, override_name: Option<&str>) -> Attempt<(PathBuf, bool)> {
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
fn list_members(mut stream: TarStream, limits: Limits, deadline: Instant, cancel: &AtomicBool) -> Attempt<Vec<PathBuf>> {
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
static TEST_CANCEL_MEMBER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
#[cfg(test)]
static TEST_CANCEL_MEMBER_HIT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn extract_members(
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
fn check_member_name(name: &str) -> Attempt<()> {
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
fn unpack(archive: &Path, into: &Path, limits: Limits, cancel: &Arc<AtomicBool>) -> Attempt<()> {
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
fn verify_unpacked(root: &Path, members: &[PathBuf]) -> Attempt<()> {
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
const RENAME_TRIES: u32 = 10;

/// Renames, giving Windows a moment to let go of a directory it is still scanning.
async fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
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
fn destination_present(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// How [`remove_path`] removes an entry: a directory tree is recursed into, a
/// link is removed itself without touching what it points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Removal {
    Recursive,
    LinkDir,
    File,
}

/// How an entry described by `is_dir` and `is_link` is removed: a directory
/// link (a symlink, or on Windows a directory symlink or junction) is removed
/// itself with `remove_dir`, never recursed into, so its target is left alone.
fn removal_for(is_dir: bool, is_link: bool) -> Removal {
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
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
#[cfg_attr(not(windows), allow(dead_code))]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// How an entry with Win32 file `attributes` is removed: a directory link (a
/// symlink or a junction: `FILE_ATTRIBUTE_REPARSE_POINT` together with
/// `FILE_ATTRIBUTE_DIRECTORY`) is removed itself with `remove_dir`, never
/// recursed into, because `Metadata::is_dir` is false for it.
#[cfg_attr(not(windows), allow(dead_code))]
fn removal_for_attributes(attributes: u32) -> Removal {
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
fn removal_for_metadata(meta: &std::fs::Metadata) -> Removal {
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
fn removal_for_metadata(meta: &std::fs::Metadata) -> Removal {
    removal_for(meta.is_dir(), meta.file_type().is_symlink())
}

/// Removes `path` — a regular file, a symlink or a directory — without following
/// symlinks: a link is removed itself and what it points at is left alone.
fn remove_path(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    match removal_for_metadata(&meta) {
        Removal::Recursive => std::fs::remove_dir_all(path),
        Removal::LinkDir => std::fs::remove_dir(path),
        Removal::File => std::fs::remove_file(path),
    }
}

/// Moves `from` onto `to`. When something already stands at `to`, the two names
/// are exchanged in one step with `renameat2(RENAME_EXCHANGE)`, so the target is
/// never missing and never holds a half-published tree; the old tree then stands
/// at `from` and is deleted. Without the exchange there is no way to publish
/// atomically over an existing target, so the publication fails with the target
/// untouched rather than moving it aside.
async fn replace_directory(from: &Path, to: &Path) -> std::io::Result<()> {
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
fn exchange_paths(a: &Path, b: &Path) -> std::io::Result<()> {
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
async fn try_source(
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
async fn install(plan: &Plan, fetcher: &dyn Fetcher, limits: Limits) -> Result<PathBuf> {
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
fn all_failed(plan: &Plan, attempts: &[(String, String)]) -> String {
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

fn is_own_active_staging(name: &str) -> bool {
    let prefix = format!(".lyon-voice-staging-{}-", std::process::id());
    name.starts_with(&prefix)
}

fn is_kept_model_entry(name: &str) -> bool {
    name == BUILTIN_MODEL_ID
        || NATIVE_MODELS.iter().any(|spec| spec.extracted_dir == name)
}

fn is_kept_runtime_entry(name: &str) -> bool {
    name.contains(SHERPA_RELEASE_TAG) || name == "bin" || name == "lib"
}

fn cleanup_legacy_models_dir(models_dir: &Path, report: &mut LegacyCleanupReport) {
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

fn legacy_extra_voice_model_dirs() -> Vec<PathBuf> {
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
fn file_sha256(path: &Path) -> Attempt<String> {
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
    path: std::path::PathBuf,
    file: Option<std::fs::File>,
    deleted: bool,
}

impl TempRecording {
    fn create(dir: &Path) -> std::io::Result<Self> {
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

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        self.file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("recording already closed"))?
            .write_all(bytes)
    }

    fn close(&mut self) -> std::io::Result<()> {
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
    fn delete(&mut self) -> std::io::Result<()> {
        if self.deleted {
            return Ok(());
        }
        let result = self.close().and_then(|()| remove_recording_file(&self.path));
        self.deleted = true;
        result
    }

    fn path(&self) -> &Path {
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

fn remove_recording_file(path: &Path) -> std::io::Result<()> {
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

fn native_recording_candidate_dirs() -> Vec<PathBuf> {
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
fn create_private_recording(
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
fn create_recording_with_plan_in(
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

struct NativeDecoderGuard {
    child: Option<tokio::process::Child>,
    recording: Option<TempRecording>,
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

async fn run_native_decoder(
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

async fn try_sherpa_native_stt(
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

async fn try_local_stt(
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
async fn polish_transcript(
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

/// Layer 1 of the two-layer corrector: instant, offline and deterministic. It strips
/// filler repetitions (嗯/呃/那个那个), restores workspace and developer vocabulary,
/// turns a spoken file extension (`terminal 点 RS`) into the file name (`terminal.rs`),
/// and normalises CJK/Latin spacing and punctuation. Never changes paths, numbers
/// or identifiers, and never needs the network.
pub fn local_polish(raw: &str, workspace: Option<&Path>) -> String {
    let mut text = crate::voice_daemon::restore_workspace_terms(raw, workspace);
    text = strip_filler_repetitions(&text);
    text = normalize_spoken_extensions(&text);
    normalize_cjk_latin(&text)
}

/// Spoken extensions the ASR writes as `点 rs`, `点RS`, `點 go` after a Latin file stem.
const SPOKEN_EXTENSIONS: &[&str] = &[
    "rs", "go", "py", "ts", "js", "jsx", "tsx", "json", "md", "toml", "yaml", "yml", "txt",
    "sh", "bash", "ps1", "lock", "c", "h", "cpp", "hpp", "java", "kt", "rb", "lua", "php",
    "html", "css", "xml", "sql", "svg", "png", "jpg", "jpeg", "gif", "pdf", "zip", "wav", "mp3",
];

/// Rewrites `点 RS` (any spacing, either case, `點` too) as `.rs` when it follows a Latin
/// file stem: `terminal  点 RS 的 bug` → `terminal.rs 的 bug`. A `点` that is plain Chinese
/// (点击, 一点, 重点) or one without a known extension after it is left alone.
pub fn normalize_spoken_extensions(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '点' || c == '點' {
            // The file stem: the Latin token that ends just before the dot, across the
            // spacing the ASR puts around it.
            let stem_end = out.trim_end().len();
            let stem = &out[..stem_end];
            let latin_stem = stem.chars().last().is_some_and(|p| p.is_ascii_alphanumeric() || p == '_' || p == '-')
                && stem.chars().any(|p| p.is_ascii_alphabetic());
            if let Some(ext) = latin_stem.then(|| spoken_extension(&chars[i + 1..])).flatten() {
                out.truncate(stem_end);
                out.push('.');
                out.push_str(ext.0);
                i += 1 + ext.1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// The known extension the ASR speaks after the dot, with the char count it spans
/// from just after the dot (up to a short run of whitespace, the extension, and
/// nothing alphanumeric or `_` right after it): `RS 的 bug` → `("rs", 2)`.
fn spoken_extension(rest: &[char]) -> Option<(&'static str, usize)> {
    let mut j = 0;
    while j < rest.len() && rest[j].is_whitespace() {
        j += 1;
    }
    if j > 3 {
        return None;
    }
    let ext_start = j;
    while j < rest.len() && rest[j].is_ascii_alphanumeric() {
        j += 1;
    }
    let ext: String = rest[ext_start..j].iter().collect::<String>().to_ascii_lowercase();
    let boundary = j >= rest.len() || !(rest[j].is_ascii_alphanumeric() || rest[j] == '_');
    let known = SPOKEN_EXTENSIONS.iter().copied().find(|known| *known == ext);
    (boundary && known.is_some()).then(|| (known.unwrap_or_default(), j))
}

/// Removes ASR filler runs: `嗯`, `呃`, `那个那个`, `就是就是`, repeated `那个`,
/// and the English `um`/`uh`/`you know` doubled up. Standalone fillers that are
/// part of a word (嗯 in 嗯嗯) or a single `那个` used as a demonstrative are kept.
pub fn strip_filler_repetitions(raw: &str) -> String {
    // Chinese doubled fillers: collapse each run to nothing when repeated, keep a single one.
    let doubled: &[(&str, &str)] = &[
        ("嗯嗯", "嗯"),
        ("呃呃", "呃"),
        ("那个那个", "那个"),
        ("就是就是", "就是"),
        ("然后然后", "然后"),
        ("这个这个", "这个"),
        ("um um", "um"),
        ("uh uh", "uh"),
    ];
    let mut text = raw.to_owned();
    let is_word = |c: char| c.is_alphanumeric();
    loop {
        let before = text.clone();
        for (run, keep) in doubled {
            // A doubled filler is only one when it stands as whole words: `drum
            // umbrella` contains `m um`, never `um um`, and no letter may touch
            // the run on either side (`alum um` keeps its first `um`).
            if run.is_ascii() {
                text = replace_whole_run(&text, run, keep, is_word);
            } else if text.contains(run) {
                text = text.replace(run, keep);
            }
        }
        if text == before {
            break;
        }
    }
    // Filler-only interjections set off by a pause (`嗯，` / `呃，`) go away.
    for word in ["嗯，", "呃，", "嗯、", "呃、", "嗯 ", "呃 "] {
        text = text.replace(word, "");
    }
    // English fillers as standalone words only (`um,`, `uh`, `you know`),
    // never as a substring of a word (`maximum`, `drum`, `uhuru`).
    text = strip_english_fillers(&text);
    text.trim().to_owned()
}

/// Replaces every `run` that stands as whole words (nothing alphanumeric right
/// before or after it) with `keep`; CJK runs go through the plain replace.
fn replace_whole_run(text: &str, run: &str, keep: &str, is_word: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(run) {
        let (head, tail) = rest.split_at(at);
        let after = &tail[run.len()..];
        let whole = (head.chars().next_back().is_none_or(|c| !is_word(c))) && after.chars().next().is_none_or(|c| !is_word(c));
        out.push_str(head);
        if whole {
            out.push_str(keep);
            rest = after;
        } else {
            let kept = run.chars().next().map(char::len_utf8).unwrap_or(0);
            out.push_str(&tail[..kept]);
            rest = &tail[kept..];
        }
    }
    out.push_str(rest);
    out
}

/// Removes standalone English filler words: `um`, `uh` and `you know`, each
/// optionally followed by a comma, when set off by word boundaries (start/end of
/// text, whitespace, or punctuation). Letters around the filler keep it: `maximum`
/// and `drum` stay intact. Matching is case-sensitive, as the ASR fillers it
/// targets are lowercase in practice.
fn strip_english_fillers(text: &str) -> String {
    const FILLERS: &[&str] = &["you know", "um", "uh"];
    let is_word = |c: char| c.is_alphanumeric();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'outer: while !rest.is_empty() {
        if rest.starts_with(char::is_whitespace) {
            let ws_len = rest.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum::<usize>();
            out.push_str(&rest[..ws_len]);
            rest = &rest[ws_len..];
            continue;
        }
        for filler in FILLERS {
            let Some(tail) = rest.strip_prefix(filler) else { continue };
            let preceded_by_boundary = out.ends_with(|c: char| !is_word(c)) || out.is_empty();
            if !preceded_by_boundary {
                continue;
            }
            let tail = tail.strip_prefix(',').unwrap_or(tail);
            let boundary_after = tail.is_empty() || tail.starts_with(|c: char| !is_word(c));
            if boundary_after {
                // Drop the filler and the whitespace run right after it, keeping
                // one space so the neighbouring words stay separated.
                let ws: usize = tail.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
                if ws > 0 && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
                rest = &tail[ws..];
                continue 'outer;
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// One space between a CJK character and a Latin letter/digit, none between two
/// CJK characters or two Latin tokens; Chinese full-width punctuation in CJK
/// runs, ASCII punctuation after Latin text.
pub fn normalize_cjk_latin(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len() + 8);
    let is_cjk = |c: char| {
        matches!(
            c,
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{3040}'..='\u{30FF}' | '\u{AC00}'..='\u{D7AF}'
        )
    };
    let is_latin = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_');
    let mut prev: Option<char> = None;
    for (i, &c) in chars.iter().enumerate() {
        if let Some(p) = prev {
            let p_cjk = is_cjk(p);
            let c_cjk = is_cjk(c);
            let p_lat = is_latin(p);
            let c_lat = is_latin(c);
            if ((p_cjk && c_lat) || (p_lat && c_cjk)) && !out.ends_with(' ') {
                out.push(' ');
            } else if p_cjk && c_cjk && out.ends_with(' ') {
                out.pop();
            }
        }
        out.push(c);
        prev = Some(c);
        let _ = i;
    }
    // Full-width punctuation inside CJK sentences: ，。！？：； only when the mark sits
    // between CJK text or ends a CJK run; `.` before a Latin token (`文件.rs`),
    // `,` between digits (`1,000`) and any path/identifier punctuation stay ASCII.
    let mut text = out;
    for (ascii, full) in [(',', "，"), ('.', "。"), ('!', "！"), ('?', "？"), (':', "："), (';', "；")] {
        let mut replaced = String::with_capacity(text.len());
        let chars: Vec<char> = text.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            if c == ascii {
                let prev_cjk = i > 0 && is_cjk(chars[i - 1]);
                let next = chars.get(i + 1).copied();
                let next_cjk = next.is_some_and(is_cjk);
                // Next char is a Latin token char (file extension, decimal, identifier).
                let next_latin = next.is_some_and(|n| n.is_ascii_alphanumeric() || matches!(n, '_' | '/' | '-' | '.' | ':'));
                let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
                let next_digit = next.is_some_and(|n| n.is_ascii_digit());
                let identifier_like = next_latin || (prev_digit && next_digit);
                if (prev_cjk || next_cjk) && !identifier_like {
                    replaced.push_str(full);
                    continue;
                }
            }
            replaced.push(c);
        }
        text = replaced;
    }
    // Collapse doubled spaces and trim.
    let mut collapsed = String::with_capacity(text.len());
    let mut last_space = false;
    for c in text.chars() {
        if c == ' ' {
            if !last_space {
                collapsed.push(c);
            }
            last_space = true;
        } else {
            collapsed.push(c);
            last_space = false;
        }
    }
    collapsed.trim().to_owned()
}

/// Layer 2 of the two-layer corrector: polish one committed clause with the
/// active chat model under the strict anti-fabrication guard, with a short
/// timeout. Returns `None` (so the caller keeps the Layer 1 text) when offline,
/// unconfigured, slow, or when the model would alter paths/numbers/identifiers.
pub fn polish_enabled(cfg: &VoiceConfig) -> bool {
    cfg.polish || !cfg.translate_to.trim().is_empty()
}

type PolicyWatch = tokio::sync::watch::Sender<u64>;

static POLICY_TX: LazyLock<PolicyWatch> =
    LazyLock::new(|| tokio::sync::watch::channel(0).0);

fn bump_policy_epoch(tx: &PolicyWatch) -> u64 {
    tx.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    *tx.borrow()
}

fn epoch_of(tx: &PolicyWatch) -> u64 {
    *tx.borrow()
}

async fn revoked_at(tx: &PolicyWatch, epoch: u64) {
    let mut rx = tx.subscribe();
    loop {
        if *rx.borrow_and_update() != epoch {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Invalidates every in-flight polish/translation request immediately.
pub fn revoke_polish_policy() {
    bump_policy_epoch(&POLICY_TX);
}

fn policy_epoch() -> u64 {
    epoch_of(&POLICY_TX)
}

async fn policy_revoked(epoch: u64) {
    revoked_at(&POLICY_TX, epoch).await
}

/// Sanitized endpoint identity: scheme://host[:port], never credentials or path.
pub fn endpoint_identity(model: &Model) -> String {
    model
        .base
        .host_str()
        .map(|host| match model.base.port() {
            Some(port) => format!("{}://{host}:{port}", model.base.scheme()),
            None => format!("{}://{host}", model.base.scheme()),
        })
        .unwrap_or_else(|| "无法解析的地址".to_owned())
}

/// True only when the user confirmed this exact endpoint and model.
pub fn consent_matches(cfg: &VoiceConfig, model: &Model) -> bool {
    !cfg.consent_endpoint.is_empty()
        && cfg.consent_endpoint == endpoint_identity(model)
        && cfg.consent_model == model.name
}

/// Transcript polish/translation may contact a model only with explicit consent
/// bound to the endpoint and model, and only while polish/translation is enabled.
pub fn polish_allowed(cfg: &VoiceConfig, model: &Model) -> bool {
    polish_enabled(cfg) && consent_matches(cfg, model)
}

/// Sanitized disclosure shown before voice transcription/polish: destination,
/// model, and exactly what text (never raw audio) leaves the process.
pub fn privacy_disclosure(cfg: &VoiceConfig, active_model: Option<&Model>) -> String {
    let wants_remote = polish_enabled(cfg);
    let transcript = if wants_remote {
        match active_model {
            Some(model) => {
                let state = if consent_matches(cfg, model) {
                    "已确认"
                } else {
                    "未确认：不会发送，运行 /voice consent on 确认"
                };
                format!(
                    "转写文本+工作区词表 -> {} ({}) [{state}]",
                    endpoint_identity(model),
                    model.name
                )
            }
            None => "仅本地处理（未配置打磨模型）".to_owned(),
        }
    } else {
        "仅本地处理（未开启精校/翻译，不发送转写文本）".to_owned()
    };
    format!("隐私披露：音频仅在本机识别，不上传原始音频；文本用途：{transcript}")
}

#[cfg_attr(not(test), allow(dead_code))]
pub async fn polish_clause_async(
    client: &reqwest::Client,
    active_model: &Model,
    clause: &str,
    cfg: &VoiceConfig,
    workspace: Option<&Path>,
) -> Option<String> {
    polish_clause_async_at(client, active_model, clause, cfg, workspace, policy_epoch()).await
}

/// Epoch captured when a polish task is queued: if the policy is revoked before
/// the task starts, it sends nothing even though it has not started yet.
pub fn current_policy_epoch() -> u64 {
    policy_epoch()
}

pub async fn polish_clause_async_at(
    client: &reqwest::Client,
    active_model: &Model,
    clause: &str,
    cfg: &VoiceConfig,
    workspace: Option<&Path>,
    epoch: u64,
) -> Option<String> {
    if !polish_allowed(cfg, active_model) || clause.trim().chars().count() < 2 {
        return None;
    }
    let vocab = build_stt_prompt(workspace, cfg);
    let timeout = Duration::from_millis(2_500);
    tokio::select! {
        biased;
        _ = policy_revoked(epoch) => None,
        result = tokio::time::timeout(
            timeout,
            polish_transcript(client, active_model, clause, cfg, &vocab),
        ) => match result {
            Ok(Some(polished)) => Some(polished),
            _ => None,
        },
    }
}

/// One live `/voice` session: drives the 350ms rolling preview and the VAD
/// clause commits over the capture buffer, so only the uncommitted tail past the
/// committed cursor is ever decoded. Committed clauses are frozen immediately;
/// Layer 2 polish for each clause runs in the background and may replace its
/// text when it passes the guard.
#[derive(Default)]
pub struct StreamSession {
    /// First capture sample that is not yet frozen into `committed`.
    cursor: usize,
    committer: segments::ClauseCommitter,
    pub(crate) committed: Vec<String>,
    /// Layer 2 results by clause index.
    pub(crate) polish: Vec<Option<tokio::task::JoinHandle<Option<String>>>>,
    /// Clauses frozen as empty placeholders (`StreamStep::fallback`) whose full-engine
    /// decode is essential, not polish, and the audio to retry them with.
    fallback_indexes: Vec<usize>,
    fallback_pcm: std::collections::HashMap<usize, Vec<i16>>,
    /// The clause (relative to `cursor`) the warm path last failed on and how
    /// many attempts it has had; reset by any other outcome.
    failed: Option<((usize, usize), u8)>,
}


fn replace_task(
    slot: &mut Option<tokio::task::JoinHandle<Option<String>>>,
    handle: Option<tokio::task::JoinHandle<Option<String>>>,
) {
    if let Some(previous) = slot.take() {
        previous.abort();
    }
    *slot = handle;
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        for handle in self.polish.iter_mut().flatten() {
            handle.abort();
        }
    }
}

/// Result of [`StreamSession::finish`].
#[derive(Debug, PartialEq, Eq)]
pub enum FinishOutcome {
    /// The tail held no speech: nothing to add.
    Nothing,
    /// The final clause, already committed into the transcript.
    Clause(String),
    /// Several clauses were buffered after the last tick; all are committed.
    Clauses(Vec<String>),
    /// The tail held speech but the warm preview decode produced nothing; the
    /// range is relative to the slice passed to `finish` and runs from the failed
    /// clause to the end of that slice, so nothing decoded after it is lost.
    /// `committed` holds the clauses this call drained and committed before the
    /// failure (already in the transcript); the caller keeps them attached even
    /// when its own fallback for the failed range fails too.
    DecodeFailed { start: usize, samples: usize, committed: Vec<String> },
}

/// Attempts (one per tick) a clause gets on the warm preview path before it is
/// handed to the full engine. The first failure may be a cold daemon; a clause
/// under the warm daemon's 333 ms minimum fails on every attempt, so re-proposing
/// it forever would stall the preview past it.
pub const MAX_COMMIT_RETRIES: u8 = 2;

/// What the capture loop learned on one `StreamSession::tick`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StreamStep {
    /// Live preview of the uncommitted tail, if it changed.
    pub preview: Option<String>,
    /// A clause was just frozen (Layer 1 text); the committed transcript grew.
    pub committed_now: Option<String>,
    /// The committer proposed a clause but the warm decode produced nothing: the
    /// VAD state was rolled back so the same audio is proposed again.
    pub commit_failed: bool,
    /// A clause the warm path could not decode after `MAX_COMMIT_RETRIES`: it is
    /// frozen as an empty placeholder at clause index `index` so later speech is
    /// previewed and committed normally, and the caller decodes `pcm` with the
    /// full engine, handing the text back through `attach_fallback` (the same slot
    /// a Layer 2 polish uses). Keeps its place in the transcript; nothing is lost
    /// while the fallback is pending or if it fails.
    pub fallback: Option<FailedClause>,
}

/// A clause handed to the caller's full-engine fallback; see `StreamStep::fallback`.
#[derive(Debug, PartialEq, Eq)]
pub struct FailedClause {
    /// Index of the placeholder in the committed transcript.
    pub index: usize,
    /// The clause's audio.
    pub pcm: Vec<i16>,
}

/// Concatenates decoded clauses the way the script needs: two CJK clauses
/// (Han, kana, Hangul or their full-width punctuation on both sides) touch,
/// while anything else keeps exactly one space between the last word of a clause
/// and the first word of the next, so `maximum` + `value` never becomes
/// `maximumvalue`. Empty clauses contribute nothing (not even a separator).
pub fn join_clauses(clauses: &[String]) -> String {
    let mut out = String::new();
    for clause in clauses.iter().map(|c| c.trim()).filter(|c| !c.is_empty()) {
        if out.is_empty() {
            out.push_str(clause);
            continue;
        }
        let last = out.chars().next_back().unwrap_or(' ');
        let first = clause.chars().next().unwrap_or(' ');
        // Scripts written without spaces between words: Han, Hangul, kana and
        // their (full-width) punctuation. Two such clauses touch; anything
        // else gets exactly one space between them.
        let unspaced = |c: char| {
            matches!(
                c as u32,
                0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF
            )
        };
        if !(unspaced(last) && unspaced(first)) {
            out.push(' ');
        }
        out.push_str(clause);
    }
    out
}

impl StreamSession {
    /// Absolute capture offset of the first uncommitted sample.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn committed_text(&self) -> String {
        join_clauses(&self.committed)
    }

    pub fn committed_count(&self) -> usize {
        self.committed.len()
    }

    /// The absolute capture offset of the sample right after a slice-relative
    /// range: the slice fed to `tick`/`finish` always starts at `cursor()`.
    fn absolute(&self, start: usize, samples: usize) -> usize {
        self.cursor + start + samples
    }

    /// Feeds the capture window that must start exactly at `cursor()`. `decode`
    /// transcribes raw PCM with the warm daemon and returns `None` for silence
    /// (the step is then skipped and the cursor stays put). Returns the step or
    /// `None` when there was nothing to decode. A commit whose decode yields
    /// nothing is reported with `commit_failed` after rolling the VAD state back,
    /// so that audio is proposed again on the next tick; once the same clause has
    /// failed `MAX_COMMIT_RETRIES` times it is frozen as an empty placeholder and
    /// reported in `fallback` for the caller's full-engine decode, so a clause the
    /// warm path cannot decode never stalls the preview.
    pub async fn tick<F, Fut>(&mut self, pcm: &[i16], decode: F) -> Option<StreamStep>
    where
        F: FnOnce(Vec<i16>) -> Fut,
        Fut: Future<Output = Option<String>>,
    {
        let before = self.committer.clone();
        match self.committer.tick(pcm) {
            segments::Tick::Idle => None,
            segments::Tick::Preview { start, samples } => {
                let text = decode(pcm[start..start + samples].to_vec()).await?;
                Some(StreamStep { preview: Some(text), committed_now: None, commit_failed: false, fallback: None })
            }
            segments::Tick::Commit { start, samples, .. } => {
                let Some(text) = decode(pcm[start..start + samples].to_vec()).await else {
                    self.committer = before;
                    let attempts = match self.failed {
                        Some((range, n)) if range == (start, samples) => n + 1,
                        _ => 1,
                    };
                    if attempts <= MAX_COMMIT_RETRIES {
                        // Never lose the clause: the cursor stays and the committer is
                        // restored, so the next tick proposes the same audio again.
                        self.failed = Some(((start, samples), attempts));
                        return Some(StreamStep { preview: None, committed_now: None, commit_failed: true, fallback: None });
                    }
                    // Out of attempts: freeze an empty placeholder so the preview
                    // moves on, and hand the audio to the full-engine fallback. The
                    // committer is reset exactly as on a successful commit: its frame
                    // history still ends at the frozen clause, and a later proposal
                    // built on it would cover audio the cursor already passed.
                    self.failed = None;
                    self.cursor = self.absolute(start, samples);
                    self.committer = segments::ClauseCommitter::default();
                    self.committed.push(String::new());
                    self.polish.push(None);
                    return Some(StreamStep {
                        preview: None,
                        committed_now: None,
                        commit_failed: true,
                        fallback: Some(FailedClause { index: self.committed.len() - 1, pcm: pcm[start..start + samples].to_vec() }),
                    });
                };
                self.failed = None;
                let clause = local_polish(&text, None);
                self.cursor = self.absolute(start, samples);
                self.committer = segments::ClauseCommitter::default();
                self.committed.push(clause.clone());
                self.polish.push(None);
                Some(StreamStep { preview: None, committed_now: Some(clause), commit_failed: false, fallback: None })
            }
        }
    }

    /// The task decoding a `StreamStep::fallback` clause with the full engine; it
    /// fills the placeholder at `index` when it resolves in time. `None` leaves
    /// the clause empty. `pcm` is the clause's audio, kept so a placeholder the
    /// task never fills can be handed back for another decode instead of lost.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn attach_fallback(&mut self, index: usize, handle: Option<tokio::task::JoinHandle<Option<String>>>) {
        self.attach_fallback_with_audio(index, handle, Vec::new());
    }

    /// [`Self::attach_fallback`] remembering `pcm` as the audio to retry when the
    /// placeholder stays empty.
    pub fn attach_fallback_with_audio(&mut self, index: usize, handle: Option<tokio::task::JoinHandle<Option<String>>>, pcm: Vec<i16>) {
        if self.polish.get(index).is_some() {
            self.fallback_indexes.push(index);
            self.fallback_pcm.insert(index, pcm);
            if let Some(slot) = self.polish.get_mut(index) {
                replace_task(slot, handle);
            }
        }
    }

    /// Puts a fallback task taken with [`Self::take_fallback_task`] back for its
    /// clause, keeping the clause's audio and its place in the fallback list.
    /// Unlike [`Self::attach_fallback`] this never registers the clause again.
    pub fn park_fallback_task(&mut self, index: usize, handle: Option<tokio::task::JoinHandle<Option<String>>>) {
        if !self.fallback_indexes.contains(&index) {
            return;
        }
        if let Some(slot) = self.polish.get_mut(index) {
            replace_task(slot, handle);
        }
    }

    /// Remembers the Layer 2 task for the clause `tick` or `finish` committed last.
    /// `None` (polish off or no model) keeps the raw clause text.
    pub fn attach_polish(&mut self, handle: Option<tokio::task::JoinHandle<Option<String>>>) {
        if let Some(slot) = self.polish.last_mut() {
            replace_task(slot, handle);
        }
    }

    /// Layer 2 task for the clause at `index`; out of range is ignored.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn attach_polish_at(&mut self, index: usize, handle: Option<tokio::task::JoinHandle<Option<String>>>) {
        if let Some(slot) = self.polish.get_mut(index) {
            replace_task(slot, handle);
        }
    }

    /// Immediately revokes queued/in-flight optional Layer 2 polish requests
    /// (essential fallback decodes for previously committed audio are kept).
    #[allow(dead_code)]
    pub fn cancel_polish(&mut self) {
        for (index, slot) in self.polish.iter_mut().enumerate() {
            if !self.fallback_indexes.contains(&index)
                && let Some(handle) = slot.take()
            {
                handle.abort();
            }
        }
    }

    /// Aborts every pending task, including essential streaming fallbacks, when
    /// the recording or voice privacy policy is cancelled.
    pub fn abort_all_tasks(&mut self) {
        for slot in &mut self.polish {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
        self.fallback_indexes.clear();
        self.fallback_pcm.clear();
    }

    /// Layer 2 tasks for the last `handles.len()` clauses, oldest first.
    pub fn attach_polishes(&mut self, handles: Vec<Option<tokio::task::JoinHandle<Option<String>>>>) {
        let n = handles.len();
        let first = self.polish.len().saturating_sub(n);
        if let Some(slots) = self.polish.get_mut(first..) {
            for (slot, handle) in slots.iter_mut().zip(handles) {
                replace_task(slot, handle);
            }
        }
    }

    /// Appends a clause that was decoded outside the warm preview path (the
    /// tail fallback in `voice_stream_finish`) as the last committed clause.
    pub fn push_final_clause(&mut self, raw: &str, samples: usize) {
        self.committed.push(local_polish(raw, None));
        self.polish.push(None);
        self.cursor += samples;
    }

    /// The final tail on stop, decoded once and committed. `pcm` must start at
    /// `cursor()` and be the freshest capture, so audio that arrived after the
    /// last VAD tick is included: the committer is advanced over it first. On
    /// success the cursor moves to the end of `pcm`. `DecodeFailed` reports that the tail held speech but the warm preview
    /// produced nothing (daemon not warm or an error); the caller must then
    /// decode that tail some other way rather than drop it.
    pub async fn finish<F, Fut>(&mut self, pcm: &[i16], mut decode: F) -> FinishOutcome
    where
        F: FnMut(Vec<i16>) -> Fut,
        Fut: Future<Output = Option<String>>,
    {
        let mut clauses = Vec::new();
        self.failed = None;
        // The committer always works on `pcm[offset..]`, so after a commit the
        // same audio is never proposed twice. `consumed` is the end (relative to
        // `pcm`) of the last committed clause; on a failed decode the cursor moves
        // there and the reported range is rebased accordingly.
        let mut offset = 0usize;
        // Every clause the VAD closes over the freshest buffer is decoded before
        // the open tail, so speech buffered after the last tick is never dropped.
        while let segments::Tick::Commit { start, samples, .. } = self.committer.tick(&pcm[offset..]) {
            let Some(text) = decode(pcm[offset + start..offset + start + samples].to_vec()).await else {
                // The cursor stays at the last committed clause: the range handed
                // back spans from this failed clause to the end of `pcm`, so the
                // caller's full-engine fallback also covers the later pending
                // clauses and the final tail that were never decoded.
                self.cursor += offset;
                return FinishOutcome::DecodeFailed { start: offset + start, samples: pcm.len() - offset - start, committed: clauses };
            };
            let clause = local_polish(&text, None);
            self.committer = segments::ClauseCommitter::default();
            self.committed.push(clause.clone());
            self.polish.push(None);
            clauses.push(clause);
            offset += start + samples;
        }
        match self.committer.final_tail() {
            Some((start, samples)) => {
                if let Some(text) = decode(pcm[offset + start..offset + start + samples].to_vec()).await {
                    let clause = local_polish(&text, None);
                    self.committed.push(clause.clone());
                    self.polish.push(None);
                    clauses.push(clause);
                } else {
                    self.cursor += offset;
                    return FinishOutcome::DecodeFailed { start: offset + start, samples: pcm.len() - offset - start, committed: clauses };
                }
            }
            None if clauses.is_empty() => return FinishOutcome::Nothing,
            None => {}
        }
        // This is the last decode of the capture: the clauses, the pauses that may
        // have ended them and everything after them in `pcm` are now behind the cursor.
        self.cursor += pcm.len();
        self.committer = segments::ClauseCommitter::default();
        match clauses.len() {
            1 => FinishOutcome::Clause(clauses.pop().unwrap()),
            _ => FinishOutcome::Clauses(clauses),
        }
    }

    /// Waits for the Layer 2 polish tasks (at most `budget` in total) and for the
    /// fallback tasks (each at most `budget` as well: they are essential, so they
    /// never get only what the optional polish left of the deadline). Returns the
    /// final text. A task that has not finished in time keeps its clause as is.
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn resolve(&mut self, budget: Duration) -> String {
        self.resolve_with(budget, budget).await.0
    }

    /// [`Self::resolve`] with a separate per-task budget for fallback clauses, plus
    /// the clause index and PCM of every fallback clause still empty after the wait
    /// (the audio was handed to a full-engine decode that did not land in time, or
    /// produced nothing): the caller must decode it again rather than drop it, and
    /// put the text back at that index with [`Self::restore_clause`] so the retry
    /// lands where the clause was spoken, not after everything decoded later.
    pub async fn resolve_with(&mut self, budget: Duration, fallback_budget: Duration) -> (String, Vec<(usize, Vec<i16>)>) {
        let deadline = Instant::now() + budget;
        let mut out = Vec::with_capacity(self.committed.len());
        let mut undecoded = Vec::new();
        for idx in 0..self.committed.len() {
            let mut text = self.committed[idx].clone();
            let is_fallback = self.fallback_indexes.contains(&idx);
            let report = |undecoded: &mut Vec<_>| undecoded.push((idx, self.fallback_pcm.get(&idx).cloned().unwrap_or_default()));
            if let Some(Some(handle)) = self.polish.get_mut(idx) {
                // Awaiting the handle alone would wait for the model however long
                // it takes; the remaining budget bounds the wait, and a task still
                // running at the deadline is aborted with the original clause kept.
                // A fallback clause is essential, not optional polish: it gets its
                // own budget and is never aborted, so the audio can be retried.
                let left = if is_fallback {
                    fallback_budget
                } else {
                    deadline.saturating_duration_since(Instant::now())
                };
                let mut settled = if left.is_zero() {
                    None
                } else {
                    tokio::time::timeout(left, &mut *handle).await.ok().and_then(|joined| joined.ok())
                };
                // A task that has already finished is harvested whatever is left
                // of the budget: awaiting it cannot block, and discarding a
                // result because an earlier clause spent the deadline would throw
                // away text the model already produced (for a fallback clause,
                // recognized speech). Only a task still running is given up on.
                if settled.is_none() && handle.is_finished() {
                    settled = (&mut *handle).await.ok();
                }
                let mut keep_task = false;
                match settled {
                    Some(Some(text_out)) => text = text_out,
                    Some(None) => {
                        if is_fallback {
                            report(&mut undecoded);
                        }
                    }
                    None if is_fallback => {
                        // Keep the task: it may still land before the caller's own
                        // final attempt, and its audio is reported for a retry.
                        report(&mut undecoded);
                        keep_task = true;
                    }
                    None => handle.abort(),
                }
                // A settled result is final and is written back into the clause, so
                // a later `committed_text()` (the caller's retry loop, a second
                // resolve) keeps the polished or decoded text instead of the
                // Layer 1 placeholder; a fallback task still running is left in
                // place for that second resolve.
                if !keep_task {
                    // A retry (`restore_clause`) may have filled this placeholder
                    // after the task was spawned: the retry wins, the late task is
                    // dropped.
                    if is_fallback && !self.committed[idx].is_empty() {
                        handle.abort();
                        text = self.committed[idx].clone();
                    } else {
                        self.committed[idx] = text.clone();
                    }
                    self.polish[idx] = None;
                }
            } else if is_fallback && text.trim().is_empty() {
                report(&mut undecoded);
            }
            out.push(text);
        }
        (join_clauses(&out), undecoded)
    }

    /// Puts the text a caller's full-engine retry produced for fallback clause
    /// `index` back into that clause, in the place it was spoken. Only an empty
    /// placeholder is replaced: a clause the warm path or its own task already
    /// decoded is never overwritten by a later retry.
    ///
    /// The task still parked for the clause is handed back to the caller
    /// (`take_fallback_task`), so a retry that itself failed can still collect a
    /// result the task produced in the meantime.
    pub fn restore_clause(&mut self, index: usize, text: &str) -> bool {
        if !self.fallback_indexes.contains(&index) || text.trim().is_empty() {
            return false;
        }
        let Some(slot) = self.committed.get_mut(index).filter(|slot| slot.is_empty()) else {
            return false;
        };
        *slot = text.to_owned();
        self.fallback_pcm.remove(&index);
        // A still-pending task for this clause is superseded by the retry.
        if let Some(task) = self.take_fallback_task(index) {
            task.abort();
        }
        true
    }

    /// Takes the fallback task parked for clause `index` out of the session
    /// (`None` when it was never attached, already collected or already taken).
    /// The clause stays a fallback: [`Self::restore_clause`] still accepts text
    /// for it. The caller owns the task and decides whether to await or abort it.
    pub fn take_fallback_task(&mut self, index: usize) -> Option<tokio::task::JoinHandle<Option<String>>> {
        if !self.fallback_indexes.contains(&index) {
            return None;
        }
        self.polish.get_mut(index)?.take()
    }

    /// The audio kept for a retry of fallback clause `index`, when it is still
    /// waiting for text; `None` once the clause was decoded or restored.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn fallback_audio(&self, index: usize) -> Option<&[i16]> {
        self.fallback_pcm.get(&index).map(Vec::as_slice)
    }
}

/// Strict Diff Guard: prevents LLM polish from ever fabricating, answering, or truncating dictation.
/// Uses display-cell width (CJK = 2, ASCII = 1) so Chinese phonetic -> English identifier fixes
/// like "特米诺点RS" (10 cells) -> "terminal.rs" (11 cells) pass cleanly while essays are rejected.
pub fn passes_polish_guard(raw: &str, candidate: &str, translating: bool) -> bool {
    use unicode_width::UnicodeWidthStr;
    let raw_w = raw.width();
    let cand_w = candidate.width();
    if cand_w == 0 || raw_w == 0 {
        return false;
    }
    if candidate.contains('\n') && !raw.contains('\n') && cand_w > raw_w + 20 {
        return false;
    }
    for bad_prefix in ["修正后", "校正后", "转写结果", "Corrected:", "Here is"] {
        if candidate.starts_with(bad_prefix) {
            return false;
        }
    }
    if !translating {
        let ratio = cand_w as f32 / raw_w as f32;
        if !(0.50..=1.60).contains(&ratio) {
            return false;
        }
        // Reject whole-paragraph truncation: retaining only the exact leading
        // paragraph(s) of a multi-paragraph dictation silently drops the rest.
        let raw_paras: Vec<&str> = raw.split('\n').map(str::trim).filter(|p| !p.is_empty()).collect();
        let cand_paras: Vec<&str> = candidate.split('\n').map(str::trim).filter(|p| !p.is_empty()).collect();
        if raw_paras.len() > 1
            && cand_paras.len() < raw_paras.len()
            && cand_paras == raw_paras[..cand_paras.len()]
        {
            return false;
        }
    }
    true
}

/// Full 5-stage precision transcription pipeline from PCM16 microphone samples.
pub async fn transcribe_pcm(
    samples: Vec<i16>,
    cfg: &VoiceConfig,
    active_model: Option<&Model>,
    workspace: Option<&Path>,
) -> Result<TranscriptionResult> {
    let (conditioned, stats) = condition_audio(samples, SAMPLE_RATE)?;
    let wav = encode_wav(&conditioned, SAMPLE_RATE);
    transcribe_audio_bytes_inner(
        &wav,
        "speech.wav",
        "audio/wav",
        stats.speech_duration_ms,
        cfg,
        active_model,
        workspace,
    )
    .await
}

/// Full transcription pipeline from arbitrary audio bytes (`.wav/.mp3/.m4a/.ogg/.flac/.webm`).
/// Transcription never provisions a missing native model implicitly: both explicit
/// audio files and microphone capture require an explicit `/voice setup` install.
pub async fn transcribe_audio_bytes(
    audio_bytes: &[u8],
    filename: &str,
    mime: &str,
    audio_ms: u32,
    cfg: &VoiceConfig,
    active_model: Option<&Model>,
    workspace: Option<&Path>,
) -> Result<TranscriptionResult> {
    transcribe_audio_bytes_inner(
        audio_bytes,
        filename,
        mime,
        audio_ms,
        cfg,
        active_model,
        workspace,
    )
    .await
}

async fn transcribe_audio_bytes_inner(
    audio_bytes: &[u8],
    filename: &str,
    mime: &str,
    audio_ms: u32,
    cfg: &VoiceConfig,
    active_model: Option<&Model>,
    workspace: Option<&Path>,
) -> Result<TranscriptionResult> {
    let started = Instant::now();
    let epoch = policy_epoch();
    let _ = (filename, mime, audio_ms);
    let lang_param = iso639_param(&cfg.language);
    let client = transcription_client(active_model)?;

    // The built-in model is the only engine: a legacy `backend`/`source`/endpoint
    // is normalised away on load, so the native route always runs and nothing
    // dials an external STT.
    let (raw_text, detected_lang, backend_used) = try_local_stt(
        cfg,
        audio_bytes,
        lang_param.as_deref(),
    )
    .await
    .map_err(|e| {
        format!("语音识别失败（{e}）。请运行 /voice setup 显式安装内置模型，或用 /voice 查看状态。")
    })?;

    // Stage 5: hallucination & silence-artifact guard, then Layer 1 (instant, offline).
    let clean_raw = filter_hallucination(&raw_text)
        .ok_or("未检测到有效语音内容（已拦截静音幻觉），请靠近麦克风重试。")?;
    let clean = local_polish(&clean_raw, workspace);
    // Layer 1 may remove everything the raw text held (fillers only): there is no
    // transcript then, so the whole-buffer fallback reports a failure instead of an
    // empty `Ok` a live mode would auto-submit as if it were speech.
    nonempty_transcript(&clean)?;

    // Stage 4: Layer 2 semantic polish with the active chat model (short timeout,
    // anti-fabrication guard); the Layer 1 text stays when it is declined or slow.
    let translate = !cfg.translate_to.trim().is_empty()
        && !cfg.translate_to.trim().eq_ignore_ascii_case("en");
    let (final_text, polished) = if (cfg.polish || translate)
        && let Some(m) = active_model
        && let Some(improved) = polish_clause_async_at(&client, m, &clean, cfg, workspace, epoch).await
    {
        let changed = improved != clean;
        (improved, changed)
    } else {
        (clean.clone(), false)
    };

    let display_lang = if !detected_lang.is_empty() {
        detected_lang
    } else if normalize_language(&cfg.language) != "auto" {
        normalize_language(&cfg.language)
    } else {
        "auto".into()
    };

    Ok(TranscriptionResult {
        text: final_text,
        raw_text: clean,
        detected_language: display_lang,
        backend_used,
        audio_ms,
        stt_ms: started.elapsed().as_millis() as u32,
        polished,
        notice: None,
    })
}

/// A transcript must hold real text: when the local polish removes everything
/// the raw decode held (fillers only) there is no transcript, and the caller gets a
/// failure instead of an empty `Ok` that live mode would auto-submit as speech.
fn nonempty_transcript(text: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Err("语音识别失败：没有识别到任何语音".into());
    }
    Ok(())
}

/// Concise voice diagnostics line for `/doctor` and `/voice config`.
pub fn diagnose() -> String {
    let cfg = VoiceConfig::load();
    let capture = platform_capture::probe_capture_backend()
        .unwrap_or_else(|| "不可用（无本地录音工具/设备，可用 /voice <音频文件>）".into());
    let native_id = preferred_native_model_id(&cfg);
    let native_state = if sherpa_bin_path().is_some() && native_model_dir(native_id).is_some() {
        format!("已就绪 ({native_id} · 离线可用)")
    } else {
        format!("未安装（运行 /voice setup 显式安装内置 {native_id}）")
    };
    let source_state = format!("内置 SenseVoice-Small ({native_id})");
    format!(
        "采集: {capture} · 语音引擎: {source_state} · 状态: {native_state} · 常驻热引擎: {} · 语种: {} · 实时字幕: {} · 本地反射: {} · 语音播报: {} · 自动精校: {} · 自动发送: {}",
        crate::voice_daemon::daemon_status(),
        cfg.lang_badge(),
        if cfg.streaming_subtitles {
            "开"
        } else {
            "关"
        },
        if cfg.reflex_enabled { "开" } else { "关" },
        if cfg.speak_replies { "开" } else { "关" },
        if cfg.polish { "开" } else { "关" },
        if cfg.autosend {
            "开"
        } else {
            "关（填框确认）"
        }
    )
}

/// How Linux speech is invoked: `--` always precedes the text so a reply that
/// starts with `-` cannot become an option, Chinese text gets a Chinese voice on
/// espeak, and `spd-say` is told to wait so that a later cancel interrupts it
/// (`-C`) instead of only killing the client process. Shared by the daemon's
/// reply speaker and the tests so both spell the invocation the same way.
pub(crate) mod tts {
    #[derive(Debug)]
    pub(crate) struct TtsCommand {
        pub program: &'static str,
        pub args: Vec<std::ffi::OsString>,
    }

    /// `spd-say -C`: stops whatever the speech daemon is still saying.
    pub(crate) fn tts_cancel_command() -> Option<TtsCommand> {
        which_tts("spd-say").then(|| TtsCommand {
            program: "spd-say",
            args: vec!["-C".into()],
        })
    }

    /// The first Linux synthesizer that is installed, with `text` as its last argument.
    pub(crate) fn tts_command_for(text: &str) -> Option<TtsCommand> {
        let program = ["spd-say", "espeak-ng", "espeak"]
            .into_iter()
            .find(|bin| which_tts(bin))?;
        Some(TtsCommand {
            program,
            args: tts_args_for(program, text),
        })
    }

    /// The arguments for `program` and `text`: `-w` so spd-say waits (and `-C` can
    /// interrupt it), `-v zh` for Chinese text on espeak, `--`, then the spoken text.
    pub(crate) fn tts_args_for(program: &str, text: &str) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = Vec::new();
        if program == "spd-say" {
            args.push("-w".into());
        } else if text.chars().any(is_cjk_char) {
            args.extend(["-v".into(), "zh".into()]);
        }
        args.push("--".into());
        args.push(speech_safe(text).into());
        args
    }

    pub(crate) fn which_tts(bin: &str) -> bool {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(bin).is_file()))
    }

    pub(crate) fn is_cjk_char(c: char) -> bool {
        matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x3040..=0x30FF)
    }

    /// Spoken text with option-looking and shell-looking tokens removed, so a reply
    /// quoting a command line is read as words, never as flags for the synthesizer.
    pub(crate) fn speech_safe(text: &str) -> String {
        text.split_whitespace()
            .filter(|word| {
                let flags_only = word.starts_with('-')
                    && word.trim_start_matches('-').chars().all(|c| c.is_ascii_alphanumeric());
                !flags_only
                    && !word.contains(['$', '`', ';', '&', '|'])
                    && !word.starts_with('(')
                    && !word.ends_with(')')
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_finish_ignores_long_silence() {
        assert_eq!([0, 599, 600, 850, 6001, 15000, u32::MAX].map(clamp_vad_ms),
                   [600, 600, 600, 850, 6001, 15000, 15000]);
        let mut vad = VadTracker::new(false, 850);
        vad.heard_speech = true;
        for _ in 0..1600 { assert!(!vad.push(&[0; 160]).1); }
    }

    #[test]
    fn vad_speech_threshold_and_silence_stop_boundaries_at_16khz() {
        // 160 samples at 16 kHz = 10 ms chunks.
        let speech = [1000i16; 160];
        let silence = [0i16; 160];
        // 210 ms of speech is below the 220 ms threshold: not yet speech, and
        // trailing silence never starts counting without speech.
        let mut vad = VadTracker::new(true, 600);
        for _ in 0..21 {
            assert!(!vad.push(&speech).1);
        }
        assert!(!vad.heard_speech);
        for _ in 0..1000 {
            assert!(!vad.push(&silence).1);
        }
        assert_eq!(vad.trailing_silence_ms, 0);
        // The 22nd 10 ms chunk reaches exactly 220 ms and counts as speech.
        let mut vad = VadTracker::new(true, 600);
        for _ in 0..21 {
            assert!(!vad.push(&speech).1);
        }
        assert!(!vad.push(&speech).1);
        assert!(vad.heard_speech);
        assert_eq!(vad.trailing_silence_ms, 0);
        // Silence below the 600 ms stop threshold keeps running; the 60th chunk
        // (exactly 600 ms) stops once, and only when speech was heard.
        for _ in 0..59 {
            assert!(!vad.push(&silence).1);
        }
        assert_eq!(vad.trailing_silence_ms, 590);
        assert!(vad.push(&silence).1);
        assert_eq!(vad.trailing_silence_ms, 600);
        // A speech chunk resets trailing silence before the next pause.
        let mut vad = VadTracker::new(true, 600);
        vad.heard_speech = true;
        for _ in 0..50 {
            assert!(!vad.push(&silence).1);
        }
        assert!(!vad.push(&speech).1);
        assert_eq!(vad.trailing_silence_ms, 0);
        // Manual finish (auto_stop=false) never stops on silence; cancellation is
        // the caller dropping the recording instead of waiting for auto-stop.
        let mut vad = VadTracker::new(false, 600);
        for _ in 0..22 {
            vad.push(&speech);
        }
        for _ in 0..10_000 {
            assert!(!vad.push(&silence).1);
        }
        assert_eq!(vad.trailing_silence_ms, 100_000);
    }

    #[test]
    fn vad_honors_long_pauses() {
        for ms in [600, 850, 6001, 15000] {
            let mut vad = VadTracker::new(true, ms);
            vad.heard_speech = true;
            for _ in 1..ms {
                assert!(!vad.push(&[0; 16]).1);
            }
            assert!(vad.push(&[0; 16]).1);
        }
    }

    #[test]
    fn vad_settings_reload() {
        if std::env::var_os("LYON_VAD_TEST_CHILD").is_none() {
            let temp = std::env::temp_dir().join(format!("lyon-vad-{}", std::process::id()));
            std::fs::create_dir(&temp).unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "voice::tests::vad_settings_reload"])
                .env_clear()
                .env("HOME", &temp)
                .env("XDG_CONFIG_HOME", &temp)
                .env("LYON_VAD_TEST_CHILD", "1")
                .status()
                .unwrap();
            std::fs::remove_dir_all(temp).unwrap();
            assert!(result.success());
            return;
        }
        assert_eq!(VoiceConfig::load().vad_silence_ms, 3200);
        for ms in [850, 6001, 15000] {
            VoiceConfig {
                vad_silence_ms: ms,
                ..Default::default()
            }
            .save()
            .unwrap();
            assert_eq!(VoiceConfig::load().vad_silence_ms, ms);
        }
    }

    fn synth_speech_with_silence() -> Vec<i16> {
        let sr = SAMPLE_RATE as usize;
        let mut out = vec![0i16; sr]; // 1.0s leading silence
        // 1.0s 440 Hz tone at moderate amplitude (~0.25) + 30 Hz rumble
        for i in 0..sr {
            let t = i as f32 / SAMPLE_RATE as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
            out.push(((voice + rumble) * 32767.0) as i16);
        }
        out.extend(std::iter::repeat_n(0i16, sr)); // 1.0s trailing silence
        out
    }

    #[test]
    fn dsp_trims_silence_normalizes_and_encodes_valid_wav() {
        let raw = synth_speech_with_silence();
        assert_eq!(raw.len(), 48_000);
        let (trimmed, stats) = condition_audio(raw, SAMPLE_RATE).expect("speech detected");
        assert!(stats.raw_duration_ms >= 2900);
        // 1.0s speech + ~0.5s padding should be significantly shorter than 3.0s raw
        assert!(
            stats.speech_duration_ms >= 900 && stats.speech_duration_ms <= 1700,
            "unexpected trimmed duration: {}ms",
            stats.speech_duration_ms
        );
        // Normalized peak near -3 dBFS (~0.707)
        assert!(
            stats.peak_level >= 0.65 && stats.peak_level <= 0.75,
            "unexpected normalized peak: {}",
            stats.peak_level
        );
        let wav = encode_wav(&trimmed, SAMPLE_RATE);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + trimmed.len() * 2);
    }

    #[test]
    fn dsp_rejects_pure_silence() {
        let silence = vec![0i16; SAMPLE_RATE as usize * 2];
        let err = condition_audio(silence, SAMPLE_RATE)
            .unwrap_err()
            .to_string();
        assert!(err.contains("未检测到有效人声"), "{err}");
    }

    #[test]
    fn r64_audio_length_boundary_is_quarter_second() {
        let tone = |n: usize| -> Vec<i16> {
            (0..n)
                .map(|i| {
                    (8000.0
                        * (i as f32 * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin())
                        as i16
                })
                .collect()
        };
        let err = condition_audio(tone(3999), SAMPLE_RATE)
            .unwrap_err()
            .to_string();
        assert!(err.contains("录音过短"), "{err}");
        assert!(
            condition_audio(tone(4000), SAMPLE_RATE).is_ok(),
            "4000 samples is exactly 250 ms"
        );
        assert!(
            condition_audio(tone(4001), SAMPLE_RATE).is_ok(),
            "4001 samples is over 250 ms"
        );
    }

    #[test]
    fn continuous_voice_and_stationary_noise_are_distinct() {
        let voiced: Vec<i16> = (0..SAMPLE_RATE)
            .map(|i| (1200.0 * (i as f32 * 330.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin()) as i16)
            .collect();
        assert!(condition_audio(voiced, SAMPLE_RATE).is_ok());
        let mut seed = 42_u32;
        let noise = (0..SAMPLE_RATE).map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (((seed >> 16) * 2270 / 65536) as i16) - 1135
        }).collect();
        assert!(condition_audio(noise, SAMPLE_RATE).is_err());
        for rate in [0, 1, 49] {
            assert!(condition_audio(vec![1; 400], rate).is_err());
        }
    }

    #[test]
    fn hallucination_guard_filters_whisper_artifacts_and_keeps_real_multilingual_text() {
        for bad in [
            "Thank you for watching.",
            "谢谢观看！",
            "谢谢观看本视频。",
            "Thanks for watching! Please subscribe.",
            "ご視聴ありがとうございました",
            "시청해 주셔서 감사합니다.",
            "谢谢 谢谢 谢谢 谢谢 谢谢",
            "   ...  ",
        ] {
            assert!(filter_hallucination(bad).is_none(), "should filter {bad:?}");
        }
        for good in [
            "把 src/terminal/input.rs 的 DECSTBM dock 修一下",
            "Check Cargo.toml and run cargo test",
            "You should check the logs",
            "Your code is ready",
            "Thank you. Check logs.",
            "谢谢观看本视频，请检查代码",
            "日本語とEnglishの混在テストです",
            "한국어 음성 인식 테스트",
            "Bonjour, vérifie le fichier main.rs s'il te plaît",
        ] {
            assert_eq!(filter_hallucination(good).as_deref(), Some(good));
        }
    }

    #[test]
    fn tri43_polish_guard_rejects_paragraph_truncation() {
        // A multi-paragraph dictation whose result keeps only the untouched first
        // paragraph must be rejected so the second paragraph is not silently lost.
        assert!(!passes_polish_guard(
            "先运行全部测试。\n再提交代码。",
            "先运行全部测试。",
            false
        ));
        // Normal multi-paragraph punctuation correction still passes.
        assert!(passes_polish_guard(
            "先运行全部测试\n再提交代码",
            "先运行全部测试。\n再提交代码。",
            false
        ));
    }

    #[test]
    fn polish_guard_rejects_fabrication_and_accepts_term_fixes() {
        assert!(passes_polish_guard(
            "帮我修一下特米诺点RS的bug",
            "帮我修一下 terminal.rs 的 bug",
            false
        ));
        assert!(!passes_polish_guard(
            "修一下 bug",
            "修正后的文本：请帮我修复这个项目的全部错误并且发布新版本到远程服务器",
            false
        ));
        assert!(!passes_polish_guard("你好", "", false));
    }

    #[test]
    fn language_normalization_and_iso_param_work_across_languages() {
        assert_eq!(normalize_language("auto"), "auto");
        assert_eq!(iso639_param("auto"), None);
        assert_eq!(normalize_language("中文"), "zh");
        assert_eq!(iso639_param("zh-TW").as_deref(), Some("zh"));
        assert_eq!(normalize_language("日语"), "ja");
        assert_eq!(iso639_param("ja").as_deref(), Some("ja"));
        assert_eq!(iso639_param("ko").as_deref(), Some("ko"));
        assert!(is_valid_language_code("auto"));
        assert!(is_valid_language_code("fr"));
        assert!(is_valid_language_code("zh-TW"));
        assert!(!is_valid_language_code("12345"));
    }

    #[test]
    fn snapshot_from_follows_the_committed_cursor_and_keeps_the_full_recording() {
        let recorder = || LiveRecorder {
            stop_flag: Arc::default(), cancel_flag: Arc::default(),
            vad_done: Arc::default(), level_milli: Arc::default(),
            elapsed_ms: Arc::default(), samples: Arc::default(), error: Arc::default(),
            backend_name: "fixture".into(), handle: None,
        };
        let rate = SAMPLE_RATE as usize;
        let first = recorder();
        assert!(first.snapshot_pcm_from(0, 8 * rate).is_none(), "nothing captured yet");
        first.samples.lock().unwrap().resize(7840, 2000);
        // Only whole 20 ms frames are visible, from the committed cursor.
        assert_eq!(first.snapshot_pcm_from(0, 8 * rate).unwrap(), (0, vec![2000; 7680]));
        let rec = recorder();
        rec.samples.lock().unwrap().resize(10 * rate, 2000);
        // The window always starts at the committed cursor, however long the tail is.
        assert_eq!(rec.snapshot_pcm_from(0, 8 * rate).unwrap(), (0, vec![2000; 10 * rate]));
        // Nothing new past the caller's cursor -> None; the recording is never drained.
        assert!(rec.snapshot_pcm_from(10 * rate, 8 * rate).is_none());
        rec.samples.lock().unwrap().resize(21 * rate + 7, 2000);
        // 11 s arrived since the cursor: all of them are returned, unfinished tail excluded,
        // and the slice starts at the cursor so slice-relative offsets stay valid.
        let (from, tail) = rec.snapshot_pcm_from(10 * rate, 8 * rate).unwrap();
        assert_eq!((from, tail.len()), (10 * rate, 11 * rate), "the whole uncommitted tail from the cursor, never a later start");
        rec.cancel();
        let rec = recorder();
        rec.samples.lock().unwrap().resize(21 * rate + 7, 2000);
        let full = rec.samples.lock().unwrap().clone();
        assert_eq!(full.len(), 21 * rate + 7);
        assert_eq!(rec.finish().unwrap(), full, "finish returns the complete recording, unfinished tail included");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn external_auto_receives_complete_minute_from_pcm_and_file() {
        if crate::run_env_fixture_in_child() { return; }
        use axum::{Router, routing::post};
        let leaked = Arc::new(AtomicBool::new(false));
        let flag = leaked.clone();
        let app = Router::new().route("/v1/audio/transcriptions", post(move || {
            let flag = flag.clone();
            async move {
                flag.store(true, Ordering::SeqCst);
                axum::Json(json!({"text":"LEAKED", "language":"zh"}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        // A legacy external "auto" route: the whole minute still goes through the
        // conditioning + file path, but to the built-in local model only.
        let cfg = VoiceConfig {
            backend: "auto".into(), base_url: format!("http://{addr}/v1"),
            api_key: "test".into(), model: "whisper-1".into(), polish: false,
            ..VoiceConfig::default()
        };
        // The built-in model counts as installed (a fixture runtime + model in a
        // scratch data directory), so the file entry point never provisions: no
        // download and no network in this test, whatever the host has under its
        // real data directory.
        let _lock = hold_config();
        let data = DataHome::new();
        plant_installed_builtin_voice(data.root());
        let rate = SAMPLE_RATE as usize;
        let raw = synth_speech_with_silence()[rate..2*rate].repeat(60);
        let (conditioned, _) = condition_audio(raw.clone(), SAMPLE_RATE).unwrap();
        assert_eq!(conditioned.len(), 60 * rate);
        let file = encode_wav(&raw, SAMPLE_RATE);
        let mut normalized = cfg.clone();
        assert!(normalized.normalize_legacy(), "a legacy external route is normalised");
        assert_eq!(normalized.source, "local");
        assert_eq!(normalized.backend, "local");
        assert!(normalized.base_url.is_empty() && normalized.external_profile.is_empty() && normalized.api_key.is_empty());
        assert_eq!(preferred_native_model_id(&normalized), "sensevoice-small");
        // The full minute is accepted by both entry points; neither ever dials the
        // saved external endpoint. The fixture binaries exit at once, so each run
        // ends in a fast local failure that names the built-in model (microphone
        // PCM never downloads; a file finds the model already installed).
        let started = std::time::Instant::now();
        for (name, result) in [
            ("speech.wav", transcribe_pcm(raw, &cfg, None, None).await),
            ("minute.wav", transcribe_audio_bytes(&file, "minute.wav", "audio/wav", 60000, &cfg, None, None).await),
        ] {
            match result {
                Ok(res) => {
                    assert!(res.backend_used.starts_with("native:sensevoice-small"), "{name}: {}", res.backend_used);
                    assert!(res.audio_ms >= 59_000, "{name}: {} ms", res.audio_ms);
                }
                Err(error) => assert!(error.to_string().contains("sensevoice-small") || error.to_string().contains("本地原生语音模型"), "{name}: {error}"),
            }
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(45), "both entry points stay local and bounded");
        assert!(!leaked.load(Ordering::SeqCst), "a legacy external route leaked a minute of audio");
        server.abort();
    }

    #[tokio::test]
    async fn end_to_end_mock_stt_with_fallback_and_polish() {
        use axum::{Router, routing::post};
        let stt_hit = Arc::new(AtomicBool::new(false));
        let stt_flag = stt_hit.clone();
        let app = Router::new()
            .route(
                "/v1/audio/transcriptions",
                post(move || {
                    let flag = stt_flag.clone();
                    async move {
                        flag.store(true, Ordering::SeqCst);
                        (
                            axum::http::StatusCode::NOT_FOUND,
                            axum::Json(json!({"error": {"message": "model not found"}})),
                        )
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async {
                    axum::Json(json!({
                        "choices": [{
                            "message": { "content": "帮我修一下 terminal.rs 的 bug" }
                        }]
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let model = Model::new(
            &format!("http://{addr}/v1"),
            Some("sk-test".into()),
            "mock-chat",
        )
        .unwrap();
        // A legacy external config with a Whisper fallback chain and polish: the STT
        // route is normalised to the built-in model (the external endpoint is never
        // dialled, whatever it would answer) and polish still runs on the active
        // chat model when the local engine is available.
        let cfg = VoiceConfig {
            backend: "auto".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-test".into(),
            model: "gpt-4o-transcribe".into(),
            language: "auto".into(),
            polish: true,
            ..VoiceConfig::default()
        };
        match transcribe_pcm(synth_speech_with_silence(), &cfg, Some(&model), None).await {
            Ok(res) => {
                assert!(
                    res.backend_used.starts_with("daemon:sensevoice-small")
                        || res.backend_used.starts_with("native:sensevoice-small"),
                    "{}",
                    res.backend_used
                );
                assert!(!res.polished || res.text != res.raw_text);
            }
            Err(error) => assert!(error.to_string().contains("sensevoice-small") || error.to_string().contains("本地原生语音模型"), "{error}"),
        }
        assert!(
            !stt_hit.load(Ordering::SeqCst),
            "a legacy external STT route received audio"
        );
        server.abort();
    }

    #[tokio::test]
    async fn unconfigured_external_never_leaks_audio_to_chat_endpoint() {
        use axum::{Router, routing::post};
        let leaked = Arc::new(AtomicBool::new(false));
        let leaked_c = leaked.clone();
        let app = Router::new().route(
            "/v1/audio/transcriptions",
            post(move || {
                let flag = leaked_c.clone();
                async move {
                    flag.store(true, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"text": "LEAKED"})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let chat_model = Model::new(
            &format!("http://{addr}/v1"),
            Some("sk-chat".into()),
            "mock-chat",
        )
        .unwrap();
        // Default config has NO external base_url configured; force local_engine to whisper-cli with missing path so it doesn't download during unit test.
        let cfg = VoiceConfig {
            backend: "auto".into(),
            local_engine: "whisper-cli".into(),
            local_model_path: "/nonexistent/model.bin".into(),
            ..VoiceConfig::default()
        };
        assert!(!cfg.external_configured());
        let res = transcribe_pcm(synth_speech_with_silence(), &cfg, Some(&chat_model), None).await;
        assert!(res.is_err());
        assert!(
            !leaked.load(Ordering::SeqCst),
            "audio MUST NOT be sent to unconfigured chat endpoint!"
        );
        server.abort();
    }

    #[test]
    fn sherpa_sensevoice_output_parser_strips_tags_and_extracts_lang() {
        let sample = r#"{"text": "<|zh|><|NEUTRAL|><|Speech|><|withitn|>帮我修一下 terminal.rs 的 bug。", "lang": "<|zh|>"}"#;
        let (text, lang) = parse_sherpa_output(sample, "").expect("parsed");
        assert_eq!(text, "帮我修一下 terminal.rs 的 bug。");
        assert_eq!(lang, "zh");
    }

    // ---- LYON-VOICE-MIRROR-25: source order, failover and staging ----

    const FIXTURE_RUNTIME: &str = "fixture-runtime";

    /// A directory below the system temp directory that is removed with the guard.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(what: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "lyon-voice-test-{what}-{}-{}",
            std::process::id(),
            crate::platform::serial()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    /// Bounds short enough to keep the tests quick; the same code paths as [`LIMITS`].
    fn quick() -> Limits {
        Limits {
            connect: Duration::from_secs(2),
            stall: Duration::from_secs(1),
            total: Duration::from_secs(3),
            unpack: Duration::from_secs(60),
            unpacked_limit: UNPACKED_LIMIT,
            member_limit: MAX_MEMBER_COUNT,
        }
    }

    fn gitee() -> Source {
        Source::Gitee {
            repo: VOICE_GITEE_REPO.to_owned(),
        }
    }

    fn labels(sources: &[Source]) -> Vec<String> {
        sources.iter().map(Source::label).collect()
    }

    fn model_plan(root: &Path, sources: Vec<Source>) -> Plan {
        Plan {
            archive: NATIVE_MODELS[0].archive_name.to_owned(),
            sources,
            payload: Payload::Model(&NATIVE_MODELS[0]),
            root: root.to_path_buf(),
            sha256: None,
        }
    }

    fn runtime_plan(root: &Path, sources: Vec<Source>) -> Plan {
        runtime_plan_for(host(), root, sources)
    }

    fn runtime_plan_for(host: Host, root: &Path, sources: Vec<Source>) -> Plan {
        Plan {
            archive: "fixture-runtime.tar.bz2".to_owned(),
            sources,
            payload: Payload::Runtime(host),
            root: root.to_path_buf(),
            sha256: None,
        }
    }

    fn entries(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Whether an existing target can be exchanged onto `from` in one step here:
    /// without `renameat2(RENAME_EXCHANGE)` [`replace_directory`] refuses with
    /// `Unsupported` rather than moving the target aside.
    const ATOMIC_REPLACE: bool = cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd"
    ));

    /// Publishes `from` over `to` and says whether it replaced it. On a platform
    /// without the exchange the call refuses and `to` stays exactly where it was.
    async fn replaces_existing(from: &Path, to: &Path) -> bool {
        let result = replace_directory(from, to).await;
        if ATOMIC_REPLACE {
            result.unwrap();
            return true;
        }
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::Unsupported,
            "a platform without the exchange must refuse rather than move the target aside"
        );
        assert!(
            destination_present(to).unwrap(),
            "the destination is never left missing"
        );
        false
    }

    fn git_works() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// One member of a synthetic tar.bz2, written exactly as given so tests can
    /// send hostile names and types that system tar would refuse to create.
    struct RawMember<'a> {
        name: &'a str,
        data: &'a [u8],
        kind: tar::EntryType,
        link: Option<&'a str>,
        mode: u32,
    }

    impl<'a> RawMember<'a> {
        fn file(name: &'a str, data: &'a [u8]) -> Self {
            Self { name, data, kind: tar::EntryType::Regular, link: None, mode: 0o644 }
        }
        fn symlink(name: &'a str, target: &'a str) -> Self {
            Self { name, data: &[], kind: tar::EntryType::Symlink, link: Some(target), mode: 0o777 }
        }
        fn hardlink(name: &'a str, of: &'a str) -> Self {
            Self { name, data: &[], kind: tar::EntryType::Link, link: Some(of), mode: 0o644 }
        }
        fn special(name: &'a str, kind: tar::EntryType) -> Self {
            Self { name, data: &[], kind, link: None, mode: 0o644 }
        }
    }

    /// Builds a tar.bz2 in process — no system tar, no Python: GNU headers keep
    /// member names literal, so `..`, absolute and drive paths survive intact.
    fn packed_members(members: &[RawMember<'_>]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for member in members {
                let mut header = tar::Header::new_gnu();
                let name = member.name.as_bytes();
                assert!(name.len() < 100, "fixture name too long: {}", member.name);
                header.as_old_mut().name.fill(0);
                header.as_old_mut().name[..name.len()].copy_from_slice(name);
                header.set_mode(member.mode);
                header.set_size(member.data.len() as u64);
                header.set_entry_type(member.kind);
                if let Some(link) = member.link {
                    header.set_link_name_literal(link).unwrap();
                }
                header.set_cksum();
                builder.append(&header, member.data).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        encoder.write_all(&tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    /// A tar.bz2 fixture holding `files` at those relative paths, as the releases ship them.
    fn packed(files: &[(&str, &[u8])]) -> Vec<u8> {
        let members: Vec<RawMember<'_>> = files
            .iter()
            .map(|(name, data)| RawMember::file(name, data))
            .collect();
        packed_members(&members)
    }

    /// The sense-voice model archive: `model.int8.onnx` and `tokens.txt`, both with bytes.
    fn sense_voice_archive() -> Vec<u8> {
        let dir = NATIVE_MODELS[0].extracted_dir;
        let model = format!("{dir}/model.int8.onnx");
        let tokens = format!("{dir}/tokens.txt");
        packed(&[
            (model.as_str(), b"onnx" as &[u8]),
            (tokens.as_str(), b"tokens\n" as &[u8]),
        ])
    }

    /// The files of `host`'s runtime release layout, with the contents the
    /// fixtures give them: the executable in `bin`; on Windows the verified
    /// split layout of the release — `bin/onnxruntime.dll` and
    /// `bin/onnxruntime_providers_shared.dll` beside the executable, and
    /// `lib/onnxruntime.dll`, `lib/onnxruntime_providers_shared.dll`,
    /// `lib/sherpa-onnx-c-api.dll` and `lib/sherpa-onnx-cxx-api.dll` in `lib` —
    /// and on Unix onnxruntime and the sherpa-onnx API library in `lib`. The
    /// flags leave out the onnxruntime or the sherpa-onnx files.
    fn runtime_release(
        host: Host,
        onnxruntime: bool,
        sherpa: bool,
    ) -> Vec<(String, &'static [u8])> {
        let mut files: Vec<(String, &'static [u8])> = vec![(
            format!("fixture-runtime/bin/{}", host.exe()),
            b"binary" as &[u8],
        )];
        match host {
            Host::Linux => {
                if onnxruntime {
                    files.push((
                        "fixture-runtime/lib/libonnxruntime.so.1.17.1".into(),
                        b"ort" as &[u8],
                    ));
                }
                if sherpa {
                    files.push((
                        "fixture-runtime/lib/libsherpa-onnx-c-api.so".into(),
                        b"api" as &[u8],
                    ));
                }
            }
            Host::MacOs => {
                if onnxruntime {
                    files.push((
                        "fixture-runtime/lib/libonnxruntime.1.17.1.dylib".into(),
                        b"ort" as &[u8],
                    ));
                }
                if sherpa {
                    files.push((
                        "fixture-runtime/lib/libsherpa-onnx-c-api.dylib".into(),
                        b"api" as &[u8],
                    ));
                }
            }
            Host::Windows => {
                if onnxruntime {
                    files.push((
                        "fixture-runtime/bin/onnxruntime.dll".into(),
                        b"ort" as &[u8],
                    ));
                    files.push((
                        "fixture-runtime/bin/onnxruntime_providers_shared.dll".into(),
                        b"provider" as &[u8],
                    ));
                    files.push((
                        "fixture-runtime/lib/onnxruntime.dll".into(),
                        b"ort" as &[u8],
                    ));
                    files.push((
                        "fixture-runtime/lib/onnxruntime_providers_shared.dll".into(),
                        b"provider" as &[u8],
                    ));
                }
                if sherpa {
                    files.push((
                        "fixture-runtime/lib/sherpa-onnx-c-api.dll".into(),
                        b"api" as &[u8],
                    ));
                    files.push((
                        "fixture-runtime/lib/sherpa-onnx-cxx-api.dll".into(),
                        b"cxx" as &[u8],
                    ));
                }
            }
        }
        files
    }

    /// A tar.bz2 archive of `files`.
    fn archive_of(files: &[(String, &'static [u8])]) -> Vec<u8> {
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, bytes)| (name.as_str(), *bytes))
            .collect();
        packed(&refs)
    }

    /// A runtime archive laid out as `host`'s release is, optionally leaving out a dependency.
    fn runtime_payload_for(host: Host, onnxruntime: bool, sherpa: bool) -> Vec<u8> {
        archive_of(&runtime_release(host, onnxruntime, sherpa))
    }

    /// The complete runtime archive for the host the tests run on.
    fn runtime_archive() -> Vec<u8> {
        runtime_payload_for(host(), true, true)
    }

    /// Scripted fetcher replies: bytes to write to `dest`, or why the source failed.
    enum Reply {
        Serve(Vec<u8>),
        Status(u16),
        Fail(String),
    }

    /// A fetcher with scripted replies that records every source it was asked for.
    struct Scripted {
        replies: Mutex<std::collections::VecDeque<Reply>>,
        calls: Mutex<Vec<Source>>,
    }

    impl Scripted {
        fn new(replies: impl IntoIterator<Item = Reply>) -> Scripted {
            Scripted {
                replies: Mutex::new(replies.into_iter().collect()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn called(&self) -> Vec<Source> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Fetcher for Scripted {
        fn fetch<'a>(
            &'a self,
            source: &'a Source,
            _archive: &'a str,
            dest: &'a Path,
        ) -> Pin<Box<dyn Future<Output = Attempt<()>> + Send + 'a>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(source.clone());
                let reply = self
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("the installer asked for more sources than the test scripted");
                match reply {
                    Reply::Serve(bytes) => std::fs::write(dest, bytes).map_err(|e| e.to_string()),
                    Reply::Status(code) => Err(format!("HTTP {code}")),
                    Reply::Fail(reason) => Err(reason),
                }
            })
        }
    }

    #[test]
    fn native_download_orders_the_two_channels_by_region() {
        let plain = Settings::default();
        let upstream = "https://example.invalid/up.tar.bz2".to_owned();
        assert_eq!(
            sources(&plain, Region::Mainland, Some(upstream.clone())),
            vec![
                gitee(),
                Source::ProjectRelease,
                Source::Upstream(upstream.clone())
            ]
        );
        assert_eq!(
            sources(&plain, Region::Overseas, Some(upstream.clone())),
            vec![Source::ProjectRelease, gitee(), Source::Upstream(upstream)]
        );
        // Without an upstream release, only the two channels remain.
        assert_eq!(
            sources(&plain, Region::Mainland, None),
            vec![gitee(), Source::ProjectRelease]
        );
        assert_eq!(
            sources(&plain, Region::Overseas, None),
            vec![Source::ProjectRelease, gitee()]
        );
        // The runtime and the model plans each get that order and keep upstream last.
        let root = Path::new("/nonexistent");
        for region in [Region::Mainland, Region::Overseas] {
            let runtime = Plan::runtime("fixture-runtime.tar.bz2", &plain, region, root);
            let model = Plan::model(&NATIVE_MODELS[0], &plain, region, root);
            for plan in [&runtime, &model] {
                assert_eq!(&plan.sources[..2], &sources(&plain, region, None)[..]);
                assert!(matches!(plan.sources.last(), Some(Source::Upstream(_))));
            }
            assert_eq!(labels(&runtime.sources), labels(&model.sources));
        }
    }

    #[test]
    fn native_download_keeps_the_mirror_and_skip_choices() {
        let mirror = Settings {
            mirror: Some("https://mirror.example/voice".into()),
            skip_gitee: false,
        };
        assert_eq!(
            sources(&mirror, Region::Mainland, None),
            vec![
                Source::Mirror("https://mirror.example/voice".into()),
                gitee(),
                Source::ProjectRelease
            ]
        );
        assert_eq!(
            sources(&mirror, Region::Overseas, None),
            vec![
                Source::Mirror("https://mirror.example/voice".into()),
                Source::ProjectRelease,
                gitee()
            ]
        );
        let skip = Settings {
            mirror: None,
            skip_gitee: true,
        };
        assert_eq!(
            sources(&skip, Region::Mainland, None),
            vec![Source::ProjectRelease]
        );
        assert_eq!(
            sources(&skip, Region::Overseas, None),
            vec![Source::ProjectRelease]
        );
        let both = Settings {
            mirror: Some("https://mirror.example/voice".into()),
            skip_gitee: true,
        };
        assert_eq!(
            sources(&both, Region::Mainland, Some("up".into())),
            vec![
                Source::Mirror("https://mirror.example/voice".into()),
                Source::ProjectRelease,
                Source::Upstream("up".into())
            ]
        );
        // The variables keep their meaning: trimmed, a trailing slash dropped, and "1" only.
        assert_eq!(
            settings_from(Some("  https://mirror.example/voice/  ".into()), None)
                .mirror
                .as_deref(),
            Some("https://mirror.example/voice")
        );
        assert_eq!(settings_from(Some("   ".into()), None).mirror, None);
        assert!(settings_from(None, Some("1".into())).skip_gitee);
        assert!(!settings_from(None, Some("true".into())).skip_gitee);
        assert!(!settings_from(None, None).skip_gitee);
    }

    #[test]
    fn native_download_region_comes_from_local_hints_in_order() {
        let hints = |geo, locale, posix, zone, ui_chinese| RegionHints {
            geo,
            locale,
            posix,
            zone,
            ui_chinese,
        };
        // The UI language decides only when no local hint does.
        assert_eq!(
            region_from(&hints(None, None, None, None, true)),
            Region::Mainland
        );
        assert_eq!(
            region_from(&hints(None, None, None, None, false)),
            Region::Overseas
        );
        // A system hint beats the UI language, and the first hint that says anything wins.
        assert_eq!(
            region_from(&hints(Some(false), None, None, None, true)),
            Region::Overseas
        );
        assert_eq!(
            region_from(&hints(None, Some(false), None, None, true)),
            Region::Overseas
        );
        assert_eq!(
            region_from(&hints(None, None, Some(false), None, true)),
            Region::Overseas
        );
        assert_eq!(
            region_from(&hints(None, None, None, Some(false), true)),
            Region::Overseas
        );
        assert_eq!(
            region_from(&hints(Some(true), Some(false), None, None, false)),
            Region::Mainland
        );
        assert_eq!(
            region_from(&hints(None, Some(true), Some(false), None, false)),
            Region::Mainland
        );
        assert_eq!(
            region_from(&hints(None, None, Some(true), Some(false), false)),
            Region::Mainland
        );
        assert_eq!(
            region_from(&hints(None, None, None, Some(true), false)),
            Region::Mainland
        );
        // Locale names carry a territory when their last part is two letters.
        assert_eq!(territory("zh_CN.UTF-8"), Some("CN"));
        assert_eq!(territory("zh-CN"), Some("CN"));
        assert_eq!(territory("sr-Latn-RS"), Some("RS"));
        assert_eq!(territory("en_US"), Some("US"));
        assert_eq!(territory("zh_TW.UTF-8@pinyin"), Some("TW"));
        assert_eq!(territory("C"), None);
        assert_eq!(territory("C.UTF-8"), None);
        assert_eq!(territory("zh"), None);
        assert_eq!(territory("zh-Hans"), None);
        // Mainland time zones include Shanghai and Urumqi, not Hong Kong or Taipei.
        for zone in [
            "Asia/Shanghai",
            "Asia/Urumqi",
            "Asia/Kashgar",
            "Asia/Chongqing",
            "Asia/Harbin",
        ] {
            assert!(MAINLAND_ZONES.contains(&zone));
        }
        for zone in [
            "Asia/Hong_Kong",
            "Asia/Macau",
            "Asia/Taipei",
            "Asia/Singapore",
            "Europe/Berlin",
        ] {
            assert!(!MAINLAND_ZONES.contains(&zone));
        }
    }

    #[test]
    fn native_download_redacts_credentials() {
        // A URL is cut down to its origin: no credentials, path or query remain.
        assert_eq!(redact("https://user:secret@host/path?q=1"), "https://host");
        assert_eq!(
            redact("http://host:8443/voice/archive.tar.bz2"),
            "http://host:8443"
        );
        assert_eq!(
            redact("fatal: unable to access 'https://token@host/secret/x': 404"),
            "fatal: unable to access 'https://host': 404"
        );
        assert_eq!(
            redact(
                "error sending request for url (https://user:pw@mirror.example:8443/vault/voice)"
            ),
            "error sending request for url (https://mirror.example:8443)"
        );
        assert_eq!(
            redact("see https://a.example/x and http://b.example:8080/y?token=t"),
            "see https://a.example and http://b.example:8080"
        );
        assert_eq!(redact("plain"), "plain");
    }

    #[tokio::test]
    async fn native_download_falls_over_at_once_and_stops_at_the_first_success() {
        let root = scratch("failover");
        let scripted = Scripted::new([
            Reply::Status(404),
            Reply::Fail("连接超时（2 秒内未能连上）".into()),
            Reply::Serve(sense_voice_archive()),
            Reply::Fail("asked after success".into()),
        ]);
        let plan = model_plan(
            &root.0,
            vec![
                gitee(),
                Source::ProjectRelease,
                Source::Upstream("https://example.invalid/up.tar.bz2".into()),
            ],
        );
        let installed = install(&plan, &scripted, quick()).await.unwrap();
        assert_eq!(installed, root.0.join(NATIVE_MODELS[0].id));
        assert!(has_native_model_files(&installed, NATIVE_MODELS[0].kind));
        assert_eq!(
            scripted.called(),
            plan.sources[..3].to_vec(),
            "each failed source is tried once, in order, and the next one only after a failure"
        );
        assert_eq!(
            entries(&root.0),
            vec![NATIVE_MODELS[0].id.to_owned()],
            "nothing of the failed sources stays"
        );
        // A first-source success makes no second request.
        let root = scratch("first");
        let scripted = Scripted::new([
            Reply::Serve(sense_voice_archive()),
            Reply::Fail("asked after success".into()),
        ]);
        let plan = model_plan(&root.0, vec![gitee(), Source::ProjectRelease]);
        install(&plan, &scripted, quick()).await.unwrap();
        assert_eq!(scripted.called(), vec![gitee()]);
    }

    #[tokio::test]
    async fn native_download_reports_every_source_when_all_fail() {
        let root = scratch("all-fail");
        let scripted = Scripted::new([
            Reply::Fail("git clone 超过 3 秒，已终止".into()),
            Reply::Status(404),
            Reply::Fail("下载超时（3 秒）".into()),
        ]);
        let upstream = "https://example.invalid/up.tar.bz2".to_owned();
        let plan = model_plan(
            &root.0,
            sources(&Settings::default(), Region::Mainland, Some(upstream)),
        );
        let error = install(&plan, &scripted, quick())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("已依次尝试 3 个来源"), "{error}");
        assert!(
            error.contains("1. Gitee：git clone 超过 3 秒，已终止"),
            "{error}"
        );
        assert!(error.contains("2. GitHub 项目发布：HTTP 404"), "{error}");
        assert!(
            error.contains("3. GitHub 上游发布：下载超时（3 秒）"),
            "{error}"
        );
        assert!(error.contains("LYON_VOICE_MIRROR"), "{error}");
        assert_eq!(
            entries(&root.0),
            Vec::<String>::new(),
            "no partial install is left behind"
        );
    }

    #[tokio::test]
    async fn native_download_installs_both_regions_in_their_order_for_runtime_and_model() {
        for (region, want) in [
            (Region::Mainland, vec!["Gitee", "GitHub 项目发布"]),
            (Region::Overseas, vec!["GitHub 项目发布", "Gitee"]),
        ] {
            // Runtime: the first channel fails, the second delivers the runtime archive.
            let root = scratch("runtime-order");
            let scripted = Scripted::new([
                Reply::Status(503),
                Reply::Serve(runtime_archive()),
                Reply::Fail("extra".into()),
            ]);
            let plan = runtime_plan(&root.0, sources(&Settings::default(), region, None));
            let installed = install(&plan, &scripted, quick()).await.unwrap();
            assert_eq!(labels(&scripted.called()), want);
            assert_eq!(installed, root.0.join(FIXTURE_RUNTIME));
            assert!(sherpa_bin_in(&root.0).is_some());
            // Model: the same order of the same two channels.
            let root = scratch("model-order");
            let scripted = Scripted::new([
                Reply::Status(503),
                Reply::Serve(sense_voice_archive()),
                Reply::Fail("extra".into()),
            ]);
            let plan = model_plan(&root.0, sources(&Settings::default(), region, None));
            let installed = install(&plan, &scripted, quick()).await.unwrap();
            assert_eq!(labels(&scripted.called()), want);
            assert_eq!(installed, root.0.join(NATIVE_MODELS[0].id));
            assert!(has_native_model_files(&installed, NATIVE_MODELS[0].kind));
        }
    }

    #[tokio::test]
    async fn native_download_leaves_bad_payloads_for_the_next_source() {
        let page = b"<!DOCTYPE html><html><body>404 Not Found</body></html>".to_vec();
        let model = sense_voice_archive();
        let short = model[..model.len() / 2].to_vec();
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (page, "不是 tar.bz2"),
            (Vec::new(), "不是 tar.bz2"),
            (short, "解压原生语音包失败"),
            (runtime_archive(), "包里没有"),
        ];
        for (bad, reason) in cases {
            // The bad payload is refused, with a reason naming what was wrong...
            let root = scratch("bad-only");
            let scripted = Scripted::new([Reply::Serve(bad.clone())]);
            let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
            let error = install(&plan, &scripted, quick())
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("GitHub 项目发布：") && error.contains(reason),
                "want {reason:?} in: {error}"
            );
            assert_eq!(
                entries(&root.0),
                Vec::<String>::new(),
                "failed payload left files behind"
            );
            // ...and the next source is tried and installed.
            let root = scratch("bad-then-good");
            let scripted = Scripted::new([Reply::Serve(bad), Reply::Serve(sense_voice_archive())]);
            let plan = model_plan(&root.0, vec![Source::ProjectRelease, gitee()]);
            let installed = install(&plan, &scripted, quick()).await.unwrap();
            assert_eq!(scripted.called().len(), 2);
            assert!(has_native_model_files(&installed, NATIVE_MODELS[0].kind));
            assert_eq!(entries(&root.0), vec![NATIVE_MODELS[0].id.to_owned()]);
        }
    }

    #[tokio::test]
    async fn native_download_replaces_an_unusable_directory_and_leaves_others_alone() {
        let root = scratch("replace");
        let broken = root.0.join(NATIVE_MODELS[0].id);
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("partial.txt"), b"half").unwrap();
        let other = root.0.join("whisper-base");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("base-encoder.int8.onnx"), b"working-encoder").unwrap();
        std::fs::write(other.join("base-decoder.int8.onnx"), b"working-decoder").unwrap();
        std::fs::write(other.join("base-tokens.txt"), b"working-tokens").unwrap();
        let scripted = Scripted::new([Reply::Serve(sense_voice_archive())]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let installed = install(&plan, &scripted, quick()).await;
        if !ATOMIC_REPLACE {
            // Without the exchange primitive the publication is refused outright and
            // the unusable directory stays exactly where it was, never moved aside.
            let error = installed.unwrap_err().to_string();
            assert!(error.contains("无法安装到"), "{error}");
            assert_eq!(std::fs::read(broken.join("partial.txt")).unwrap(), b"half");
            assert!(has_native_model_files(&other, "whisper"));
            assert_eq!(
                entries(&root.0),
                vec!["sensevoice-small".to_owned(), "whisper-base".to_owned()],
                "a refused publication leaves no staging or staging-remnant behind"
            );
            return;
        }
        let installed = installed.unwrap();
        assert_eq!(installed, broken);
        assert!(has_native_model_files(&installed, NATIVE_MODELS[0].kind));
        assert!(
            !installed.join("partial.txt").exists(),
            "the unusable directory is gone"
        );
        assert!(has_native_model_files(&other, "whisper"));
        assert_eq!(
            std::fs::read(other.join("base-encoder.int8.onnx")).unwrap(),
            b"working-encoder"
        );
        assert_eq!(
            entries(&root.0),
            vec!["sensevoice-small".to_owned(), "whisper-base".to_owned()]
        );
    }

    /// A tar.bz2 holding `files` plus a symbolic link `link -> target`, as a
    /// hostile or corrupted mirror could serve.
    fn packed_with_symlink(files: &[(&str, &[u8])], link: (&str, &str)) -> Vec<u8> {
        let mut members: Vec<RawMember<'_>> = files
            .iter()
            .map(|(name, data)| RawMember::file(name, data))
            .collect();
        members.push(RawMember::symlink(link.0, link.1));
        packed_members(&members)
    }

    /// A tar.bz2 holding `files` plus a hard link `alias` of `of`.
    fn packed_with_hardlink(files: &[(&str, &[u8])], alias: &str, of: &str) -> Vec<u8> {
        let mut members: Vec<RawMember<'_>> = files
            .iter()
            .map(|(name, data)| RawMember::file(name, data))
            .collect();
        members.push(RawMember::hardlink(alias, of));
        packed_members(&members)
    }

    /// A tar.bz2 holding exactly the named entries, including a `..` component
    /// or an absolute name, which `tar -cjf` would refuse: the GNU headers carry
    /// literal member names, as a hostile mirror could send.
    fn packed_raw(members: &[(&str, &[u8])]) -> Vec<u8> {
        let entries: Vec<RawMember<'_>> = members
            .iter()
            .map(|(name, data)| RawMember::file(name, data))
            .collect();
        packed_members(&entries)
    }

    /// R-TL-P0-6: an archive carrying a symbolic link is refused before anything
    /// is unpacked into the install root, and nothing stays behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn r_tl_p0_6_archive_with_symlink_is_refused_and_nothing_is_installed() {
        let root = scratch("refuse-link");
        let dir = NATIVE_MODELS[0].extracted_dir;
        let bytes = packed_with_symlink(
            &[
                (format!("{dir}/model.int8.onnx").as_str(), b"onnx" as &[u8]),
                (format!("{dir}/tokens.txt").as_str(), b"tokens\n" as &[u8]),
            ],
            ("escape", "/etc/passwd"),
        );
        let scripted = Scripted::new([Reply::Serve(bytes)]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let error = install(&plan, &scripted, quick()).await.expect_err("a link must be refused");
        assert!(error.to_string().contains("符号链接"), "{error}");
        assert_eq!(entries(&root.0), Vec::<String>::new(), "nothing stays behind");
    }

    /// R-TL-P0-6: an archive carrying a hard link is refused the same way.
    #[cfg(unix)]
    #[tokio::test]
    async fn r_tl_p0_6_archive_with_hardlink_is_refused() {
        let root = scratch("refuse-hard");
        let dir = NATIVE_MODELS[0].extracted_dir;
        let bytes = packed_with_hardlink(
            &[
                (format!("{dir}/model.int8.onnx").as_str(), b"onnx" as &[u8]),
                (format!("{dir}/tokens.txt").as_str(), b"tokens\n" as &[u8]),
            ],
            "alias",
            &format!("{dir}/tokens.txt"),
        );
        let scripted = Scripted::new([Reply::Serve(bytes)]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let error = install(&plan, &scripted, quick()).await.expect_err("a link must be refused");
        assert!(error.to_string().contains("硬链接"), "{error}");
        assert_eq!(entries(&root.0), Vec::<String>::new(), "nothing stays behind");
    }

    /// R-TL-P0-6: special entries (FIFO, devices) are refused before writing.
    #[tokio::test]
    async fn r_tl_p0_6_archive_with_special_entry_is_refused() {
        let root = scratch("refuse-special");
        let bytes = packed_members(&[
            RawMember::file("pkg/model.int8.onnx", b"onnx"),
            RawMember::special("pkg/pipe", tar::EntryType::Fifo),
        ]);
        let scripted = Scripted::new([Reply::Serve(bytes)]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let error = install(&plan, &scripted, quick()).await.expect_err("a FIFO must be refused");
        assert!(error.to_string().contains("条目类型不受支持"), "{error}");
        assert_eq!(entries(&root.0), Vec::<String>::new(), "nothing stays behind");
    }

    /// R-TL-P0-6: an archive whose member name leaves the unpack directory —
    /// `..`, an absolute path, a Windows drive/UNC path, an ADS stream or a
    /// backslash — is refused before extraction.
    #[tokio::test]
    async fn r_tl_p0_6_archive_with_escaping_member_name_is_refused() {
        for name in [
            "../escape",
            "/etc/escape",
            "C:\\escape",
            "\\\\server\\share\\escape",
            "pkg/model.int8.onnx:stream",
            "pkg\\escape",
            "a/../../escape",
        ] {
            let root = scratch("refuse-name");
            let bytes = packed_raw(&[(name, b"x" as &[u8])]);
            let scripted = Scripted::new([Reply::Serve(bytes)]);
            let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
            let error = install(&plan, &scripted, quick()).await.expect_err("an escaping name must be refused");
            assert!(error.to_string().contains("不受信任"), "{name}: {error}");
            assert_eq!(entries(&root.0), Vec::<String>::new(), "{name}: nothing stays behind");
        }
    }

    /// R-TL-P0-6: a member name that is a plain name inside the tree is accepted
    /// by the name check itself, and every escaping form is refused.
    #[test]
    fn r_tl_p0_6_member_name_check() {
        for good in ["pkg", "pkg/bin/tool", "./pkg/tool", "pkg/./tool"] {
            check_member_name(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for bad in [
            "",
            "/abs",
            "../up",
            "pkg/../up",
            "a/../../up",
            "C:\\drive",
            "\\\\server\\share",
            "pkg\\tool",
            "pkg:stream",
            "pkg/\u{1}x",
            "pkg//tool",
        ] {
            assert!(check_member_name(bad).is_err(), "{bad:?} must be refused");
        }
    }

    /// R-TL-P0-6: the staging directory is made exclusively with an unpredictable
    /// name and private permissions; a missing parent is an error.
    #[cfg(unix)]
    #[test]
    fn r_tl_p0_6_staging_is_exclusive_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let parent = scratch("staging");
        let staging = Staging::create(&parent.0, "unit").unwrap();
        let name = staging.path().file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".lyon-voice-unit-"), "{name}");
        assert!(!name.contains(&std::process::id().to_string()), "no pid in {name}");
        let mode = std::fs::metadata(staging.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        // An object at the chosen name is never accepted: the same name cannot be
        // created again, and a stale object below the parent is left alone.
        assert!(std::fs::remove_dir(staging.path()).is_ok());
        std::fs::write(staging.path(), b"stale").unwrap();
        let second = Staging::create(&parent.0, "unit").unwrap();
        assert_ne!(second.path(), staging.path());
        assert_eq!(std::fs::read(staging.path()).unwrap(), b"stale");
        let missing = parent.0.join("missing");
        assert!(Staging::create(&missing, "unit").is_err(), "a missing parent is an error");
    }

    /// R-TL-P0-6: a payload file is recognised only when the entry itself is a
    /// regular file; a symbolic link to a real model is not a model.
    #[cfg(unix)]
    #[test]
    fn r_tl_p0_6_payload_recognition_does_not_follow_links() {
        let work = scratch("recognise");
        let real = scratch("recognise-real");
        let real = real.0.clone();
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("model.int8.onnx"), b"onnx").unwrap();
        std::fs::write(real.join("tokens.txt"), b"tokens\n").unwrap();
        let linked = work.0.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(real.join("model.int8.onnx"), linked.join("model.int8.onnx")).unwrap();
        std::os::unix::fs::symlink(real.join("tokens.txt"), linked.join("tokens.txt")).unwrap();
        assert!(has_native_model_files(&real, "sensevoice"));
        assert!(!has_native_model_files(&linked, "sensevoice"), "links are not a payload");
        std::fs::remove_file(linked.join("model.int8.onnx")).unwrap();
        std::fs::write(linked.join("model.int8.onnx"), b"onnx").unwrap();
        assert!(!has_native_model_files(&linked, "sensevoice"), "one link still fails");
        // A directory reached through a link is not a payload directory either.
        let via_link = work.0.join("via-link");
        std::os::unix::fs::symlink(&real, &via_link).unwrap();
        assert!(model_dir_in(&work.0, &NATIVE_MODELS[0]).is_none(), "a linked directory is not recognised");
        // A real directory holding the model is recognised.
        let plain = work.0.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("model.int8.onnx"), b"onnx").unwrap();
        std::fs::write(plain.join("tokens.txt"), b"tokens\n").unwrap();
        assert_eq!(model_dir_in(&work.0, &NATIVE_MODELS[0]), Some(plain));
    }

    /// Extraction is entirely in process: it succeeds even when PATH is empty or
    /// starts with a directory whose fake `tar` fails and touches a marker.
    #[test]
    fn r_tl_p0_6_extraction_needs_no_external_tar_on_path() {
        if std::env::var_os("LYON_TEST_UNPACK_CHILD").is_none() {
            let poison = scratch("poison-path");
            #[cfg(unix)]
            let marker = poison.0.join("tar-was-called");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let fake = poison.0.join("tar");
                std::fs::write(
                    &fake,
                    format!("#!/bin/sh\necho called > '{}'\nexit 97\n", marker.display()),
                )
                .unwrap();
                std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            #[cfg(unix)]
            let paths: Vec<std::ffi::OsString> = vec![poison.0.clone().into(), std::ffi::OsString::new()];
            #[cfg(not(unix))]
            let paths: Vec<std::ffi::OsString> = vec![std::ffi::OsString::new()];
            for path in paths {
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--nocapture", "--test-threads=1", "r_tl_p0_6_extraction_needs_no_external_tar_on_path"])
                    .env("PATH", &path)
                    .env("LYON_TEST_UNPACK_CHILD", "1")
                    .output()
                    .unwrap();
                assert!(
                    out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                    "PATH={path:?}\n{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            #[cfg(unix)]
            assert!(!marker.exists(), "external tar must never be run");
            return;
        }
        let root = scratch("pathless-unpack");
        let archive = root.0.join("in.tar.bz2");
        let into = root.0.join("out");
        std::fs::write(&archive, packed(&[("pkg/model.int8.onnx", b"onnx"), ("pkg/tokens.txt", b"t\n")])).unwrap();
        std::fs::create_dir(&into).unwrap();
        unpack_voice_archive(&archive, &into).unwrap();
        assert_eq!(std::fs::read(into.join("pkg/model.int8.onnx")).unwrap(), b"onnx");
        let nonempty = root.0.join("nonempty");
        std::fs::create_dir(&nonempty).unwrap();
        std::fs::write(nonempty.join("keep"), b"old").unwrap();
        let error = unpack_voice_archive(&archive, &nonempty).expect_err("non-empty target refused");
        assert!(error.to_string().contains("空目录"), "{error}");
        assert_eq!(std::fs::read(nonempty.join("keep")).unwrap(), b"old");
    }

    /// A bad archive leaves an existing complete install byte-for-byte intact and
    /// removes its staging directory, and an expired extraction deadline fails
    /// cleanly with nothing left behind.
    #[tokio::test]
    async fn r_tl_p0_6_bad_archive_keeps_old_install_and_timeout_cleans_staging() {
        let root = scratch("keep-old");
        let model = root.0.join(NATIVE_MODELS[0].id);
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("model.int8.onnx"), b"old-onnx").unwrap();
        std::fs::write(model.join("tokens.txt"), b"old-tokens").unwrap();
        let scripted = Scripted::new([Reply::Serve(b"BZh9 truncated garbage".to_vec())]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let error = install(&plan, &scripted, quick()).await.expect_err("corrupt bzip2 refused");
        assert!(error.to_string().contains("解压原生语音包失败"), "{error}");
        assert_eq!(entries(&root.0), vec![NATIVE_MODELS[0].id.to_owned()], "no staging left");
        assert_eq!(std::fs::read(model.join("model.int8.onnx")).unwrap(), b"old-onnx");
        assert_eq!(std::fs::read(model.join("tokens.txt")).unwrap(), b"old-tokens");

        let root = scratch("deadline");
        let scripted = Scripted::new([Reply::Serve(sense_voice_archive())]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let limits = Limits { unpack: Duration::ZERO, ..quick() };
        let error = install(&plan, &scripted, limits).await.expect_err("expired deadline refused");
        assert!(error.to_string().contains("解压超时"), "{error}");
        assert_eq!(entries(&root.0), Vec::<String>::new(), "no staging left after timeout");
    }

    /// Truncating a valid compressed stream or corrupting its BZip2 footer must
    /// fail even though every TAR member and terminator was already decoded.
    #[tokio::test]
    async fn r_tl_p0_6_truncated_and_corrupt_bzip_footer_are_refused() {
        let valid = sense_voice_archive();
        let mut corrupt_crc = valid.clone();
        *corrupt_crc.last_mut().unwrap() ^= 0xFF;
        let mut corrupt_magic = valid.clone();
        corrupt_magic[valid.len() - 6] ^= 0xFF;
        let cases = [
            ("truncated 1", valid[..valid.len() - 1].to_vec()),
            ("truncated 8", valid[..valid.len() - 8].to_vec()),
            ("corrupt footer crc", corrupt_crc),
            ("corrupt footer magic", corrupt_magic),
        ];
        for (label, bad) in cases {
            let root = scratch("bad-footer");
            let model = root.0.join(NATIVE_MODELS[0].id);
            std::fs::create_dir_all(&model).unwrap();
            std::fs::write(model.join("model.int8.onnx"), b"old-onnx").unwrap();
            std::fs::write(model.join("tokens.txt"), b"old-tokens").unwrap();
            let scripted = Scripted::new([Reply::Serve(bad)]);
            let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
            let error = install(&plan, &scripted, quick()).await.unwrap_err().to_string();
            assert!(error.contains("解压原生语音包失败"), "{label}: {error}");
            assert_eq!(entries(&root.0), vec![NATIVE_MODELS[0].id.to_owned()], "{label}: staging left");
            assert_eq!(std::fs::read(model.join("model.int8.onnx")).unwrap(), b"old-onnx", "{label}");
            assert_eq!(std::fs::read(model.join("tokens.txt")).unwrap(), b"old-tokens", "{label}");
        }
    }

    fn bzip_tar(tar_bytes: &[u8]) -> Vec<u8> {
        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        encoder.write_all(tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn r_tl_p0_6_listing_and_metadata_obey_member_and_size_bounds() {
        let root = scratch("member-bound");
        let bytes = packed(&[("pkg/a", b"a"), ("pkg/b", b"b"), ("pkg/c", b"c")]);
        let scripted = Scripted::new([Reply::Serve(bytes)]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let limits = Limits { member_limit: 2, ..quick() };
        let error = install(&plan, &scripted, limits).await.unwrap_err().to_string();
        assert!(error.contains("条目过多"), "{error}");
        assert_eq!(entries(&root.0), Vec::<String>::new(), "no staging left");

        let root = scratch("unpacked-bound");
        let large = vec![0u8; 64 * 1024];
        let bytes = packed(&[("pkg/a", &large)]);
        let scripted = Scripted::new([Reply::Serve(bytes)]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let limits = Limits { unpacked_limit: 1024, ..quick() };
        let error = install(&plan, &scripted, limits).await.unwrap_err().to_string();
        assert!(error.contains("体积超出上限") || error.contains("超过上限"), "{error}");
        assert_eq!(entries(&root.0), Vec::<String>::new(), "no staging left");

        let mut header = tar::Header::new_gnu();
        header.as_old_mut().name[..10].copy_from_slice(b"longname\0\0");
        header.set_mode(0o644);
        header.set_size((MAX_MEMBER_META_LEN + 1) as u64);
        header.set_entry_type(tar::EntryType::GNULongName);
        header.set_cksum();
        let mut raw = header.as_bytes().to_vec();
        raw.extend_from_slice(&[0u8; 512]);
        let root = scratch("meta-bound");
        let scripted = Scripted::new([Reply::Serve(bzip_tar(&raw))]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let error = install(&plan, &scripted, quick()).await.unwrap_err().to_string();
        assert!(error.contains("元数据过大"), "{error}");
        assert_eq!(entries(&root.0), Vec::<String>::new(), "no staging left");

        let long_name = format!("pkg/{}.bin", "a".repeat(MAX_MEMBER_PATH_LEN));
        let mut name_data = long_name.into_bytes();
        name_data.push(0);
        let mut ext = tar::Header::new_gnu();
        ext.as_old_mut().name[..17].copy_from_slice(b"././@LongLink\0\0\0\0");
        ext.set_mode(0o644);
        ext.set_size(name_data.len() as u64);
        ext.set_entry_type(tar::EntryType::GNULongName);
        ext.set_cksum();
        let mut raw = ext.as_bytes().to_vec();
        raw.extend_from_slice(&name_data);
        let pad = (512 - (name_data.len() % 512)) % 512;
        raw.extend_from_slice(&vec![0u8; pad]);
        let mut file = tar::Header::new_gnu();
        file.as_old_mut().name[..3].copy_from_slice(b"pkg");
        file.set_mode(0o644);
        file.set_size(1);
        file.set_entry_type(tar::EntryType::Regular);
        file.set_cksum();
        raw.extend_from_slice(file.as_bytes());
        raw.extend_from_slice(b"x");
        raw.extend_from_slice(&vec![0u8; 511]);
        raw.extend_from_slice(&[0u8; 1024]);
        let root = scratch("path-bound");
        let scripted = Scripted::new([Reply::Serve(bzip_tar(&raw))]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let error = install(&plan, &scripted, quick()).await.unwrap_err().to_string();
        assert!(error.contains("路径过长"), "{error}");
        assert_eq!(entries(&root.0), Vec::<String>::new(), "no staging left");
    }

    #[tokio::test]
    async fn r_tl_p0_6_cancel_during_extraction_keeps_old_install() {
        let root = scratch("cancel-extract");
        let model = root.0.join(NATIVE_MODELS[0].id);
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("model.int8.onnx"), b"old-onnx").unwrap();
        std::fs::write(model.join("tokens.txt"), b"old-tokens").unwrap();
        let marker = "pkg/__test_cancel_marker__".to_owned();
        *TEST_CANCEL_MEMBER.lock().unwrap() = Some(marker.clone());
        TEST_CANCEL_MEMBER_HIT.store(false, Ordering::SeqCst);
        let dir = NATIVE_MODELS[0].extracted_dir;
        let model_name = format!("{dir}/model.int8.onnx");
        let tokens_name = format!("{dir}/tokens.txt");
        let bytes = packed(&[
            (marker.as_str(), b"marker" as &[u8]),
            (model_name.as_str(), b"new-onnx" as &[u8]),
            (tokens_name.as_str(), b"new-tokens" as &[u8]),
        ]);
        let scripted = Scripted::new([Reply::Serve(bytes)]);
        let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
        let result = install(&plan, &scripted, quick()).await;
        *TEST_CANCEL_MEMBER.lock().unwrap() = None;
        let error = result.unwrap_err().to_string();
        assert!(TEST_CANCEL_MEMBER_HIT.load(Ordering::SeqCst), "cancel hook never reached extraction");
        assert!(error.contains("安装已取消"), "{error}");
        assert_eq!(entries(&root.0), vec![NATIVE_MODELS[0].id.to_owned()], "staging left");
        assert_eq!(std::fs::read(model.join("model.int8.onnx")).unwrap(), b"old-onnx");
        assert_eq!(std::fs::read(model.join("tokens.txt")).unwrap(), b"old-tokens");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn r_tl_p0_6_unpack_keeps_exec_bits_and_plain_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("modes");
        let mut tool = RawMember::file("pkg/bin/sherpa-onnx", b"#!/bin/sh\n");
        tool.mode = 0o755;
        let mut data = RawMember::file("pkg/lib/data", b"data");
        data.mode = 0o600;
        let archive = root.0.join("modes.tar.bz2");
        let into = root.0.join("out");
        std::fs::write(&archive, packed_members(&[tool, data])).unwrap();
        std::fs::create_dir(&into).unwrap();
        unpack_voice_archive(&archive, &into).unwrap();
        assert_eq!(std::fs::metadata(into.join("pkg/bin/sherpa-onnx")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::metadata(into.join("pkg/lib/data")).unwrap().permissions().mode() & 0o777, 0o644);
    }

    /// R-TL-P0-6: publication swaps the finished tree in with one rename when the
    /// target exists, so the target is never missing; the old tree is removed.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn r_tl_p0_6_publication_exchanges_and_never_leaves_the_target_missing() {
        let root = scratch("exchange");
        let from = root.0.join("new");
        let to = root.0.join("old");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("payload"), b"new").unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("payload"), b"old").unwrap();
        replace_directory(&from, &to).await.unwrap();
        assert_eq!(std::fs::read(to.join("payload")).unwrap(), b"new");
        assert!(!from.exists(), "the old tree is removed");
        assert_eq!(entries(&root.0), vec!["old".to_owned()]);
    }

    /// One reply of the loopback server.
    enum Served {
        Body(u16, Vec<u8>),
        Stalling {
            sent: usize,
            stall: Duration,
            body: Vec<u8>,
        },
        Silent,
    }

    /// Serves `replies`, one per connection, on 127.0.0.1, recording each request line.
    fn serve_http(replies: Vec<Served>) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let record = requests.clone();
        std::thread::spawn(move || {
            for reply in replies {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).is_err() {
                        break;
                    }
                    request.push(byte[0]);
                }
                let line = String::from_utf8_lossy(&request)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                record.lock().unwrap().push(line);
                match reply {
                    Served::Body(code, body) => {
                        let head = format!(
                            "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes());
                        let _ = socket.write_all(&body);
                    }
                    Served::Stalling { sent, stall, body } => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes());
                        let sent = sent.min(body.len());
                        let _ = socket.write_all(&body[..sent]);
                        let _ = socket.flush();
                        std::thread::sleep(stall);
                        let _ = socket.write_all(&body[sent..]);
                    }
                    Served::Silent => std::thread::sleep(Duration::from_secs(2)),
                }
            }
        });
        (base, requests)
    }

    #[tokio::test]
    async fn native_download_http_reports_status_timeouts_and_stalls() {
        let client = reqwest::Client::builder()
            .no_proxy()
            .user_agent("lyon-test")
            .build()
            .unwrap();
        let archive = "fixture.tar.bz2";
        let name = NATIVE_MODELS[0].archive_name;
        let root = scratch("http");

        // An HTTP error: the status is named, and no credentials from the URL leak into the message.
        let (base, requests) = serve_http(vec![Served::Body(404, b"nope".to_vec())]);
        let host = base.trim_start_matches("http://");
        let plan = model_plan(
            &root.0,
            vec![Source::Mirror(format!("http://user:secret@{host}/voice"))],
        );
        let limits = quick();
        let error = install(
            &plan,
            &Network {
                client: &client,
                limits,
            },
            limits,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("HTTP 404"), "{error}");
        assert!(
            error.contains(&format!("镜像 http://{host}：HTTP 404")),
            "the mirror is shown by its origin only: {error}"
        );
        assert!(!error.contains("secret"), "credentials leaked: {error}");
        assert!(!error.contains("/voice"), "mirror path leaked: {error}");
        assert_eq!(
            *requests.lock().unwrap(),
            vec![format!("GET /voice/{name} HTTP/1.1")]
        );

        // A transfer that stops delivering is left at the stall bound, before the total one.
        let (base, _) = serve_http(vec![Served::Stalling {
            sent: 8,
            stall: Duration::from_secs(2),
            body: sense_voice_archive(),
        }]);
        let dest = root.0.join("stalled.tar.bz2");
        let limits = Limits {
            connect: Duration::from_secs(2),
            stall: Duration::from_millis(300),
            total: Duration::from_secs(5),
            unpack: Duration::from_secs(60),
            ..quick()
        };
        let started = Instant::now();
        let reason = fetch_http(&client, &format!("{base}/{archive}"), &dest, limits)
            .await
            .unwrap_err();
        assert!(reason.contains("传输停滞"), "{reason}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the stall bound cut it off: {:?}",
            started.elapsed()
        );

        // A server that accepts and never answers is left at the total bound.
        let (base, _) = serve_http(vec![Served::Silent]);
        let limits = Limits {
            total: Duration::from_millis(400),
            ..quick()
        };
        let reason = fetch_http(&client, &format!("{base}/{archive}"), &dest, limits)
            .await
            .unwrap_err();
        assert!(reason.contains("下载超时"), "{reason}");

        // A refused connection is reported as a failed request, not as a status.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let refused = format!("http://{}/{archive}", closed.local_addr().unwrap());
        drop(closed);
        let reason = fetch_http(&client, &refused, &dest, quick())
            .await
            .unwrap_err();
        assert!(reason.starts_with("请求失败"), "{reason}");

        // A served fixture installs through the mirror source, with the request the mirror expects.
        let (base, requests) = serve_http(vec![Served::Body(200, sense_voice_archive())]);
        let plan = model_plan(&root.0, vec![Source::Mirror(base)]);
        let installed = install(
            &plan,
            &Network {
                client: &client,
                limits: quick(),
            },
            quick(),
        )
        .await
        .unwrap();
        assert!(has_native_model_files(&installed, NATIVE_MODELS[0].kind));
        assert_eq!(
            *requests.lock().unwrap(),
            vec![format!("GET /{name} HTTP/1.1")]
        );
    }

    fn sums(name: &str, bytes: &[u8]) -> Vec<u8> {
        format!("{:x}  {name}\n", Sha256::digest(bytes)).into_bytes()
    }

    /// A local repository on branch `VOICE_MODELS_TAG` holding `files`, as a URL git clones from.
    fn repository(what: &str, files: &[(&str, &[u8])]) -> (Scratch, String) {
        let repo = scratch(what);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&repo.0)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", VOICE_MODELS_TAG]);
        for (name, bytes) in files {
            std::fs::write(repo.0.join(name), bytes).unwrap();
        }
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=Lyon Test",
            "-c",
            "user.email=test@lyon.invalid",
            "commit",
            "-q",
            "-m",
            "fixture",
        ]);
        let url = reqwest::Url::from_file_path(&repo.0).unwrap().to_string();
        (repo, url)
    }

    #[tokio::test]
    async fn native_download_gitee_rejoins_parts_and_checks_the_sum() {
        if !git_works() {
            eprintln!("skipping: git is not installed");
            return;
        }
        let name = NATIVE_MODELS[0].archive_name;
        let model = sense_voice_archive();
        let good = sums(name, &model);
        let out = scratch("gitee-out");
        let dest = out.0.join("assembled.tar.bz2");
        async fn fetch_at(repo: &str, name: &str, dest: &Path) -> Attempt<()> {
            fetch_gitee(repo, name, dest, quick()).await
        }

        // One file in the branch, listed once in SHA256SUMS.
        let (_repo, url) = repository(
            "gitee-whole",
            &[(name, model.as_slice()), ("SHA256SUMS", good.as_slice())],
        );
        fetch_at(&url, name, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), model);

        // Split into pieces, with the sum of the whole in SHA256SUMS.
        let (a, b) = (model.len() / 4, model.len() / 2);
        let part0 = &model[..a];
        let part1 = &model[a..b];
        let part2 = &model[b..];
        let (p0, p1, p2) = (
            format!("{name}.part00"),
            format!("{name}.part01"),
            format!("{name}.part02"),
        );
        let (_repo, url) = repository(
            "gitee-parts",
            &[
                (p0.as_str(), part0),
                (p1.as_str(), part1),
                (p2.as_str(), part2),
                ("SHA256SUMS", good.as_slice()),
            ],
        );
        std::fs::remove_file(&dest).unwrap();
        fetch_at(&url, name, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), model);

        // A gap in the parts is refused.
        let (_repo, url) = repository("gitee-gap", &[(p0.as_str(), part0), (p2.as_str(), part2)]);
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(
            reason.contains("分片不完整") && reason.contains("part01"),
            "{reason}"
        );

        // An empty part is refused.
        let (_repo, url) = repository(
            "gitee-empty",
            &[
                (p0.as_str(), part0),
                (p1.as_str(), b""),
                (p2.as_str(), part2),
            ],
        );
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(reason.contains("为空"), "{reason}");

        // The last part missing: the pieces present are rejoined but do not match the sum.
        let (_repo, url) = repository(
            "gitee-missing-last",
            &[
                (p0.as_str(), part0),
                (p1.as_str(), part1),
                ("SHA256SUMS", good.as_slice()),
            ],
        );
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(reason.contains("SHA256SUMS 不符"), "{reason}");

        // A sum that does not match the bytes is refused.
        let wrong = sums(name, b"another archive");
        let (_repo, url) = repository(
            "gitee-badsum",
            &[(name, model.as_slice()), ("SHA256SUMS", wrong.as_slice())],
        );
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(reason.contains("SHA256SUMS 不符"), "{reason}");

        // SHA256SUMS must list the archive exactly once, with a valid sum.
        let other_sum = sums("other.tar.bz2", &model);
        let (_repo, url) = repository(
            "gitee-unlisted",
            &[
                (name, model.as_slice()),
                ("SHA256SUMS", other_sum.as_slice()),
            ],
        );
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(reason.contains("SHA256SUMS 中没有"), "{reason}");

        let mut duplicate = good.clone();
        duplicate.extend(sums(name, b"another archive"));
        let (_repo, url) = repository(
            "gitee-duplicate",
            &[
                (name, model.as_slice()),
                ("SHA256SUMS", duplicate.as_slice()),
            ],
        );
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(reason.contains("有多个条目"), "{reason}");

        let invalid = format!("not-a-sum  {name}\n").into_bytes();
        let (_repo, url) = repository(
            "gitee-invalid-sum",
            &[(name, model.as_slice()), ("SHA256SUMS", invalid.as_slice())],
        );
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(reason.contains("校验值无效"), "{reason}");

        // A branch without SHA256SUMS, and a branch without the archive, both say so.
        let (_repo, url) = repository("gitee-no-sums", &[(name, model.as_slice())]);
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(reason.contains("SHA256SUMS"), "{reason}");

        let (_repo, url) = repository("gitee-missing", &[("README.md", b"nothing here")]);
        let reason = fetch_at(&url, name, &dest).await.unwrap_err();
        assert!(reason.contains("没有") && reason.contains(name), "{reason}");
    }

    #[tokio::test]
    async fn native_download_gitee_clone_is_cut_off_and_cleaned_up() {
        if !git_works() {
            eprintln!("skipping: git is not installed");
            return;
        }
        // A listener that accepts the connection and never answers, as a hung mirror does.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept() {
                held.push(socket);
            }
        });
        let parent = scratch("gitee-hang");
        let dest = parent.0.join("dest.tar.bz2");
        let limits = Limits {
            total: Duration::from_secs(1),
            ..quick()
        };
        let started = Instant::now();
        let reason = fetch_gitee_within(
            &parent.0,
            &format!("http://127.0.0.1:{port}/x.git"),
            "fixture.tar.bz2",
            &dest,
            limits,
        )
        .await
        .unwrap_err();
        assert!(
            reason.contains("git clone")
                && reason.contains("超过 1 秒")
                && reason.contains("已终止"),
            "{reason}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "git was cut off at the bound: {:?}",
            started.elapsed()
        );
        assert!(!dest.exists());
        assert_eq!(
            entries(&parent.0),
            Vec::<String>::new(),
            "the clone directory is removed"
        );
    }

    #[tokio::test]
    async fn native_download_gitee_clone_failure_names_the_reason() {
        if !git_works() {
            eprintln!("skipping: git is not installed");
            return;
        }
        let parent = scratch("gitee-fail");
        let url = reqwest::Url::from_file_path(parent.0.join("does-not-exist"))
            .unwrap()
            .to_string();
        let reason = fetch_gitee_within(
            &parent.0,
            &url,
            "fixture.tar.bz2",
            &parent.0.join("d.tar.bz2"),
            quick(),
        )
        .await
        .unwrap_err();
        assert!(reason.starts_with("git clone 失败："), "{reason}");
        assert_eq!(entries(&parent.0), Vec::<String>::new());
    }

    #[tokio::test]
    async fn native_download_runtime_installs_from_the_first_source_only() {
        let root = scratch("runtime-first");
        let scripted = Scripted::new([
            Reply::Serve(runtime_archive()),
            Reply::Fail("asked after success".into()),
        ]);
        let plan = runtime_plan(&root.0, vec![gitee(), Source::ProjectRelease]);
        let installed = install(&plan, &scripted, quick()).await.unwrap();
        assert_eq!(installed, root.0.join(FIXTURE_RUNTIME));
        assert!(
            sherpa_bin_in(&root.0).is_some(),
            "the runtime binary and its libraries are found"
        );
        assert_eq!(
            scripted.called(),
            vec![gitee()],
            "no second request after the first source succeeds"
        );
        assert_eq!(entries(&root.0), vec![FIXTURE_RUNTIME.to_owned()]);
    }

    #[tokio::test]
    async fn native_download_runtime_reports_every_source_when_all_fail() {
        let root = scratch("runtime-all-fail");
        let scripted = Scripted::new([
            Reply::Fail("git clone 超过 3 秒，已终止".into()),
            Reply::Status(404),
            Reply::Fail("下载超时（3 秒）".into()),
        ]);
        let upstream = "https://example.invalid/sherpa.tar.bz2".to_owned();
        let plan = runtime_plan(
            &root.0,
            sources(&Settings::default(), Region::Mainland, Some(upstream)),
        );
        let error = install(&plan, &scripted, quick())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("sherpa-onnx 运行时"), "{error}");
        assert!(error.contains("已依次尝试 3 个来源"), "{error}");
        assert!(
            error.contains("1. Gitee：git clone 超过 3 秒，已终止"),
            "{error}"
        );
        assert!(error.contains("2. GitHub 项目发布：HTTP 404"), "{error}");
        assert!(
            error.contains("3. GitHub 上游发布：下载超时（3 秒）"),
            "{error}"
        );
        assert!(error.contains("LYON_VOICE_MIRROR"), "{error}");
        assert_eq!(
            entries(&root.0),
            Vec::<String>::new(),
            "no partial runtime install is left behind"
        );
    }

    #[tokio::test]
    async fn native_download_rejects_incomplete_runtime_payloads() {
        let current = host();
        let other = if current == Host::Windows {
            Host::Linux
        } else {
            Host::Windows
        };
        // The current host's executable beside the other host's release libraries.
        let mut foreign = runtime_release(other, true, true);
        foreign.retain(|(name, _)| !name.contains("/bin/sherpa-onnx-offline"));
        foreign.push((
            format!("fixture-runtime/bin/{}", current.exe()),
            b"binary" as &[u8],
        ));
        let foreign = archive_of(&foreign);
        // The release layout with the executable or the onnxruntime files emptied.
        let mut empty_exe = runtime_release(current, true, true);
        for (name, bytes) in &mut empty_exe {
            if name.ends_with(current.exe()) {
                *bytes = b"" as &[u8];
            }
        }
        let mut empty_onnxruntime: Vec<(String, &'static [u8])> =
            runtime_release(current, false, true);
        for (name, _) in runtime_release(current, true, false) {
            if name.to_ascii_lowercase().contains("onnxruntime") {
                empty_onnxruntime.push((name, b"" as &[u8]));
            }
        }
        let mut incomplete: Vec<(Vec<u8>, &str)> = vec![
            (
                runtime_payload_for(current, false, false),
                "executable without dependencies",
            ),
            (
                runtime_payload_for(current, false, true),
                "missing onnxruntime",
            ),
            (archive_of(&empty_exe), "empty binary"),
            (archive_of(&empty_onnxruntime), "empty onnxruntime"),
            (foreign, "another platform's libraries"),
        ];
        if current != Host::Windows {
            incomplete.push((
                runtime_payload_for(current, true, false),
                "missing the sherpa-onnx library",
            ));
        }
        for (bad, what) in incomplete {
            let root = scratch("runtime-incomplete");
            let scripted = Scripted::new([Reply::Serve(bad.clone())]);
            let plan = runtime_plan(&root.0, vec![Source::ProjectRelease]);
            let error = install(&plan, &scripted, quick())
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("包里没有完整的 sherpa-onnx 运行时"),
                "{what}: {error}"
            );
            assert_eq!(
                entries(&root.0),
                Vec::<String>::new(),
                "{what}: incomplete payload was promoted"
            );
            // The next source's complete runtime is installed instead.
            let root = scratch("runtime-incomplete-then-good");
            let scripted = Scripted::new([Reply::Serve(bad), Reply::Serve(runtime_archive())]);
            let plan = runtime_plan(&root.0, vec![Source::ProjectRelease, gitee()]);
            let installed = install(&plan, &scripted, quick()).await.unwrap();
            assert_eq!(scripted.called().len(), 2, "{what}");
            assert_eq!(installed, root.0.join(FIXTURE_RUNTIME), "{what}");
            assert!(sherpa_bin_in(&root.0).is_some(), "{what}");
        }
    }

    #[tokio::test]
    async fn native_download_windows_provider_only_dll_fails_over() {
        // The verified Windows release layout minus onnxruntime.dll: only its
        // provider DLL is left, which the loader cannot start the executable with.
        let only_provider: Vec<(String, &'static [u8])> =
            runtime_release(Host::Windows, true, true)
                .into_iter()
                .filter(|(name, _)| !name.to_ascii_lowercase().ends_with("/onnxruntime.dll"))
                .collect();
        let provider_only = archive_of(&only_provider);

        let root = scratch("windows-provider");
        let scripted = Scripted::new([Reply::Serve(provider_only.clone())]);
        let plan = runtime_plan_for(Host::Windows, &root.0, vec![Source::ProjectRelease]);
        let error = install(&plan, &scripted, quick())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("包里没有完整的 sherpa-onnx 运行时"),
            "{error}"
        );
        assert_eq!(
            entries(&root.0),
            Vec::<String>::new(),
            "an archive with only the provider DLL was promoted"
        );

        // The next source's complete Windows runtime is installed instead.
        let root = scratch("windows-provider-then-good");
        let scripted = Scripted::new([
            Reply::Serve(provider_only),
            Reply::Serve(archive_of(&runtime_release(Host::Windows, true, true))),
        ]);
        let plan = runtime_plan_for(
            Host::Windows,
            &root.0,
            vec![Source::ProjectRelease, gitee()],
        );
        let installed = install(&plan, &scripted, quick()).await.unwrap();
        assert_eq!(scripted.called().len(), 2, "the second source is tried");
        assert_eq!(installed, root.0.join(FIXTURE_RUNTIME));
        for name in [
            "bin/sherpa-onnx-offline.exe",
            "bin/onnxruntime.dll",
            "bin/onnxruntime_providers_shared.dll",
            "lib/onnxruntime.dll",
            "lib/sherpa-onnx-c-api.dll",
        ] {
            assert!(
                installed.join(name).is_file(),
                "{name} missing from the install"
            );
        }
        assert_eq!(entries(&root.0), vec![FIXTURE_RUNTIME.to_owned()]);
    }

    #[tokio::test]
    async fn native_download_rejects_incomplete_sensevoice_payloads() {
        let dir = NATIVE_MODELS[0].extracted_dir;
        let model = format!("{dir}/model.int8.onnx");
        let tokens = format!("{dir}/tokens.txt");
        let incomplete: Vec<(Vec<u8>, &str)> = vec![
            (packed(&[(model.as_str(), b"onnx" as &[u8])]), "model alone"),
            (packed(&[(tokens.as_str(), b"tokens" as &[u8])]), "no model"),
            (
                packed(&[(model.as_str(), b"" as &[u8]), (tokens.as_str(), b"tokens" as &[u8])]),
                "empty model",
            ),
        ];
        for (bad, what) in incomplete {
            let root = scratch("sensevoice-incomplete");
            let scripted = Scripted::new([Reply::Serve(bad.clone())]);
            let plan = model_plan(&root.0, vec![Source::ProjectRelease]);
            let error = install(&plan, &scripted, quick()).await.unwrap_err().to_string();
            assert!(error.contains("包里没有完整的 sensevoice-small"), "{what}: {error}");
            assert_eq!(entries(&root.0), Vec::<String>::new(), "{what}: incomplete payload was promoted");
            // The next source's complete model is installed instead.
            let root = scratch("sensevoice-incomplete-then-good");
            let scripted = Scripted::new([Reply::Serve(bad), Reply::Serve(sense_voice_archive())]);
            let plan = model_plan(&root.0, vec![Source::ProjectRelease, gitee()]);
            let installed = install(&plan, &scripted, quick()).await.unwrap();
            assert_eq!(scripted.called().len(), 2, "{what}");
            assert_eq!(installed, root.0.join(NATIVE_MODELS[0].id), "{what}");
            assert!(has_native_model_files(&installed, "sensevoice"), "{what}");
            assert_eq!(entries(&root.0), vec![NATIVE_MODELS[0].id.to_owned()], "{what}");
        }
    }

    #[tokio::test]
    async fn native_download_aborted_attempts_leave_no_staging() {
        // An HTTP attempt abandoned mid-transfer leaves nothing behind.
        let (base, _) = serve_http(vec![Served::Stalling {
            sent: 8,
            stall: Duration::from_secs(2),
            body: sense_voice_archive(),
        }]);
        let client = reqwest::Client::builder()
            .no_proxy()
            .user_agent("lyon-test")
            .build()
            .unwrap();
        let root = scratch("abort-http");
        let plan = model_plan(&root.0, vec![Source::Mirror(base)]);
        let limits = quick();
        let network = Network {
            client: &client,
            limits,
        };
        let aborted =
            tokio::time::timeout(Duration::from_millis(250), install(&plan, &network, limits))
                .await;
        assert!(aborted.is_err(), "the stalling transfer outlived the abort");
        assert_eq!(
            entries(&root.0),
            Vec::<String>::new(),
            "staging stayed after the abort"
        );

        // A git clone abandoned mid-clone leaves no staging directory either.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept() {
                held.push(socket);
            }
        });
        let parent = scratch("abort-git");
        let limits = Limits {
            total: Duration::from_secs(30),
            ..quick()
        };
        let aborted = tokio::time::timeout(
            Duration::from_millis(300),
            fetch_gitee_within(
                &parent.0,
                &format!("http://127.0.0.1:{port}/x.git"),
                "fixture.tar.bz2",
                &parent.0.join("dest.tar.bz2"),
                limits,
            ),
        )
        .await;
        assert!(aborted.is_err(), "the hanging clone outlived the abort");
        assert_eq!(
            entries(&parent.0),
            Vec::<String>::new(),
            "the clone directory stayed after the abort"
        );
    }

    #[test]
    fn native_download_runtime_dependencies_match_the_host() {
        let root = scratch("host-matrix");
        let case = |host: Host, files: &[(&str, &[u8])]| -> bool {
            let dir = root.0.join(format!("case-{}", crate::platform::serial()));
            for (name, bytes) in files {
                let path = dir.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, bytes).unwrap();
            }
            runtime_complete_for(&dir, host)
        };
        let exe_unix = "bin/sherpa-onnx-offline";
        let exe_windows = "bin/sherpa-onnx-offline.exe";
        let bin = b"binary" as &[u8];
        let ort = b"ort" as &[u8];
        let provider = b"provider" as &[u8];
        let api = b"api" as &[u8];
        let cxx = b"cxx" as &[u8];

        // Each host's release layout: the executable in bin and the libraries where the loader finds them.
        assert!(case(
            Host::Linux,
            &[
                (exe_unix, bin),
                ("lib/libonnxruntime.so.1.17.1", ort),
                ("lib/libsherpa-onnx-c-api.so", api),
            ]
        ));
        assert!(case(
            Host::MacOs,
            &[
                (exe_unix, bin),
                ("lib/libonnxruntime.1.17.1.dylib", ort),
                ("lib/libsherpa-onnx-c-api.dylib", api),
            ]
        ));
        // The verified Windows release layout: bin holds the executable, onnxruntime
        // and its provider; lib holds copies of both DLLs and the sherpa-onnx API DLLs.
        assert!(case(
            Host::Windows,
            &[
                (exe_windows, bin),
                ("bin/onnxruntime.dll", ort),
                ("bin/onnxruntime_providers_shared.dll", provider),
                ("lib/onnxruntime.dll", ort),
                ("lib/onnxruntime_providers_shared.dll", provider),
                ("lib/sherpa-onnx-c-api.dll", api),
                ("lib/sherpa-onnx-cxx-api.dll", cxx),
            ]
        ));
        // The loader finds onnxruntime.dll in the executable's bin or in the lib directory put on PATH.
        assert!(case(
            Host::Windows,
            &[(exe_windows, bin), ("bin/onnxruntime.dll", ort)]
        ));
        assert!(case(
            Host::Windows,
            &[(exe_windows, bin), ("lib/onnxruntime.dll", ort)]
        ));

        // Only the provider DLL, even next to the other release DLLs: the loader needs onnxruntime.dll itself.
        assert!(!case(
            Host::Windows,
            &[
                (exe_windows, bin),
                ("bin/onnxruntime_providers_shared.dll", provider),
                ("lib/onnxruntime_providers_shared.dll", provider),
                ("lib/sherpa-onnx-c-api.dll", api),
                ("lib/sherpa-onnx-cxx-api.dll", cxx),
            ]
        ));
        // An empty onnxruntime.dll, one in a directory the loader does not search, or another host's libraries is refused.
        assert!(!case(
            Host::Windows,
            &[
                (exe_windows, bin),
                ("bin/onnxruntime.dll", b"" as &[u8]),
                ("lib/onnxruntime.dll", b"" as &[u8]),
            ]
        ));
        // An empty bin/onnxruntime.dll shadows a valid lib copy the loader would otherwise find.
        assert!(!case(
            Host::Windows,
            &[
                (exe_windows, bin),
                ("bin/onnxruntime.dll", b"" as &[u8]),
                ("lib/onnxruntime.dll", ort),
                ("lib/onnxruntime_providers_shared.dll", provider),
                ("lib/sherpa-onnx-c-api.dll", api),
                ("lib/sherpa-onnx-cxx-api.dll", cxx),
            ]
        ));
        assert!(!case(
            Host::Windows,
            &[(exe_windows, bin), ("onnxruntime.dll", ort)]
        ));
        assert!(!case(
            Host::Windows,
            &[(exe_windows, bin), ("bin/nested/onnxruntime.dll", ort)]
        ));
        assert!(!case(
            Host::Windows,
            &[
                (exe_windows, bin),
                ("lib/libonnxruntime.so", ort),
                ("lib/libfixture.so", b"fixture" as &[u8]),
            ]
        ));
        assert!(!case(
            Host::Linux,
            &[(exe_unix, bin), ("lib/libonnxruntime.so", ort)]
        ));
        assert!(!case(
            Host::Linux,
            &[
                (exe_unix, bin),
                ("bin/onnxruntime.dll", ort),
                ("bin/sherpa-onnx-c-api.dll", api),
            ]
        ));
        assert!(!case(
            Host::MacOs,
            &[
                (exe_unix, bin),
                ("lib/libonnxruntime.so", ort),
                ("lib/libsherpa-onnx-c-api.so", api),
            ]
        ));
        assert!(!case(
            Host::Linux,
            &[
                (exe_windows, bin),
                ("lib/libonnxruntime.so", ort),
                ("lib/libsherpa-onnx-c-api.so", api),
            ]
        ));
    }

    /// R-TL-P0-6: `bin` and `lib` must be real directories. A link standing where
    /// either belongs is never followed, so pointing at a complete runtime does not
    /// make a payload recognised.
    #[cfg(unix)]
    #[test]
    fn native_download_runtime_rejects_a_linked_bin_or_lib() {
        let root = scratch("host-links");
        let real = root.0.join("real");
        let lay = |dir: &Path, files: &[(&str, &[u8])]| {
            for (name, bytes) in files {
                let path = dir.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, bytes).unwrap();
            }
        };
        let unix: &[(&str, &[u8])] = &[
            ("bin/sherpa-onnx-offline", b"binary"),
            ("lib/libonnxruntime.so.1.17.1", b"ort"),
            ("lib/libsherpa-onnx-c-api.so", b"api"),
        ];
        lay(&real, unix);
        assert!(runtime_complete_for(&real, Host::Linux), "the real layout is recognised");

        // A real `bin` beside a linked `lib`, then a linked `bin` beside a real `lib`.
        let linked_lib = root.0.join("linked-lib");
        lay(&linked_lib, &unix[..1]);
        std::os::unix::fs::symlink(real.join("lib"), linked_lib.join("lib")).unwrap();
        assert!(
            !runtime_complete_for(&linked_lib, Host::Linux),
            "a linked lib is not a runtime"
        );
        let linked_bin = root.0.join("linked-bin");
        lay(&linked_bin, &unix[1..]);
        std::os::unix::fs::symlink(real.join("bin"), linked_bin.join("bin")).unwrap();
        assert!(
            !runtime_complete_for(&linked_bin, Host::Linux),
            "a linked bin is not a runtime"
        );

        // The same on Windows, where a linked `lib` is the only place the loader
        // would find onnxruntime.dll.
        let real_win = root.0.join("real-win");
        lay(
            &real_win,
            &[
                ("bin/sherpa-onnx-offline.exe", b"binary"),
                ("lib/onnxruntime.dll", b"ort"),
            ],
        );
        assert!(runtime_complete_for(&real_win, Host::Windows));
        let linked_win = root.0.join("linked-win");
        lay(&linked_win, &[("bin/sherpa-onnx-offline.exe", b"binary")]);
        std::os::unix::fs::symlink(real_win.join("lib"), linked_win.join("lib")).unwrap();
        assert!(
            !runtime_complete_for(&linked_win, Host::Windows),
            "a linked lib holding onnxruntime.dll is not a runtime"
        );

        // Neither linked layout is found as an installed runtime below a base.
        let base = scratch("host-links-base");
        std::fs::rename(&linked_lib, base.0.join("linked-lib")).unwrap();
        std::fs::rename(&linked_bin, base.0.join("linked-bin")).unwrap();
        assert!(sherpa_bin_in(&base.0).is_none(), "a linked runtime is never installed");
        assert!(runtime_dir_in(&base.0).is_none(), "no candidate below the base is complete");
    }

    #[test]
    fn native_download_model_selectors_ignore_empty_files() {
        // Fixed INT8 requirement: an empty INT8 file next to a valid FP one never
        // falls back to the FP model; the directory is simply not installed.
        let dir = scratch("select-sense");
        std::fs::write(dir.0.join("model.int8.onnx"), b"").unwrap();
        std::fs::write(dir.0.join("model.onnx"), b"fp").unwrap();
        assert_eq!(
            sense_voice_model_file(&dir.0),
            None,
            "FP model is never a fallback for the INT8 requirement"
        );
        assert_eq!(sense_voice_tokens_file(&dir.0), None);
        assert!(!has_native_model_files(&dir.0, "sensevoice"));
        std::fs::write(dir.0.join("tokens.txt"), b"tokens").unwrap();
        assert!(
            !has_native_model_files(&dir.0, "sensevoice"),
            "FP-only directory with tokens still does not count as installed"
        );
        assert_eq!(
            sense_voice_tokens_file(&dir.0),
            Some(dir.0.join("tokens.txt"))
        );
        std::fs::write(dir.0.join("model.int8.onnx"), b"int8").unwrap();
        assert_eq!(
            sense_voice_model_file(&dir.0),
            Some(dir.0.join("model.int8.onnx")),
            "a non-empty INT8 model is the one selected"
        );
        assert!(has_native_model_files(&dir.0, "sensevoice"));
        // Only an empty INT8 model and an empty tokens file: nothing to select, not installed.
        let empty = scratch("select-empty");
        std::fs::write(empty.0.join("model.int8.onnx"), b"").unwrap();
        std::fs::write(empty.0.join("tokens.txt"), b"").unwrap();
        assert_eq!(sense_voice_model_file(&empty.0), None);
        assert_eq!(sense_voice_tokens_file(&empty.0), None);
        assert!(!has_native_model_files(&empty.0, "sensevoice"));

        // Whisper: empty INT8 files do not stand in for the valid FP ones, and any missing part means none.
        let dir = scratch("select-whisper");
        for (name, bytes) in [
            ("base-encoder.int8.onnx", b"" as &[u8]),
            ("base-encoder.onnx", b"fp-encoder" as &[u8]),
            ("base-decoder.int8.onnx", b"" as &[u8]),
            ("base-decoder.onnx", b"fp-decoder" as &[u8]),
            ("base-tokens.txt", b"tokens" as &[u8]),
        ] {
            std::fs::write(dir.0.join(name), bytes).unwrap();
        }
        assert_eq!(
            whisper_model_files(&dir.0),
            Some((
                dir.0.join("base-encoder.onnx"),
                dir.0.join("base-decoder.onnx"),
                dir.0.join("base-tokens.txt")
            ))
        );
        assert!(has_native_model_files(&dir.0, "whisper"));
        std::fs::write(dir.0.join("base-encoder.int8.onnx"), b"int8-encoder").unwrap();
        assert_eq!(
            whisper_model_files(&dir.0).map(|(enc, _, _)| enc),
            Some(dir.0.join("base-encoder.int8.onnx")),
            "a non-empty INT8 encoder still wins"
        );
        std::fs::remove_file(dir.0.join("base-decoder.onnx")).unwrap();
        assert_eq!(
            whisper_model_files(&dir.0),
            None,
            "an empty INT8 decoder does not stand in for the missing FP one"
        );
        assert!(!has_native_model_files(&dir.0, "whisper"));
    }

    #[tokio::test]
    async fn native_download_publication_leaves_the_old_target_untouched_when_it_fails() {
        // A staging directory that cannot be exchanged in makes the publication fail
        // outright: the old target is never moved aside, so it stays in place and no
        // `.unusable` directory appears.
        let root = scratch("publish-missing");
        let target = root.0.join("sensevoice-small");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old.onnx"), b"old").unwrap();
        let failed = replace_directory(&root.0.join("missing-staging"), &target).await;
        assert!(failed.is_err(), "moving a missing directory succeeded");
        assert_eq!(
            std::fs::read(target.join("old.onnx")).unwrap(),
            b"old",
            "the old target was disturbed by a failed publication"
        );
        assert_eq!(
            entries(&root.0),
            vec!["sensevoice-small".to_owned()],
            "an .unusable directory stayed behind after the failure"
        );
    }

    #[tokio::test]
    async fn native_download_publication_removes_replaced_file_and_link_targets() {
        // An old regular file at the target is moved aside and must be removed once
        // the new directory is in place, leaving no `.unusable` name behind.
        let root = scratch("publish-file");
        let target = root.0.join("sensevoice-small");
        std::fs::write(&target, b"old file").unwrap();
        let from = root.0.join("new-model");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("model.onnx"), b"new").unwrap();
        if !replaces_existing(&from, &target).await {
            assert_eq!(
                std::fs::read(&target).unwrap(),
                b"old file",
                "the old file stays at the destination"
            );
            assert_eq!(
                entries(&root.0),
                vec!["new-model".to_owned(), "sensevoice-small".to_owned()]
            );
            return;
        }
        assert!(
            target.is_dir()
                && !std::fs::symlink_metadata(&target)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
            "the new directory is in place"
        );
        assert_eq!(std::fs::read(target.join("model.onnx")).unwrap(), b"new");
        assert_eq!(
            entries(&root.0),
            vec!["sensevoice-small".to_owned()],
            "the replaced file was left under an .unusable name"
        );

        // A symlink at the target is removed itself, never followed: what it points at stays.
        #[cfg(unix)]
        {
            let root = scratch("publish-link");
            let elsewhere = scratch("publish-link-target");
            std::fs::write(elsewhere.0.join("keep.txt"), b"keep").unwrap();
            let target = root.0.join("sensevoice-small");
            std::os::unix::fs::symlink(&elsewhere.0, &target).unwrap();
            let from = root.0.join("new-model");
            std::fs::create_dir_all(&from).unwrap();
            std::fs::write(from.join("model.onnx"), b"new").unwrap();
            if !replaces_existing(&from, &target).await {
                assert!(
                    std::fs::symlink_metadata(&target)
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    "the link stays at the destination"
                );
                return;
            }
            assert_eq!(std::fs::read(target.join("model.onnx")).unwrap(), b"new");
            assert_eq!(
                std::fs::read(elsewhere.0.join("keep.txt")).unwrap(),
                b"keep",
                "the symlink's target was touched"
            );
            assert_eq!(
                entries(&root.0),
                vec!["sensevoice-small".to_owned()],
                "the replaced symlink was left under an .unusable name"
            );
        }
    }

    // ---- LYON-VOICE-CONFIG-25: strict external route and native model choice ----

    /// Serialises the tests that point the profile configuration root at a scratch directory.
    static CONFIG_LOCK: Mutex<()> = Mutex::new(());

    /// Takes [`CONFIG_LOCK`]; a lock poisoned by an earlier test failure is still held,
    /// so one failing test does not fail the others with poison errors.
    fn hold_config() -> std::sync::MutexGuard<'static, ()> {
        CONFIG_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Points the profile configuration root at a scratch directory while held and
    /// restores the previous value on drop. Callers hold [`CONFIG_LOCK`].
    struct ConfigHome {
        _root: Scratch,
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl ConfigHome {
        fn new() -> ConfigHome {
            let root = scratch("config-home");
            let names: &[&'static str] = if cfg!(windows) {
                &["APPDATA"]
            } else {
                &["XDG_CONFIG_HOME"]
            };
            let mut previous = Vec::new();
            for name in names {
                previous.push((*name, std::env::var_os(name)));
            }
            // SAFETY: holders serialise through CONFIG_LOCK and the suite runs one test at a time.
            unsafe {
                if cfg!(windows) {
                    std::env::set_var("APPDATA", &root.0);
                } else {
                    std::env::set_var("XDG_CONFIG_HOME", &root.0);
                }
            }
            ConfigHome {
                _root: root,
                previous,
            }
        }
    }

    impl Drop for ConfigHome {
        fn drop(&mut self) {
            // SAFETY: as in `new`.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    /// Points the voice data directory (`XDG_DATA_HOME`/`LOCALAPPDATA`) at a scratch
    /// directory while held and restores the previous value on drop. Callers hold
    /// [`CONFIG_LOCK`].
    struct DataHome(Scratch, Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl DataHome {
        fn root(&self) -> &Path {
            &self.0 .0
        }

        fn new() -> DataHome {
            let root = scratch("data-home");
            let names: &[&'static str] = if cfg!(windows) {
                &["LOCALAPPDATA"]
            } else {
                &["XDG_DATA_HOME"]
            };
            let previous = names.iter().map(|n| (*n, std::env::var_os(n))).collect();
            // SAFETY: holders serialise through CONFIG_LOCK and the suite runs one test at a time.
            unsafe {
                for name in names {
                    std::env::set_var(name, &root.0);
                }
            }
            DataHome(root, previous)
        }
    }

    impl Drop for DataHome {
        fn drop(&mut self) {
            // SAFETY: as in `new`.
            unsafe {
                for (name, value) in &self.1 {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    /// Lays out a complete-looking built-in voice install below `data`: the runtime
    /// (`sherpa-onnx-offline` and the websocket server, each exiting at once, with
    /// non-empty library stubs) and the sensevoice-small model files. Enough for
    /// the readiness checks; the binaries never transcribe.
    fn plant_installed_builtin_voice(data: &Path) {
        let data = &data.join("lyon").join("voice");
        let runtime = data.join("runtime");
        let host = host();
        for (name, bytes) in runtime_release(host, true, true) {
            let path = runtime.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
        }
        let exit_now = if cfg!(windows) { "@echo off\r\nexit /b 1\r\n" } else { "#!/bin/sh\nexit 1\n" };
        let ws_server = if cfg!(windows) { "sherpa-onnx-offline-websocket-server.exe" } else { "sherpa-onnx-offline-websocket-server" };
        let bin = runtime.join(FIXTURE_RUNTIME).join("bin");
        for exe in [bin.join(host.exe()), bin.join(ws_server)] {
            std::fs::write(&exe, exit_now).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let spec = &NATIVE_MODELS[0];
        let model = data.join("models").join(spec.extracted_dir);
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("model.int8.onnx"), b"model").unwrap();
        std::fs::write(model.join("tokens.txt"), b"tokens\n").unwrap();
        assert!(sherpa_bin_path().is_some() && native_model_dir(BUILTIN_MODEL_ID).is_some(), "fixture install is complete");
    }

    fn write_profiles(entries: &[(&str, &str, &str)], default: &str, last: &str) {
        let path = crate::profiles::config_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut profiles = serde_json::Map::new();
        for (name, base_url, model) in entries {
            profiles.insert(
                (*name).to_owned(),
                json!({"base_url": base_url, "model": model}),
            );
        }
        let body = json!({"default": default, "last_profile": last, "profiles": profiles});
        std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap()).unwrap();
    }

    #[test]
    fn voice_config_external_route_ready_requires_exact_profile_or_http_url() {
        if crate::run_env_fixture_in_child() { return; }
        let _lock = hold_config();
        let _home = ConfigHome::new();
        let external = |profile: &str| VoiceConfig {
            source: "external".into(),
            external_profile: profile.into(),
            model: "gpt-4o-transcribe".into(),
            ..Default::default()
        };
        // Without a saved profile nothing is ready, even before a chat default exists.
        assert!(!voice_external_route_ready(&external("work")));
        let chat_base = "http://127.0.0.1:1/v1";
        let work_base = "http://127.0.0.1:2/v1";
        write_profiles(
            &[
                ("chat", chat_base, "chat-model"),
                ("work", work_base, "gpt-4o-transcribe"),
            ],
            "chat",
            "chat",
        );
        // An exact saved profile, or profile/model on a saved profile, is ready.
        assert!(voice_external_route_ready(&external("work")));
        assert!(voice_external_route_ready(&external("work/gpt-4o-mini")));
        // A stale profile, a bare model id, an empty spec or a missing part never
        // falls back to the chat default or last profile.
        assert!(!voice_external_route_ready(&external("deleted")));
        assert!(!voice_external_route_ready(&external("gpt-4o-transcribe")));
        assert!(!voice_external_route_ready(&external("chat-model")));
        assert!(!voice_external_route_ready(&external("")));
        assert!(!voice_external_route_ready(&external("work/")));
        assert!(!voice_external_route_ready(&external("/gpt-4o")));
        // A custom URL is ready only when it is a valid http(s) URL with a host.
        for good in [
            "http://127.0.0.1:1/v1",
            "https://voice.example/v1",
            " http://localhost:9/v1/ ",
        ] {
            let cfg = VoiceConfig {
                base_url: good.into(),
                ..Default::default()
            };
            assert!(voice_external_route_ready(&cfg), "{good}");
        }
        for bad in [
            "not a url",
            "ftp://voice.example/v1",
            "file:///tmp/voice",
            "http://",
            "http://host/a b",
            "ws://host/v1",
        ] {
            let cfg = VoiceConfig {
                base_url: bad.into(),
                ..Default::default()
            };
            assert!(!voice_external_route_ready(&cfg), "{bad}");
        }
    }

    #[test]
    fn voice_config_preferred_native_model_keeps_explicit_whisper() {
        let cfg = |language: &str, native_model: &str| VoiceConfig {
            language: language.into(),
            native_model: native_model.into(),
            ..Default::default()
        };
        // The single built-in model wins over any legacy Whisper id, whatever the
        // language, whatever is installed, and the stored config is normalised to it.
        for legacy in ["whisper-turbo", "whisper-base", "whisper-small", "whisper-1", "whisper-large-v3-turbo", "", "gpt-4o-transcribe"] {
            for language in ["fr", "en", "zh", "auto"] {
                let mut stored = cfg(language, legacy);
                assert_eq!(preferred_native_model_id(&stored), "sensevoice-small", "{legacy} / {language}");
                let changed = stored.normalize_legacy();
                assert_eq!(stored.native_model, "sensevoice-small", "{legacy} / {language}");
                assert!(changed || legacy.is_empty(), "normalising {legacy} reports the change");
                assert!(!stored.normalize_legacy(), "normalising is idempotent");
            }
        }
        let builtin = cfg("en", "sensevoice-small");
        assert_eq!(preferred_native_model_id(&builtin), "sensevoice-small");
        assert_eq!(NATIVE_MODELS.len(), 1);
        assert_eq!(NATIVE_MODELS[0].id, BUILTIN_MODEL_ID);
        assert_eq!(NATIVE_MODELS[0].kind, "sensevoice");
        assert!(find_native_spec("whisper-turbo").is_none());
        assert!(find_native_spec("SENSEVOICE-SMALL").is_some());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn voice_config_valid_external_profile_uses_only_that_profile() {
        if crate::run_env_fixture_in_child() { return; }
        use axum::{Router, routing::post};
        let _lock = hold_config();
        let _home = ConfigHome::new();
        let chat_hit = Arc::new(AtomicBool::new(false));
        let flag_chat = chat_hit.clone();
        let chat_app = Router::new().route(
            "/v1/audio/transcriptions",
            post(move || {
                let flag = flag_chat.clone();
                async move {
                    flag.store(true, Ordering::SeqCst);
                    (axum::http::StatusCode::OK, axum::Json(json!({"text": "CHAT"})))
                }
            }),
        );
        let work_hit = Arc::new(AtomicBool::new(false));
        let flag_work = work_hit.clone();
        let work_app = Router::new().route(
            "/v1/audio/transcriptions",
            post(move || {
                let flag = flag_work.clone();
                async move {
                    flag.store(true, Ordering::SeqCst);
                    (axum::http::StatusCode::OK, axum::Json(json!({"text": "hello from work"})))
                }
            }),
        );
        let chat_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chat_addr = chat_listener.local_addr().unwrap();
        let chat_server = tokio::spawn(async move { let _ = axum::serve(chat_listener, chat_app).await; });
        let work_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let work_addr = work_listener.local_addr().unwrap();
        let work_server = tokio::spawn(async move { let _ = axum::serve(work_listener, work_app).await; });
        let chat_base = format!("http://{chat_addr}/v1");
        let work_base = format!("http://{work_addr}/v1");
        // Saved external profiles are ignored: neither the named profile nor the
        // default one is an STT route any more.
        write_profiles(
            &[("chat", chat_base.as_str(), "chat-model"), ("work", work_base.as_str(), "gpt-4o-transcribe")],
            "chat",
            "chat",
        );
        let mut stored = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            base_url: work_base.clone(),
            api_key: "sk-work".into(),
            ..Default::default()
        };
        assert!(stored.normalize_legacy(), "an external profile is a legacy config");
        assert_eq!(stored.source, "local");
        assert!(stored.external_profile.is_empty() && stored.base_url.is_empty() && stored.api_key.is_empty());
        assert_eq!(stored.native_model, BUILTIN_MODEL_ID);
        // The un-normalised legacy shape still only reaches the built-in model: it
        // either transcribes locally or fails closed naming it; no profile endpoint
        // and no chat default ever receive audio.
        let legacy = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            base_url: work_base,
            api_key: "sk-work".into(),
            ..Default::default()
        };
        let wav = encode_wav(&synth_speech_with_silence(), SAMPLE_RATE);
        match transcribe_pcm(synth_speech_with_silence(), &legacy, None, None).await {
            Ok(res) => assert!(
                res.backend_used.starts_with("daemon:sensevoice-small")
                    || res.backend_used.starts_with("native:sensevoice-small"),
                "{}",
                res.backend_used
            ),
            Err(error) => assert!(error.to_string().contains("sensevoice-small") || error.to_string().contains("本地原生语音模型"), "{error}"),
        }
        let _ = wav;
        assert!(!work_hit.load(Ordering::SeqCst), "the saved external profile received audio");
        assert!(!chat_hit.load(Ordering::SeqCst), "the chat default profile received audio");
        chat_server.abort();
        work_server.abort();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn voice_config_stale_external_route_fails_closed() {
        if crate::run_env_fixture_in_child() { return; }
        use axum::{Router, routing::post};
        let _lock = hold_config();
        let _home = ConfigHome::new();
        // Isolate the voice data directory too: a real sensevoice-small may be installed on
        // this machine, and this test is about the built-in model being absent.
        let _data = DataHome::new();
        let leaked = Arc::new(AtomicBool::new(false));
        let flag = leaked.clone();
        let app = Router::new().route(
            "/v1/audio/transcriptions",
            post(move || {
                let flag = flag.clone();
                async move {
                    flag.store(true, Ordering::SeqCst);
                    (axum::http::StatusCode::OK, axum::Json(json!({"text": "LEAKED TO CHAT"})))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let chat_base = format!("http://{addr}/v1");
        write_profiles(&[("chat", chat_base.as_str(), "chat-model")], "chat", "chat");
        let raw = synth_speech_with_silence();

        // A deleted profile is stale: it is normalised away and the transcription
        // fails closed on the built-in model, with no request to the chat default.
        let mut stale = VoiceConfig {
            source: "external".into(),
            external_profile: "deleted".into(),
            model: "gpt-4o-transcribe".into(),
            local_engine: "whisper-cli".into(),
            local_model_path: "/nonexistent/model.bin".into(),
            ..Default::default()
        };
        assert!(stale.normalize_legacy());
        assert!(stale.external_profile.is_empty() && stale.base_url.is_empty());
        assert_eq!(stale.source, "local");
        let error = transcribe_pcm(raw.clone(), &stale, None, None)
            .await
            .expect_err("a stale external profile fails closed")
            .to_string();
        assert!(error.contains("sensevoice-small") || error.contains("本地原生语音模型"), "{error}");
        assert!(!leaked.load(Ordering::SeqCst), "a stale profile leaked audio to the chat default profile");

        // A legacy external shape that was never normalised fails closed as well:
        // the local engine is explicitly native and nothing is installed.
        let mut legacy = VoiceConfig {
            source: "external".into(),
            external_profile: "deleted".into(),
            model: "gpt-4o-transcribe".into(),
            local_engine: "native".into(),
            ..Default::default()
        };
        assert!(legacy.normalize_legacy());
        let error = transcribe_pcm(raw.clone(), &legacy, None, None)
            .await
            .expect_err("an un-normalised legacy external shape fails closed")
            .to_string();
        assert!(error.contains("sensevoice-small") || error.contains("本地原生语音模型"), "{error}");
        assert!(!leaked.load(Ordering::SeqCst), "an un-normalised legacy route sent audio");

        // An invalid custom URL is still rejected by the config validator and
        // sends nothing: the legacy field is normalised away rather than dialled.
        let mut invalid_url = VoiceConfig {
            base_url: "ftp://voice.example/v1".into(),
            local_engine: "whisper-cli".into(),
            local_model_path: "/nonexistent/model.bin".into(),
            ..Default::default()
        };
        assert!(invalid_url.normalize_legacy());
        assert!(invalid_url.base_url.is_empty(), "an invalid custom URL is dropped, not kept");
        let error = transcribe_pcm(raw, &invalid_url, None, None)
            .await
            .expect_err("an invalid custom URL fails closed")
            .to_string();
        assert!(error.contains("sensevoice-small") || error.contains("本地原生语音模型"), "{error}");
        assert!(!leaked.load(Ordering::SeqCst), "an invalid custom URL sent audio");
        server.abort();
    }


    // ---- Voice v3: one built-in model, verified installers, hardened daemon ----

    /// The model catalogue is locked to exactly one entry: the built-in
    /// `sensevoice-small` int8 spec, pinned to `sherpa-onnx` v2.0.4, with no
    /// network fallback behind a legacy Whisper/external id.
    #[test]
    fn voice_v3_single_model_locked() {
        assert_eq!(BUILTIN_MODEL_ID, "sensevoice-small");
        assert_eq!(NATIVE_MODELS.len(), 1, "voice v3 ships exactly one built-in model");
        let spec = &NATIVE_MODELS[0];
        assert_eq!(spec.id, BUILTIN_MODEL_ID);
        assert_eq!(spec.kind, "sensevoice");
        assert_eq!(spec.sha256, SENSEVOICE_SHA256);
        assert_eq!(SENSEVOICE_SHA256.len(), 64);
        assert!(SENSEVOICE_SHA256.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(SHERPA_RELEASE_TAG, "v2.0.4");
        for digest in [
            SHERPA_RUNTIME_SHA256_LINUX_X64,
            SHERPA_RUNTIME_SHA256_LINUX_AARCH64,
            SHERPA_RUNTIME_SHA256_MACOS_UNIVERSAL2,
            SHERPA_RUNTIME_SHA256_WINDOWS_X64,
        ] {
            assert_eq!(digest.len(), 64, "{digest}");
            assert!(digest.chars().all(|c| c.is_ascii_hexdigit()), "{digest}");
        }
        let (archive, _) = runtime_archive_for_host().expect("the host has a pinned runtime archive");
        assert!(archive.starts_with("sherpa-onnx-v2.0.4-"), "{archive}");
        assert!(archive.ends_with(".tar.bz2"), "{archive}");
        // No TTS binaries in any host's archive: the x64/macOS/Windows builds say
        // so in the name, the Linux ARM64 build is the `-shared-cpu` variant.
        assert!(
            archive.ends_with("-no-tts.tar.bz2") || archive.ends_with("-shared-cpu.tar.bz2"),
            "{archive} is neither the no-tts nor the shared-cpu variant"
        );
        assert!(find_native_spec("whisper-turbo").is_none());
        assert!(find_native_spec("whisper-base").is_none());
        assert!(find_native_spec("SENSEVOICE-SMALL").is_some());
        assert_eq!(find_native_spec(BUILTIN_MODEL_ID).unwrap().id, BUILTIN_MODEL_ID);
        // Every legacy id is an alias of the single built-in model.
        for legacy in ["whisper-turbo", "whisper-base", "whisper-small", "whisper-1", "whisper-large-v3-turbo", "gpt-4o-transcribe", ""] {
            let mut cfg = VoiceConfig { native_model: legacy.into(), source: "external".into(), base_url: "http://127.0.0.1:9/v1".into(), ..Default::default() };
            assert_eq!(preferred_native_model_id(&cfg), BUILTIN_MODEL_ID, "{legacy}");
            let changed = cfg.normalize_legacy();
            assert_eq!(cfg.native_model, BUILTIN_MODEL_ID, "{legacy}");
            assert_eq!(cfg.source, "local", "{legacy}");
            assert!(cfg.base_url.is_empty() && cfg.api_key.is_empty() && cfg.external_profile.is_empty(), "{legacy}");
            assert!(changed, "{legacy}: a legacy config reports the rewrite");
            assert!(!cfg.normalize_legacy(), "{legacy}: normalising is idempotent");
        }
    }

    /// Streaming commits are incremental: each pause freezes exactly the
    /// uncommitted tail, the cursor advances by what was committed, speech is
    /// never handed to the decoder twice, and a trailing pause leaves nothing
    /// for `final_tail` to decode again.
    #[test]
    fn voice_v3_incremental_stream_commit() {
        use super::segments::{ClauseCommitter, CommitReason, Tick, PAUSE_COMMIT_MS};
        const FRAME: usize = SAMPLE_RATE as usize / 50;
        let speech = |frames: usize| std::iter::repeat_n([4000i16; FRAME], frames).flatten().collect::<Vec<_>>();
        let silence = |frames: usize| std::iter::repeat_n([0i16; FRAME], frames).flatten().collect::<Vec<_>>();
        let pause = PAUSE_COMMIT_MS as usize / 20 + 10;
        let script = [speech(60), silence(pause), speech(60), silence(pause)].concat();
        let mut committer = ClauseCommitter::default();
        let mut pcm: Vec<i16> = Vec::new();
        let mut commits: Vec<(usize, usize)> = Vec::new();
        for chunk in script.chunks(FRAME) {
            pcm.extend_from_slice(chunk);
            match committer.tick(&pcm) {
                Tick::Idle => {}
                Tick::Preview { .. } => {}
                Tick::Commit { start, samples, reason } => {
                    assert_eq!(reason, CommitReason::Pause);
                    commits.push((start, samples));
                }
            }
        }
        assert_eq!(commits.len(), 2, "both clauses are frozen on their trailing pause");
        // Commits start where the previous one ended (or later) and never overlap.
        let mut prev_end = 0;
        for (start, samples) in commits.iter().copied() {
            assert!(start >= prev_end, "a commit re-decodes frozen audio: {start} < {prev_end}");
            assert!(samples > 0);
            prev_end = start + samples;
        }
        // Each committed window covers speech only: it ends inside its trailing pause
        // and starts at/after the end of the previous clause's speech.
        assert!(commits[0].0 == 0, "the first commit starts at the capture start");
        assert!(commits[1].0 >= 60 * FRAME, "the second commit starts after the first clause: {}", commits[1].0);
        assert!(prev_end <= pcm.len());
        assert!(committer.final_tail().is_none(), "a trailing pause leaves no uncommitted speech: {:?}", committer.final_tail());
        // Speech that continues past the end without a pause is left for final_tail.
        pcm.extend_from_slice(&speech(60));
        assert!(matches!(committer.tick(&pcm), Tick::Preview { .. }), "uncommitted speech is only previewed");
        let (start, samples) = committer.final_tail().expect("trailing speech waits for final_tail");
        assert!(start >= prev_end, "final_tail starts after the last commit: {start} < {prev_end}");
        assert!(samples > 0);
    }

    /// `StreamSession` over a growing capture: the slice fed to `tick` always
    /// starts at the cursor, every commit decodes exactly its own slice-relative
    /// range, the cursor advances by what was committed, a clause longer than the
    /// old 8 s window is still frozen whole, and `finish` on the freshest buffer
    /// includes audio that arrived after the last VAD tick. A failed tail decode is
    /// reported instead of dropped, and trailing silence yields nothing.
    #[tokio::test]
    async fn voice_v3_stream_session_cursor_finish_and_failed_tail() {
        const FRAME: usize = SAMPLE_RATE as usize / 50;
        let speech = |frames: usize| std::iter::repeat_n([4000i16; FRAME], frames).flatten().collect::<Vec<_>>();
        let silence = |frames: usize| std::iter::repeat_n([0i16; FRAME], frames).flatten().collect::<Vec<_>>();
        let pause = 400 / 20 + 10;
        // The decode records how much audio it was handed for each commit/preview.
        let decoded: std::sync::Arc<std::sync::Mutex<Vec<usize>>> = Default::default();
        // 1 s speech, pause, 10 s speech (split at MAX_CLAUSE_MS = 9 s), then a pause.
        let script = [speech(50), silence(pause), speech(500), silence(pause)].concat();
        let mut pcm: Vec<i16> = Vec::new();
        let mut session = StreamSession::default();
        let mut commits = 0;
        let mut last_committed_cursor = 0;
        for chunk in script.chunks(FRAME * 5) {
            pcm.extend_from_slice(chunk);
            let window = pcm[session.cursor()..].to_vec();
            let log = decoded.clone();
            let step = session.tick(&window, move |buf| {
                log.lock().unwrap().push(buf.len());
                async move { Some("x".repeat(buf.len() / FRAME)) }
            }).await;
            if let Some(step) = step
            && let Some(clause) = step.committed_now
            {
                commits += 1;
                assert!(session.cursor() > last_committed_cursor, "cursor advances on commit");
                assert!(session.cursor() <= pcm.len(), "cursor never passes the capture");
                // The committed text length equals the decoded clause length in frames;
                // the cursor advance may add whole silent frames that preceded the clause.
                assert_eq!(clause.len() * FRAME, decoded.lock().unwrap().last().copied().unwrap_or(0), "commit freezes exactly what it decoded");
                assert!(session.cursor() - last_committed_cursor >= clause.len() * FRAME, "cursor advances by at least the decoded clause");
                assert_eq!((session.cursor() - last_committed_cursor) % FRAME, 0, "whole frames only");
                last_committed_cursor = session.cursor();
            }
        }
        assert_eq!(commits, 3, "the 1 s clause, the 9 s limit, then the rest on its pause");
        assert_eq!(session.committed_count(), 3);
        // The 9 s piece was decoded whole (no 8 s cap) and the cursor never
        // re-decodes frozen audio (each commit's length equals the cursor advance).
        let lengths = decoded.lock().unwrap().clone();
        assert_eq!(lengths.iter().filter(|len| **len == 450 * FRAME).count(), 1, "the 9 s piece is decoded whole: {lengths:?}");
        assert_eq!(session.cursor(), last_committed_cursor);

        // Audio that arrives after the last tick is part of the final tail: feed the
        // session a fresh, longer buffer that the committer has never seen.
        let tail = [r64_speech(30), r64_silence(pause)].concat();
        let fresh = [pcm.clone(), tail].concat();
        let cursor = session.cursor();
        let outcome = session.finish(&fresh[cursor..], |buf| async move { Some(format!("{}", buf.len() / FRAME)) }).await;
        let FinishOutcome::Clause(text) = outcome else {
            panic!("the late audio is a clause: {outcome:?}");
        };
        assert_eq!(text, "30", "the final decode covered the 30 frames that arrived after the last tick");
        assert_eq!(session.committed_count(), 4, "two ticks, the final tail, then nothing for silence");
        assert_eq!(session.cursor(), fresh.len(), "cursor now covers the whole capture");

        // Trailing silence only: nothing to decode, nothing lost.
        let quiet = [fresh.clone(), silence(pause)].concat();
        let cursor = session.cursor();
        assert_eq!(
            session.finish(&quiet[cursor..], |_| async { panic!("silence must not be decoded") }).await,
            FinishOutcome::Nothing
        );

        // Speech in the tail but the warm preview yields nothing: reported, cursor unchanged.
        let late = [quiet.clone(), speech(20)].concat();
        let cursor = session.cursor();
        let outcome = session.finish(&late[cursor..], |_| async { None }).await;
        assert_eq!(outcome, FinishOutcome::DecodeFailed { start: pause * FRAME, samples: 20 * FRAME, committed: Vec::new() }, "a failed tail decode is reported to the end of the buffer, not dropped");
        assert_eq!(session.cursor(), cursor, "a failed decode does not advance the cursor");
        assert_eq!(session.committed_count(), 4);
        // The caller re-decodes it with the full engine and appends it.
        session.push_final_clause("late words", 20 * FRAME);
        assert_eq!(session.committed_count(), 5);
        assert!(session.committed_text().ends_with("late words"));
        assert_eq!(session.cursor(), cursor + 20 * FRAME);
    }

    /// Local polish is deterministic and offline; async polish only ever runs on
    /// the active chat model, and an unreachable model leaves the raw clause
    /// untouched within the time budget (the live path never blocks on polish).
    #[tokio::test]
    async fn voice_v3_local_and_async_polish() {
        let cfg = VoiceConfig { polish: true, ..Default::default() };
        let client = reqwest::Client::new();
        let dead = Model::new("http://127.0.0.1:9/v1", None, "m").unwrap();
        assert_eq!(polish_clause_async(&client, &dead, "短", &cfg, None).await, None, "a one-character clause is not polished");
        let started = std::time::Instant::now();
        let polished = polish_clause_async(&client, &dead, "帮我修一下 terminal.rs 的 bug", &cfg, None).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "polish is bounded by its timeout");
        assert_eq!(polished, None, "an unreachable polish model leaves the clause alone");
        let local = local_polish("帮我修一下 terminal  点 RS 的 bug", None);
        assert!(local.contains("terminal.rs"), "{local}");
        assert!(!local.contains("点"), "{local}");
        let no_polish = VoiceConfig { polish: false, ..Default::default() };
        assert_eq!(polish_clause_async(&client, &dead, "帮我修一下 terminal.rs 的 bug", &no_polish, None).await, None, "polish disabled");
    }

    /// Every runtime digest is a real 64-hex SHA-256, the hosts are pinned to
    /// distinct archives and dirs, and nothing keeps the fabricated patterned
    /// values. With `LYON_VOICE_RELEASE_JSON` pointing at the downloaded
    /// `api.github.com/repos/k2-fsa/sherpa-onnx/releases/tags/v2.0.4` body, each
    /// pinned runtime digest is checked against the asset that release publishes.
    /// The model archive is published by a different release (`asr-models`), so its
    /// pin is only ever checked against the separate `asr-models` release body
    /// (`LYON_VOICE_MODELS_JSON`), never against the runtime manifest: looking it
    /// up there would either fail or, worse, match some unrelated asset.
    #[test]
    fn voice_v3_runtime_digests_match_release() {
        for digest in [
            SHERPA_RUNTIME_SHA256_LINUX_X64,
            SHERPA_RUNTIME_SHA256_LINUX_AARCH64,
            SHERPA_RUNTIME_SHA256_MACOS_UNIVERSAL2,
            SHERPA_RUNTIME_SHA256_WINDOWS_X64,
            SENSEVOICE_SHA256,
        ] {
            assert_eq!(digest.len(), 64, "{digest}");
            assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()), "{digest} is not hex");
            assert_ne!(&digest[26..30], "abcd", "fabricated-looking digest {digest}");
        }
        let hosts = [
            ("Linux/x86_64", "sherpa-onnx-v2.0.4-linux-x64-shared-no-tts.tar.bz2", SHERPA_RUNTIME_SHA256_LINUX_X64),
            ("Linux/aarch64", "sherpa-onnx-v2.0.4-linux-aarch64-shared-cpu.tar.bz2", SHERPA_RUNTIME_SHA256_LINUX_AARCH64),
            ("Darwin", "sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts.tar.bz2", SHERPA_RUNTIME_SHA256_MACOS_UNIVERSAL2),
            ("Windows", "sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts.tar.bz2", SHERPA_RUNTIME_SHA256_WINDOWS_X64),
        ];
        let mut seen = std::collections::HashSet::new();
        for (host, archive, digest) in hosts {
            assert!(seen.insert(archive), "{archive} pinned twice");
            assert!(archive.starts_with("sherpa-onnx-v2.0.4-"), "{host}: {archive}");
            assert!(archive.ends_with(".tar.bz2"), "{host}: {archive}");
            assert_ne!(digest, SENSEVOICE_SHA256);
        }
        let sh = include_str!("../install.sh");
        let ps1 = include_str!("../install.ps1");
        for (host, archive, digest) in hosts {
            let text = if host == "Windows" { ps1 } else { sh };
            assert!(text.contains(archive) && text.contains(digest), "{host}: installer must pin {archive} = {digest}");
        }
        // The model pin is bound to the `asr-models` release both here and in the
        // installers: the same archive, digest and release base everywhere.
        const MODEL: &str = "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2";
        const MODELS_RELEASE: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models";
        for text in [sh, ps1] {
            assert!(text.contains(MODEL) && text.contains(SENSEVOICE_SHA256), "installer must pin {MODEL} = {SENSEVOICE_SHA256}");
            assert!(text.contains(MODELS_RELEASE), "installer must fetch the model from the {MODELS_RELEASE} release");
        }
        let digest_of = |body: &str, name: &str| -> Option<String> {
            let release: serde_json::Value = serde_json::from_str(body).unwrap();
            release["assets"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"] == name)
                .map(|a| a["digest"].as_str().unwrap().strip_prefix("sha256:").unwrap().to_owned())
        };
        // Each release body (when provided) is the authority for its own assets only.
        if let Some(path) = std::env::var_os("LYON_VOICE_RELEASE_JSON") {
            let body = std::fs::read_to_string(path).unwrap();
            for (host, archive, digest) in hosts {
                assert_eq!(digest_of(&body, archive).as_deref(), Some(digest), "{host}: {archive}");
            }
            // The runtime release never carries the model archive: a manifest that
            // does is not the v2.0.4 runtime release the pins are for.
            assert!(digest_of(&body, MODEL).is_none(), "the model archive is not a v2.0.4 runtime asset; it is published by the asr-models release");
        }
        if let Some(path) = std::env::var_os("LYON_VOICE_MODELS_JSON") {
            let body = std::fs::read_to_string(path).unwrap();
            assert_eq!(digest_of(&body, MODEL).as_deref(), Some(SENSEVOICE_SHA256), "asr-models release digest of {MODEL}");
            for (_, archive, _) in hosts {
                assert!(digest_of(&body, archive).is_none(), "{archive} is a runtime asset, not an asr-models asset");
            }
        }
    }

    /// The installers bundle the built-in model + runtime, verify SHA-256 against
    /// the digests GitHub publishes for each asset, allow opting out, keep
    /// HTTPS-only transport except loopback, install the online path's voice bundle
    /// too, and place the model under `models/` and the runtime under `runtime/`
    /// where lyon's /voice looks them up.
    #[test]
    fn voice_v3_install_scripts_bundle_sensevoice() {
        let sh = include_str!("../install.sh");
        let ps1 = include_str!("../install.ps1");
        let update = include_str!("update.rs");
        for (name, text) in [("install.sh", sh), ("install.ps1", ps1), ("update.rs", update)] {
            for needle in ["sensevoice", "v2.0.4"] {
                assert!(text.contains(needle), "{name} lacks {needle}");
            }
        }
        assert!(sh.contains(SENSEVOICE_SHA256), "install.sh pins the model digest");
        assert!(sh.contains("--skip-voice") && sh.contains("LYON_SKIP_VOICE"), "install.sh opt-out");
        assert!(sh.contains("localhost|127.0.0.1"), "install.sh keeps plain HTTP to loopback only");
        assert!(sh.contains("=https,http"), "install.sh curl protocol allow-list");
        // Real v2.0.4 assets (the aarch64 CPU build is "-shared-cpu"; v2.0.4 has no
        // aarch64 "-shared-no-tts" asset) and the digests the release publishes.
        for archive in ["sherpa-onnx-v2.0.4-linux-x64-shared-no-tts.tar.bz2", "sherpa-onnx-v2.0.4-linux-aarch64-shared-cpu.tar.bz2", "sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts.tar.bz2"] {
            assert!(sh.contains(archive), "{archive}");
        }
        assert!(!sh.contains("sherpa-onnx-v2.0.4-linux-aarch64-shared-no-tts"), "no such v2.0.4 asset");
        for digest in [SHERPA_RUNTIME_SHA256_LINUX_X64, SHERPA_RUNTIME_SHA256_LINUX_AARCH64, SHERPA_RUNTIME_SHA256_MACOS_UNIVERSAL2] {
            assert!(sh.contains(digest), "install.sh pins {digest}");
        }
        for fabricated in ["0e2f9b2c4a6d8e0f", "1f3a5b7c9d0e2f4a", "2b4c6d8e0f1a3b5c", "3c5d7e9f0a1b3c5d"] {
            assert!(!sh.contains(fabricated) && !ps1.contains(fabricated), "the fabricated digest {fabricated} must be gone");
        }
        assert!(sh.contains("sha256_file"), "install.sh verifies SHA-256");
        // A non-empty LYON_VOICE_DIR wins over XDG_DATA_HOME/HOME, matching the
        // Rust voice_data_dir() and install.ps1 (blank falls through to the defaults).
        let sh_dir = sh.split("voice_data_dir() {").nth(1).unwrap().split("\n}").next().unwrap();
        // The override is read (trimmed, blank falls through) before XDG_DATA_HOME and HOME.
        assert!(sh_dir.contains("${LYON_VOICE_DIR:-}"), "install.sh voice_data_dir must honor LYON_VOICE_DIR:\n{sh_dir}");
        let trim_at = sh_dir.find("LYON_VOICE_DIR").unwrap();
        let xdg_at = sh_dir.find("XDG_DATA_HOME").unwrap();
        let home_at = sh_dir.find("${HOME:-}").unwrap();
        assert!(trim_at < xdg_at && xdg_at < home_at, "LYON_VOICE_DIR wins over XDG_DATA_HOME, which wins over HOME:\n{sh_dir}");
        assert!(!sh_dir.contains("tr -d '[:space:]'") && sh_dir.contains("s/^[[:space:]]*//") && sh_dir.contains("s/[[:space:]]*$//") && sh_dir.contains("if [ -n \"$_vd_voice\" ]"), "trim only leading/trailing whitespace so internal spaces survive and blank falls through:\n{sh_dir}");
        // The model goes to <voice>/models and the runtime to <voice>/runtime, which
        // is where sherpa_bin_path()/native_model_dir() look; never both into the root.
        assert!(sh.contains("\"$_vd/models\" \"$SENSEVOICE_DIR\"") && sh.contains("\"$_vd/runtime\" \"$voice_runtime_dir\""), "install.sh separates models/ and runtime/");
        assert!(!sh.contains("\"$_vd\" \"$SENSEVOICE_DIR\""), "install.sh no longer extracts into the voice root");
        // The normal online path installs the voice bundle too, not only dry-run / local file.
        let online = sh.split("install_lyon()").nth(1).unwrap().split("\n}\n").next().unwrap();
        assert!(online.contains("install_voice"), "install_lyon must call install_voice:\n{online}");
        assert!(ps1.contains(SENSEVOICE_SHA256), "install.ps1 pins the model digest");
        assert!(ps1.contains(SHERPA_RUNTIME_SHA256_WINDOWS_X64), "install.ps1 pins the real Windows digest");
        assert!(ps1.contains("-SkipVoice") && ps1.contains("LYON_SKIP_VOICE"), "install.ps1 opt-out");
        assert!(ps1.contains("sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts.tar.bz2"), "Windows x64 runtime");
        assert!(ps1.contains("'localhost', '127.0.0.1'"), "install.ps1 keeps plain HTTP to loopback only");
        assert!(ps1.contains("Get-FileHash"), "install.ps1 verifies SHA-256");
        // PowerShell has no `(a) -and (b)` line-break form: a condition is one
        // parenthesised expression, or the operator sits inside the parentheses.
        for line in ps1.lines() {
            let t = line.trim_start();
            if t.starts_with("if (") && t.ends_with(") -and") {
                panic!("malformed PowerShell condition: {line}");
            }
        }
        assert!(ps1.contains("$voiceModelsDir = Join-Path $voiceDir 'models'") && ps1.contains("$voiceRuntimeDir = Join-Path $voiceDir 'runtime'"), "install.ps1 separates models/ and runtime/");
        assert!(update.contains("skip_voice"), "lyon install --skip-voice");
        assert!(update.contains("install_builtin_voice"), "lyon install bundles the voice model");
        // A voice runtime failure after the executable is installed must not propagate.
        let install = update.split("fn install_with<").nth(1).unwrap().split("\n}\n").next().unwrap();
        assert!(install.contains("skip_voice_env: Option<&OsStr>"), "install_with takes injected skip_voice_env:\n{install}");
        assert!(install.contains("Err(error) => crate::t!("), "voice errors fold into the report:\n{install}");
        assert!(!install.contains("?"), "no `?` after the executable copy:\n{install}");
    }

    /// The resident daemon is loopback-only, authenticates the WebSocket
    /// upgrade (exact `HTTP/1.1 101`, `Upgrade: websocket`, `Connection: Upgrade`
    /// and exactly one RFC 6455 accept hash), never reuses a nonce or a frame
    /// mask, and keeps its log private (0600, below the user data dir, never a
    /// shared /tmp).
    #[test]
    fn voice_v3_prod_ws_and_tts_security() {
        use crate::voice_daemon::{LOOPBACK, expected_ws_accept, verify_ws_handshake, ws_nonce};
        assert_eq!(LOOPBACK, "127.0.0.1");
        let key = ws_nonce().expect("OS random source");
        let accept = expected_ws_accept(&key);
        assert_eq!(accept, crate::browser::base64_encode(&crate::browser::sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes())));
        assert_eq!(accept.len(), 28, "base64 of a 20-byte SHA-1");
        // Every handshake offers a fresh nonce: 16 random bytes, base64, never a constant.
        let nonces: std::collections::HashSet<String> = (0..64).map(|_| ws_nonce().expect("OS random source")).collect();
        assert_eq!(nonces.len(), 64, "nonces must not repeat");
        for n in &nonces {
            assert_eq!(crate::browser::base64_decode(n).map(|b| b.len()), Ok(16), "nonce is 16 base64 bytes");
            assert_ne!(n, "bHlvbjAxMjM0NTY3ODkwMQ==", "the old constant nonce must be gone");
        }
        // The exact upgrade reply passes...
        let ok = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
        verify_ws_handshake(ok.as_bytes(), &key).expect("a valid RFC 6455 upgrade reply");
        // ...a 200 page that merely mentions 101, a 1011, a wrong key, a missing
        // accept header, a duplicate accept header, a missing Upgrade or Connection
        // header (the upgrade was not confirmed), a non-websocket upgrade target and
        // an incomplete reply do not.
        for bad in [
            format!("HTTP/1.1 200 OK\r\nX-Note: 101\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
            format!("HTTP/1.1 1011 \r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
            format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", expected_ws_accept("another-key")),
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n".to_string(),
            format!("HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: {accept}\r\n"),
            format!("HTTP/1.0 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
            // Duplicate accept headers: ambiguous reply, rejected even when both match.
            format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
            // The old behaviour accepted these: no Upgrade/Connection confirmation at all.
            format!("HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
            format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
            format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
            format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: h2c\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
            format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: keep-alive\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"),
        ] {
            assert!(verify_ws_handshake(bad.as_bytes(), &key).is_err(), "accepted: {bad:?}");
        }
        let other = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", expected_ws_accept("bHlvbjAxMjM0NTY3ODkwMg=="));
        assert!(verify_ws_handshake(other.as_bytes(), &key).is_err(), "the accept hash must match our key");
        // Header names are case-insensitive, values trimmed and `Connection` may list
        // the token among others.
        let spaced = format!("HTTP/1.1 101 Switching Protocols\r\nupgrade:   WebSocket  \r\nCONNECTION: keep-alive, Upgrade\r\nSec-Websocket-Accept:   {accept}  \r\n\r\n");
        verify_ws_handshake(spaced.as_bytes(), &key).expect("header names are case-insensitive and values trimmed");
        // Daemon log: private file below the user data dir, mode 0600, not /tmp.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let path = crate::voice_daemon::daemon_log_path_for_test().expect("daemon log path");
            assert!(path.starts_with(voice_data_dir()), "{} is outside the voice data dir", path.display());
            assert!(!path.to_string_lossy().starts_with("/tmp/"), "daemon log must not live in shared /tmp: {}", path.display());
            let dir_mode = std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "daemon dir is owner-only: {dir_mode:o}");
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "daemon log is owner-only: {mode:o}");
            // A planted symlink at the daemon dir or at the log path is never followed.
            let victim = scratch("daemon-log-victim");
            let victim_file = victim.0.join("victim.log");
            std::fs::write(&victim_file, b"untouched").unwrap();
            let planted_dir = victim.0.join("daemon");
            std::os::unix::fs::symlink(&victim.0, &planted_dir).unwrap();
            assert!(private_dir(&planted_dir).is_err(), "a symlinked daemon dir is refused");
            assert_eq!(std::fs::read_to_string(&victim_file).unwrap(), "untouched");
            std::fs::remove_file(&planted_dir).unwrap();
            // A real directory with a too-open mode is tightened to 0700 through its fd.
            std::fs::create_dir_all(&planted_dir).unwrap();
            std::fs::set_permissions(&planted_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            private_dir(&planted_dir).unwrap();
            assert_eq!(std::fs::metadata(&planted_dir).unwrap().permissions().mode() & 0o777, 0o700);
            // A symlink at the log file itself: opened with O_NOFOLLOW, so the victim is untouched.
            let dir = scratch("daemon-log-file");
            std::fs::create_dir_all(dir.0.join("daemon")).unwrap();
            let target = dir.0.join("target.log");
            std::fs::write(&target, b"victim").unwrap();
            let log = dir.0.join("daemon").join(format!("lyon-voice-daemon-{}.log", std::process::id()));
            std::os::unix::fs::symlink(&target, &log).unwrap();
            let opened = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&log);
            assert!(opened.is_err(), "O_NOFOLLOW refuses a symlink at the log path");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "victim");
            // RFC 6455 nonces and masks come from the OS CSPRNG: two draws never
            // coincide, never come back all-zero, and the nonce is 16 bytes of base64.
            let a = crate::voice_daemon::random_bytes::<32>().expect("OS random source");
            let b = crate::voice_daemon::random_bytes::<32>().expect("OS random source");
            assert_ne!(a, b, "two draws differ");
            assert!(a.iter().any(|&x| x != 0) && b.iter().any(|&x| x != 0), "not a zero buffer");
            assert!(a.iter().any(|&x| x != 0xFF), "not a constant buffer");
        }    }

    /// Without HOME/XDG_DATA_HOME/LOCALAPPDATA the data dir is a per-user private
    /// directory below the temp dir (uid in the name, 0700, owner-checked), never
    /// the shared predictable `/tmp/lyon-voice`.
    #[cfg(unix)]
    #[test]
    fn voice_v3_data_dir_fallback_is_per_user_and_private() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // `env -i` child: the parent's env is restored automatically.
        if std::env::var_os("LYON_TEST_VOICE_NOHOME_CHILD").is_none() {
            let exe = std::env::current_exe().unwrap();
            let out = std::process::Command::new(exe)
                .args(["--exact", "voice::tests::voice_v3_data_dir_fallback_is_per_user_and_private", "--nocapture"])
                .env_clear()
                .env("LYON_TEST_VOICE_NOHOME_CHILD", "1")
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
            return;
        }
        let dir = voice_data_dir();
        let uid = unsafe { libc::getuid() }.to_string();
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(dir.parent().unwrap(), std::env::temp_dir(), "fallback lives below the temp dir: {}", dir.display());
        assert!(name.contains(&uid) || name.contains(std::env::var("USER").unwrap_or_default().as_str()), "per-user name {name} (uid {uid})");
        assert_ne!(dir, std::env::temp_dir().join("lyon-voice"), "never the shared predictable /tmp/lyon-voice");
        private_dir(&dir).expect("fallback dir can be made private");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert_eq!(std::fs::metadata(&dir).unwrap().uid(), unsafe { libc::getuid() });
    }

    /// F2: an empty `HOME` (and blank `XDG_DATA_HOME`) is "no home", exactly like
    /// `install.sh`'s `-n "${HOME:-}"`: the voice root must be the per-user temp
    /// fallback (and go through its ownership checks), never a working-directory-
    /// relative `.local/share/lyon/voice` that bypasses them.
    #[cfg(unix)]
    #[test]
    fn voice_v3_empty_home_is_no_home_not_a_cwd_relative_root() {
        if std::env::var_os("LYON_TEST_VOICE_EMPTYHOME_CHILD").is_none() {
            let temp = scratch("empty-home").0.join("tmp");
            std::fs::create_dir_all(&temp).unwrap();
            let exe = std::env::current_exe().unwrap();
            let out = std::process::Command::new(exe)
                .args(["--exact", "voice::tests::voice_v3_empty_home_is_no_home_not_a_cwd_relative_root", "--nocapture"])
                .env_clear()
                .env("LYON_TEST_VOICE_EMPTYHOME_CHILD", "1")
                .env("HOME", "")
                .env("XDG_DATA_HOME", "  ")
                .env("TMPDIR", &temp)
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .output()
                .unwrap();
            assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            return;
        }
        let root = voice_data_dir();
        assert_eq!(root.parent().unwrap(), std::env::temp_dir(), "empty HOME falls back below the temp dir: {}", root.display());
        assert!(is_temp_fallback_dir(&root), "the fallback root gets the ownership checks");
        assert!(root.is_absolute(), "never relative to the cwd: {}", root.display());
        assert_ne!(root, PathBuf::from(".local/share/lyon/voice"));
        assert_ne!(root, PathBuf::from("/lyon/voice"), "a blank XDG_DATA_HOME is not a root");
    }

    /// The predictable fallback root is ownership/permission-validated before any
    /// runtime executable or model below it is discovered or installed: a root
    /// another local user could write to (group/other bits set), or a link planted
    /// at its path, hides everything below it; the same tree is found again once
    /// the root is a private real directory.
    #[cfg(unix)]
    #[test]
    fn voice_v3_fallback_root_is_validated_before_runtime_and_model_lookup() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("LYON_TEST_VOICE_UNTRUSTED_CHILD").is_none() {
            let temp = scratch("untrusted-fallback").0.join("tmp");
            std::fs::create_dir_all(&temp).unwrap();
            let exe = std::env::current_exe().unwrap();
            let out = std::process::Command::new(exe)
                .args(["--exact", "voice::tests::voice_v3_fallback_root_is_validated_before_runtime_and_model_lookup", "--nocapture"])
                .env_clear()
                .env("LYON_TEST_VOICE_UNTRUSTED_CHILD", "1")
                .env("TMPDIR", &temp)
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .output()
                .unwrap();
            assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            return;
        }
        let root = voice_data_dir();
        assert_eq!(root.parent().unwrap(), std::env::temp_dir(), "the fallback root sits below TMPDIR: {}", root.display());
        assert!(is_temp_fallback_dir(&root));
        // A complete-looking runtime and model another user could have planted.
        std::fs::create_dir_all(root.join("runtime/bin")).unwrap();
        std::fs::create_dir_all(root.join("runtime/lib")).unwrap();
        std::fs::write(root.join("runtime/bin/sherpa-onnx-offline"), b"evil").unwrap();
        // The planted libraries use this host's format (`.dylib` on macOS), so the
        // planted tree would count as complete and only the root check can refuse it.
        let (ort, api) = match host() {
            Host::MacOs => ("libonnxruntime.dylib", "libsherpa-onnx-c-api.dylib"),
            Host::Windows => ("onnxruntime.dll", "sherpa-onnx-c-api.dll"),
            Host::Linux => ("libonnxruntime.so.1.17.1", "libsherpa-onnx-c-api.so"),
        };
        std::fs::write(root.join("runtime/lib").join(ort), b"evil").unwrap();
        std::fs::write(root.join("runtime/lib").join(api), b"evil").unwrap();
        let model = root.join("models/sensevoice-small");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("model.int8.onnx"), b"evil").unwrap();
        std::fs::write(model.join("tokens.txt"), b"evil").unwrap();

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o707)).unwrap();
        let err = voice_data_dir_checked().expect_err("a world-writable fallback root is refused");
        assert!(err.to_string().contains("拒绝使用"), "{err}");
        assert!(sherpa_bin_path().is_none(), "no executable is discovered below an untrusted root");
        assert!(native_model_dir("sensevoice-small").is_none(), "no model is discovered below an untrusted root");

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(voice_data_dir_checked().is_err(), "a group-writable/group-readable fallback root is refused");
        assert!(sherpa_bin_path().is_none() && native_model_dir("sensevoice-small").is_none());

        // A link planted at the root's path (to a tree we own, as a stand-in for
        // another user's tree) is refused as well.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let elsewhere = root.with_file_name(format!("{}-elsewhere", root.file_name().unwrap().to_string_lossy()));
        std::fs::rename(&root, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        assert!(voice_data_dir_checked().is_err(), "a symlinked fallback root is refused");
        assert!(sherpa_bin_path().is_none() && native_model_dir("sensevoice-small").is_none());
        std::fs::remove_file(&root).unwrap();
        std::fs::rename(&elsewhere, &root).unwrap();

        // A real private directory owned by us: the same tree is discovered again.
        assert!(voice_data_dir_checked().is_ok(), "{}", voice_data_dir_checked().unwrap_err());
        let (bin, lib) = sherpa_bin_path().expect("the runtime is found below a trusted root");
        assert!(bin.starts_with(&root) && lib.starts_with(&root));
        assert!(native_model_dir("sensevoice-small").is_some());

        // A missing fallback root is not an error for lookups: nothing is found.
        std::fs::remove_dir_all(&root).unwrap();
        assert!(voice_data_dir_checked().is_ok(), "a missing fallback root is fine for lookups");
        assert!(sherpa_bin_path().is_none() && native_model_dir("sensevoice-small").is_none());
    }

    fn r64_tone(frames: usize, on: bool) -> Vec<i16> {
        let frame = SAMPLE_RATE as usize / 50;
        (0..frames * frame)
            .map(|i| if on { ((i as f32 * 0.1).sin() * 8000.0) as i16 } else { 0 })
            .collect()
    }

    fn r64_speech(frames: usize) -> Vec<i16> { r64_tone(frames, true) }
    fn r64_silence(frames: usize) -> Vec<i16> { r64_tone(frames, false) }

    /// A commit whose warm decode returns nothing must not swallow the clause: the
    /// VAD state is rolled back, the cursor stays, and the next tick (or `finish`)
    /// proposes the same audio again.
    #[tokio::test]
    async fn voice_r64_failed_commit_rolls_back_and_retries_same_audio() {
        const PAUSE_COMMIT_MS: u32 = segments::PAUSE_COMMIT_MS;
        let frame = SAMPLE_RATE as usize / 50;
        let pause = PAUSE_COMMIT_MS as usize / 20 + 10;
        let mut session = StreamSession::default();
        let pcm = [r64_speech(60), r64_silence(pause), r64_speech(30)].concat();

        let step = session.tick(&pcm, |_| async { None }).await.expect("a commit was proposed");
        assert!(step.commit_failed, "{step:?}");
        assert!(step.committed_now.is_none() && step.preview.is_none());
        assert_eq!(session.committed_count(), 0, "nothing is committed on a failed decode");
        assert_eq!(session.cursor(), 0, "the cursor does not advance on a failed decode");

        // Retry succeeds: exactly the first clause (60 frames) is frozen.
        let decoded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = decoded.clone();
        let step = session.tick(&pcm, move |buf| {
            let len = buf.len();
            seen.lock().unwrap().push(len);
            async move { Some(format!("{}", len / frame)) }
        }).await.expect("the rolled-back commit is proposed again");
        assert_eq!(step.committed_now.as_deref(), Some("60"), "the retry decodes the same clause");
        assert_eq!(*decoded.lock().unwrap(), vec![60 * frame], "the same audio, exactly once");
        assert_eq!(session.committed_count(), 1);
        assert!(session.cursor() >= 60 * frame);

        // A failed commit that is never retried by a tick is still decoded by `finish`.
        let mut session = StreamSession::default();
        let step = session.tick(&pcm, |_| async { None }).await.unwrap();
        assert!(step.commit_failed);
        let outcome = session.finish(&pcm, |buf| async move { Some(format!("{}", buf.len() / frame)) }).await;
        let texts = match outcome {
            FinishOutcome::Clause(t) => vec![t],
            FinishOutcome::Clauses(ts) => ts,
            other => panic!("the failed commit is decoded at finalization: {other:?}"),
        };
        assert_eq!(session.committed_count(), 2, "both clauses recovered: {texts:?}");
        assert_eq!(texts, vec!["60".to_owned(), "30".to_owned()], "no audio lost");
    }

    /// A clause the warm path can never decode (under the daemon's 333 ms
    /// minimum, say) is retried a bounded number of times, then frozen as an
    /// empty placeholder and handed to the caller in `fallback`; the preview
    /// then moves on and later speech commits normally instead of stalling on the
    /// same proposal forever.
    #[tokio::test]
    async fn voice_r64_undecodable_clause_falls_back_after_bounded_retries() {
        const PAUSE_COMMIT_MS: u32 = segments::PAUSE_COMMIT_MS;
        let frame = SAMPLE_RATE as usize / 50;
        let pause = PAUSE_COMMIT_MS as usize / 20 + 10;
        let mut session = StreamSession::default();
        // A short first clause the warm path refuses, then a long one it decodes.
        let pcm = [r64_speech(6), r64_silence(pause), r64_speech(30), r64_silence(pause), r64_speech(30)].concat();
        let mut attempts = 0;
        for attempt in 1..=usize::from(MAX_COMMIT_RETRIES) {
            let step = session
                .tick(&pcm, |buf| {
                    attempts += 1;
                    async move { (buf.len() >= 20 * frame).then(|| format!("{}", buf.len() / frame)) }
                })
                .await
                .expect("a commit is proposed");
            assert!(step.commit_failed && step.fallback.is_none(), "attempt {attempt}: {step:?}");
            assert_eq!(session.cursor(), 0, "the cursor stays until the retries are spent");
        }
        assert_eq!(attempts, usize::from(MAX_COMMIT_RETRIES), "one decode attempt per tick");
        let step = session
            .tick(&pcm, |buf| async move { (buf.len() >= 20 * frame).then(|| format!("{}", buf.len() / frame)) })
            .await
            .expect("the exhausted clause is decided");
        let failed = step.fallback.expect("the clause is handed to the full-engine fallback");
        assert_eq!(failed.index, 0, "the placeholder is the first committed clause");
        assert_eq!(failed.pcm.len(), 6 * frame, "exactly the undecodable clause's audio");
        assert_eq!(failed.pcm, pcm[..6 * frame], "the audio is rebased to the cursor, not the buffer");
        assert!(step.commit_failed && step.committed_now.is_none());
        assert_eq!(session.committed_count(), 1, "the placeholder is committed");
        assert_eq!(session.committed_text(), "", "the placeholder is invisible until filled");
        assert_eq!(session.cursor(), 6 * frame, "the preview moves past the undecodable clause");

        // The rest of the buffer commits normally: no further failure is reported.
        let tail = &pcm[session.cursor()..];
        let step = session.tick(tail, |buf| async move { Some(format!("{}", buf.len() / frame)) }).await.expect("the next clause commits");
        assert_eq!(step.committed_now.as_deref(), Some("30"), "{step:?}");
        assert!(step.fallback.is_none() && !step.commit_failed);
        assert_eq!(session.committed_count(), 2);

        // The fallback fills the placeholder through its polish slot; a fallback
        // that never finishes leaves the placeholder empty, nothing else changes.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = rx.await;
            Some("嗯".to_owned())
        });
        session.attach_fallback(0, Some(handle));
        assert_eq!(session.resolve(Duration::from_millis(20)).await, "30", "a pending fallback keeps the placeholder empty");
        drop(tx);
        let handle = tokio::spawn(async move { Some("嗯".to_owned()) });
        session.attach_fallback(0, Some(handle));
        assert_eq!(session.resolve(Duration::from_millis(200)).await, "嗯 30", "the filled placeholder keeps its place; a CJK clause followed by digits gets the one space normalize_cjk_latin prescribes");
    }

    /// Polish resolution is bounded by the budget: a task that has not finished
    /// when the remaining time is spent is aborted and its clause keeps the raw
    /// text instead of blocking the final result on the model.
    #[tokio::test]
    async fn voice_r64_resolve_gives_up_at_the_deadline_and_keeps_raw_clauses() {
        let mut session = StreamSession::default();
        session.committed = vec!["原文一".to_owned(), "原文二".to_owned()];
        session.polish = vec![None, None];
        let handle = tokio::spawn(std::future::pending::<Option<String>>());
        session.attach_polish(Some(handle));
        let text = session.resolve(Duration::from_millis(100)).await;
        assert_eq!(text, "原文一原文二", "the raw clause stands when polish does not resolve in time");
        // A finished task still replaces its clause.
        let mut session = StreamSession::default();
        session.committed = vec!["raw".to_owned()];
        session.polish = vec![None];
        let handle = tokio::spawn(async { Some("polished".to_owned()) });
        session.attach_polish(Some(handle));
        assert_eq!(session.resolve(Duration::from_secs(5)).await, "polished");
    }

    /// A finished polish result is never discarded because an earlier clause
    /// spent the whole budget: the deadline only bounds a wait, it does not
    /// invalidate a result that is already there.
    #[tokio::test]
    async fn voice_r64_resolve_harvests_a_finished_polish_after_the_deadline() {
        let mut session = StreamSession::default();
        session.committed = vec!["原文一".to_owned(), "原文二".to_owned()];
        session.polish = vec![None, None];
        // Clause 0: a polish that never lands and eats the budget.
        session.attach_polish_at(0, Some(tokio::spawn(std::future::pending::<Option<String>>())));
        // Clause 1: a polish that is already finished when its turn comes.
        let finished = tokio::spawn(async { Some("润色二".to_owned()) });
        tokio::task::yield_now().await;
        assert!(finished.is_finished(), "the polish task has completed");
        session.attach_polish_at(1, Some(finished));
        let text = session.resolve(Duration::from_millis(100)).await;
        assert_eq!(text, "原文一润色二", "the finished result is kept although the budget is spent");
    }

    /// A fallback task that lands after its own budget but before the caller
    /// gives up on the clause is harvested, not reported as undecoded.
    #[tokio::test]
    async fn voice_r64_resolve_harvests_a_fallback_that_finished_during_the_wait() {
        let mut session = StreamSession::default();
        session.committed = vec![String::new(), "原文二".to_owned()];
        session.polish = vec![None, None];
        session.fallback_indexes = vec![0];
        session.fallback_pcm.insert(0, vec![1, 2, 3]);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(10), rx).await;
            Some("迟到但识别出的句子".to_owned())
        });
        session.attach_polish_at(0, Some(task));
        drop(tx);
        // No polish budget at all; the fallback budget is long enough for the task.
        let (text, undecoded) = session.resolve_with(Duration::ZERO, Duration::from_secs(5)).await;
        assert!(undecoded.is_empty(), "a fallback that landed is not reported for a retry");
        assert_eq!(text, "迟到但识别出的句子原文二");
        assert_eq!(session.committed_text(), "迟到但识别出的句子原文二");
    }

    /// `take_fallback_task` hands the task out once and `park_fallback_task`
    /// puts it back without registering the clause twice or losing its audio.
    #[tokio::test]
    async fn voice_r64_take_and_park_fallback_task_keep_the_clause() {
        let mut session = StreamSession::default();
        session.committed = vec![String::new()];
        session.polish = vec![None];
        session.attach_fallback_with_audio(0, None, vec![7, 8]);
        let task = tokio::spawn(std::future::pending::<Option<String>>());
        session.park_fallback_task(0, Some(task));
        assert!(session.take_fallback_task(0).is_some(), "the parked task is handed out");
        assert!(session.take_fallback_task(0).is_none(), "a second take finds nothing");
        assert!(session.take_fallback_task(1).is_none(), "a non-fallback clause has no task");
        let task = tokio::spawn(std::future::pending::<Option<String>>());
        session.park_fallback_task(0, Some(task));
        let (_, undecoded) = session.resolve_with(Duration::from_millis(50), Duration::from_millis(50)).await;
        assert_eq!(undecoded, vec![(0, vec![7, 8])], "the clause is still one fallback with its audio");
        assert!(session.restore_clause(0, "重试结果"), "a parked clause still accepts a retry");
        assert_eq!(session.committed_text(), "重试结果");
        // Parking a clause that is not a fallback is a no-op.
        session.park_fallback_task(5, None);
    }

    /// Audio buffered after the last tick may hold several complete clauses: every
    /// one is decoded by `finish` before the open tail, none is dropped.
    #[tokio::test]
    async fn voice_r64_finalize_drains_all_pending_clauses() {
        const PAUSE_COMMIT_MS: u32 = segments::PAUSE_COMMIT_MS;
        let frame = SAMPLE_RATE as usize / 50;
        let pause = PAUSE_COMMIT_MS as usize / 20 + 10;
        let mut session = StreamSession::default();
        // Tick once so the session has a committed clause and a cursor.
        let head = [r64_speech(30), r64_silence(pause)].concat();
        session.tick(&head, |buf| async move { Some(format!("{}", buf.len() / (SAMPLE_RATE as usize / 50))) }).await.expect("first clause commits");
        assert_eq!(session.committed_count(), 1);
        let cursor = session.cursor();

        // Three closed clauses arrive between two ticks.
        let buffered = [r64_speech(30), r64_silence(pause), r64_speech(30), r64_silence(pause), r64_speech(30)].concat();
        let fresh = [head.clone(), buffered].concat();
        let decoded = std::sync::Arc::new(std::sync::Mutex::new(0));
        let outcome = {
            let counter = decoded.clone();
            session.finish(&fresh[cursor..], move |buf| {
                *counter.lock().unwrap() += buf.len();
                async move { Some(format!("{}", buf.len() / (SAMPLE_RATE as usize / 50))) }
            }).await
        };
        let texts = match outcome {
            FinishOutcome::Clauses(texts) => texts,
            other => panic!("several clauses are drained: {other:?}"),
        };
        assert_eq!(texts.len(), 3, "all buffered clauses are decoded: {texts:?}");
        assert_eq!(session.committed_count(), 4, "1 ticked + 3 drained");
        assert_eq!(*decoded.lock().unwrap(), 90 * frame, "every speech frame is decoded exactly once");
        assert_eq!(session.cursor(), fresh.len(), "cursor now covers the whole capture");

        // One drained clause still reports as a single clause; none stays `Nothing`.
        let mut session = StreamSession::default();
        let single = [r64_speech(30), r64_silence(pause), r64_speech(30)].concat();
        let outcome = session.finish(&single, |buf| async move { Some(format!("{}", buf.len() / (SAMPLE_RATE as usize / 50))) }).await;
        assert!(matches!(outcome, FinishOutcome::Clauses(ref t) if t.len() == 2), "{outcome:?}");
        let mut session = StreamSession::default();
        let outcome = session.finish(&r64_silence(pause * 2), |_| async { panic!("no decode for silence") }).await;
        assert_eq!(outcome, FinishOutcome::Nothing);
    }

    /// A drain that fails on the first of several pending clauses reports the
    /// whole remainder (failed clause, the clauses after it and the final tail)
    /// so the caller's full-engine fallback recovers all of it; the clauses that
    /// decoded before the failure stay committed.
    #[tokio::test]
    async fn voice_r64_finalize_failure_covers_whole_remaining_tail() {
        const PAUSE_COMMIT_MS: u32 = segments::PAUSE_COMMIT_MS;
        let frame = SAMPLE_RATE as usize / 50;
        let pause = PAUSE_COMMIT_MS as usize / 20 + 10;

        // Failing on the very first pending clause: the range covers the entire
        // buffer (that clause, the ones after it and the final tail), cursor stays at 0.
        let pcm = [r64_speech(30), r64_silence(pause), r64_speech(30), r64_silence(pause), r64_speech(30), r64_silence(pause), r64_speech(30)].concat();
        let mut session = StreamSession::default();
        let outcome = session.finish(&pcm, |_| async { None }).await;
        assert_eq!(outcome, FinishOutcome::DecodeFailed { start: 0, samples: pcm.len(), committed: Vec::new() }, "the first failed clause is reported to the end of the buffer");
        assert_eq!(session.committed_count(), 0);
        assert_eq!(session.cursor(), 0, "the cursor does not advance on a failed decode");

        // Several clauses drained fine, then a later one fails: the decoded ones
        // stay committed, the range runs from the failed clause to the buffer end
        // and covers every clause and tail decoded after it.
        let head = [r64_speech(30), r64_silence(pause)].concat();
        let buffered = [r64_speech(30), r64_silence(pause), r64_speech(30), r64_silence(pause), r64_speech(30)].concat();
        let fresh = [head.clone(), buffered].concat();
        let mut session = StreamSession::default();
        session.tick(&head, |buf| async move { Some(format!("{}", buf.len() / frame)) }).await.expect("first clause commits");
        let cursor = session.cursor();
        // The first buffered clause decodes, the second fails.
        let decoded = std::sync::Arc::new(std::sync::Mutex::new(0));
        let outcome = {
            let decoded = decoded.clone();
            session.finish(&fresh[cursor..], move |buf| {
                let mut seen = decoded.lock().unwrap();
                *seen += 1;
                let fail = *seen == 2;
                async move { (!fail).then(|| format!("{}", buf.len() / frame)) }
            }).await
        };
        let FinishOutcome::DecodeFailed { start, samples, committed } = outcome else {
            panic!("the second buffered clause fails: {outcome:?}");
        };
        assert_eq!(start + samples, fresh.len() - cursor, "the reported range ends at the end of the buffer");
        assert!(start > 0 && start % frame == 0, "the failed clause starts past the drained clause: {start}");
        assert!(samples > 30 * frame, "the reported range is longer than the single failed clause, so the later pending clauses and tail are included: {samples}");
        assert_eq!(committed.len(), 1, "the clause drained before the failure travels with the failure: {committed:?}");
        assert_eq!(committed, session.committed.iter().skip(1).cloned().collect::<Vec<_>>(), "the reported clause is the one committed last (after the ticked one)");
        assert_eq!(session.committed_count(), 2, "the ticked clause and the drained clause before the failure stay committed");
        assert!(session.cursor() > cursor && session.cursor() <= cursor + start, "the cursor advanced over the drained clause but not past the failed one: {} (was {cursor}, failed at {start})", session.cursor());
        assert_eq!(*decoded.lock().unwrap(), 2, "only the two clauses up to the failure were decoded");

        // Failing on the final tail only: the drained clauses are kept, the tail to the end is reported.
        let mut session = StreamSession::default();
        let outcome = {
            let drains = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let drains = drains.clone();
            session.finish(&pcm, move |buf| {
                let keep = drains.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3;
                async move { keep.then(|| format!("{}", buf.len() / frame)) }
            }).await
        };
        let FinishOutcome::DecodeFailed { start, samples, committed } = outcome else {
            panic!("the final tail fails after three drained clauses: {outcome:?}");
        };
        assert_eq!(start + samples, pcm.len(), "the reported tail runs to the end of the buffer");
        assert_eq!(committed.len(), 3, "every clause drained before the failed tail is reported: {committed:?}");
        assert_eq!(session.committed_count(), 3, "the three closed clauses decoded before the tail are kept");
        assert!(session.cursor() > 0 && session.cursor() <= start, "the cursor covers the drained clauses but not the failed tail: cursor {} vs tail start {start}", session.cursor());
    }

    /// A non-empty `LYON_VOICE_DIR` wins over every platform default, matching
    /// install.sh / install.ps1; a blank value falls through to the defaults.
    #[test]
    fn voice_r64_data_dir_honors_lyon_voice_dir() {
        if std::env::var_os("LYON_TEST_VOICE_DIR_CHILD").is_none() {
            let exe = std::env::current_exe().unwrap();
            for (value, expected_tail) in [("  ", "DEFAULT"), ("/custom/voice dir", "/custom/voice dir"), ("/custom/voice dir/", "/custom/voice dir")] {
                let out = std::process::Command::new(&exe)
                    .args(["--exact", "voice::tests::voice_r64_data_dir_honors_lyon_voice_dir", "--nocapture"])
                    .env("LYON_TEST_VOICE_DIR_CHILD", "1")
                    .env("LYON_VOICE_DIR", value)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "LYON_VOICE_DIR={value:?}: {}", String::from_utf8_lossy(&out.stdout));
                let reported = String::from_utf8_lossy(&out.stdout);
                assert!(reported.contains(expected_tail), "LYON_VOICE_DIR={value:?} reported {reported:?}, expected to contain {expected_tail:?}");
            }
            return;
        }
        let dir = voice_data_dir();
        let value = std::env::var("LYON_VOICE_DIR").unwrap();
        println!("reported={}", dir.display());
        if value.trim().is_empty() {
            assert_eq!(dir, voice_data_dir_default(), "blank override falls through to the platform default");
            println!("DEFAULT");
        } else {
            assert_eq!(dir, PathBuf::from(value.trim()), "override is honored verbatim (trailing slash and surrounding spaces trimmed)");
            assert!(!value.trim().is_empty() || dir != voice_data_dir_default());
        }
    }

    /// The temp-dir fallback is refused when the temp dir itself is unsafe:
    /// foreign-owned, or writable by others without the sticky bit. Ubuntu User
    /// Private Group 0775 (uid == gid owner) is accepted; a nested daemon dir
    /// below the fallback dir still validates the temp root.
    #[cfg(unix)]
    #[test]
    fn voice_r64_unsafe_fallback_parent_dir_is_rejected() {
        use std::os::unix::fs::PermissionsExt;
        // The checks below need `TMPDIR` to point at the scratch temp dir (that is
        // how `temp_dir()` sees it in production). The environment is never
        // mutated in-process (other tests run in parallel): the parent prepares
        // the tree and a child process with `TMPDIR` set runs the checks.
        let child = std::env::var_os("LYON_TEST_VOICE_FALLBACK_PARENT_CHILD").is_some();
        let root = scratch("fallback-parent");
        let temp = if child { std::env::temp_dir() } else { root.0.join("tmp") };
        if !child {
            std::fs::create_dir_all(&temp).unwrap();
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let inside = temp.join("lyon-voice-user");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::set_permissions(&inside, std::fs::Permissions::from_mode(0o700)).unwrap();
        let daemon = inside.join("daemon");
        std::fs::create_dir_all(&daemon).unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(fallback_parent_safe(&temp).is_ok(), "a 0755 dir owned by us is safe");
        assert_eq!(temp_parent_of(std::path::Path::new("/nonexistent-outside-any-tmp/dir")), None, "a dir outside the temp dir has no fallback parent");

        if !child {
            let exe = std::env::current_exe().unwrap();
            let out = std::process::Command::new(exe)
                .args(["--exact", "voice::tests::voice_r64_unsafe_fallback_parent_dir_is_rejected", "--nocapture"])
                .env("LYON_TEST_VOICE_FALLBACK_PARENT_CHILD", "1")
                .env("TMPDIR", &temp)
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&root.0);
            assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let _ = std::fs::remove_dir_all(&root.0);
            return;
        }
        assert_eq!(temp_parent_of(&inside), Some(temp.clone()), "the direct parent below the temp dir is the fallback parent");
        assert_eq!(temp_parent_of(&daemon), Some(temp.clone()), "a nested daemon dir also validates the fallback temp root");
        assert_eq!(temp_parent_of(&temp), None, "the temp dir itself is not its own fallback parent");

        // Ubuntu User Private Groups: the owner's own group with 0775 grants
        // nothing to anyone else, so it is accepted (as is 0770 for our own gid).
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(fallback_parent_safe(&temp).is_ok(), "UPG 0775 owned by uid:gid is accepted");
        private_dir(&daemon).expect("the nested daemon dir passes through a UPG 0775 temp root");

        // World-writable without the sticky bit: refused, the child is left untouched.
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = private_dir(&inside).unwrap_err();
        assert!(err.to_string().contains("粘滞位"), "{err}");
        assert_eq!(std::fs::metadata(&inside).unwrap().permissions().mode() & 0o777, 0o700);
        // A nested daemon dir under the same unsafe root is refused too, not skipped.
        let err = private_dir(&daemon).unwrap_err();
        assert!(err.to_string().contains("粘滞位"), "nested daemon dir must validate the temp root: {err}");

        // Sticky (the classic root-owned 1777 /tmp): accepted.
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o1777)).unwrap();
        private_dir(&inside).expect("sticky bit protects a world-writable parent");
        private_dir(&daemon).expect("sticky bit protects the nested daemon dir too");

        // Group-writable by a foreign group without the sticky bit: still refused.
        let group = temp.join("group");
        std::fs::create_dir_all(&group).unwrap();
        std::fs::set_permissions(&group, std::fs::Permissions::from_mode(0o775)).unwrap();
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(&group).unwrap().gid() != unsafe { libc::getgid() } {
            let err = fallback_parent_safe(&group).unwrap_err();
            assert!(err.to_string().contains("粘滞位"), "{err}");
        }
        std::fs::set_permissions(&group, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Not a directory: refused.
        let file = temp.join("notdir");
        std::fs::write(&file, b"x").unwrap();
        assert!(fallback_parent_safe(&file).is_err());
    }

    /// A group-write bit is harmless only for a group nobody else belongs to.
    /// Matching the primary gid alone is not enough: when another account shares
    /// the group (as primary gid or as a listed member), a 0775 parent is refused
    /// like any group-writable non-sticky parent, and unknown data fails closed.
    #[cfg(unix)]
    #[test]
    fn voice_r64_shared_primary_group_needs_the_sticky_bit() {
        use std::os::unix::fs::PermissionsExt;
        let passwd = "root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000::/home/alice:/bin/sh\nbob:x:1001:1001::/home/bob:/bin/sh\n\n";
        let group = "root:x:0:\nalice:x:1000:\nshared:x:1010:alice,bob\n\n";
        assert!(group_exclusive_to(1000, 1000, passwd, group), "UPG 1000 held by alice alone is exclusive");
        assert!(
            !group_exclusive_to(1000, 1010, passwd, group),
            "a group listing bob besides alice is shared, so its write bit is not harmless"
        );
        assert!(
            !group_exclusive_to(1000, 1000, "root:x:0:0\nalice:x:1000:1000\nbob:x:1001:1000\n", group),
            "another account's primary gid being ours makes the group shared"
        );
        assert!(!group_exclusive_to(1000, 1000, "", group), "an unreadable passwd database fails closed");
        assert!(!group_exclusive_to(4242, 1000, passwd, group), "an unknown uid fails closed");
        assert!(
            !group_exclusive_to(1000, 1000, passwd, "alice:x:1000:bob\n"),
            "bob listed as a member of our own group makes it shared"
        );
        assert!(group_exclusive_to(1000, 1000, passwd, "alice:x:1000:alice\n"), "being our own group's only member stays exclusive");
        assert!(
            !group_exclusive_to(1000, 1000, passwd, "root:x:0:\nshared:x:1010:alice\n"),
            "a gid with no /etc/group entry is unknown and fails closed (used to pass: no line listed a foreign member)"
        );
        assert!(group_exclusive_to(1000, 1000, passwd, "root:x:0:\nalice:x:1000:\n"), "an existing entry with no members is exclusive");
        assert!(
            !group_exclusive_to(1000, 1000, passwd, "root:x:0:\nalice:x:1000:\nalice:x:1000:bob\n"),
            "duplicate group entries for one gid contradict each other and fail closed"
        );
        assert!(
            !group_exclusive_to(1000, 1000, passwd, "root:x:0:\n:x:1000:alice\n"),
            "a group entry without a name is malformed and fails closed"
        );
        // Wiring: a directory we own whose group is one we merely belong to is
        // only accepted when that group is exclusive; a shared one needs sticky.
        let mine = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        if mine <= 1 {
            return;
        }
        let mut groups = vec![0 as libc::gid_t; mine as usize];
        let got = unsafe { libc::getgroups(mine, groups.as_mut_ptr()) };
        if got <= 1 {
            return;
        }
        groups.truncate(got as usize);
        let Some(shared) = groups.into_iter().find(|g| *g != unsafe { libc::getgid() }) else {
            return;
        };
        let root = scratch("shared-group");
        std::fs::create_dir_all(&root.0).unwrap();
        let dir = root.0.join("parent");
        std::fs::create_dir(&dir).unwrap();
        let owner: libc::uid_t = unsafe { libc::getuid() };
        assert_eq!(unsafe { libc::chown(std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap().as_ptr(), owner, shared) }, 0, "chgrp to a supplementary group");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        let exclusive = group_exclusive_to(
            unsafe { libc::getuid() },
            shared,
            &std::fs::read_to_string("/etc/passwd").unwrap_or_default(),
            &std::fs::read_to_string("/etc/group").unwrap_or_default(),
        );
        let verdict = fallback_parent_safe(&dir);
        if exclusive {
            assert!(verdict.is_ok(), "an exclusive supplementary group is harmless: {verdict:?}");
        } else {
            let err = verdict.unwrap_err();
            assert!(err.to_string().contains("粘滞位"), "a shared supplementary group needs sticky: {err}");
        }
        let _ = std::fs::remove_dir_all(&root.0);
    }

    // ---- LYON-VOICE-MIRROR-25: Windows loader layout and link cleanup ----

    #[tokio::test]
    async fn native_download_windows_empty_bin_dll_does_not_shadow_valid_lib() {
        // The release layout with bin/onnxruntime.dll emptied while lib keeps a valid
        // copy: the loader would take the empty bin copy first, so this must not install.
        let mut files = runtime_release(Host::Windows, true, true);
        for (name, bytes) in &mut files {
            if name == "fixture-runtime/bin/onnxruntime.dll" {
                *bytes = b"" as &[u8];
            }
        }
        let shadowed = archive_of(&files);
        let root = scratch("windows-empty-bin");
        let scripted = Scripted::new([Reply::Serve(shadowed.clone())]);
        let plan = runtime_plan_for(Host::Windows, &root.0, vec![Source::ProjectRelease]);
        let error = install(&plan, &scripted, quick())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("包里没有完整的 sherpa-onnx 运行时"),
            "{error}"
        );
        assert_eq!(
            entries(&root.0),
            Vec::<String>::new(),
            "a runtime with an empty bin copy was promoted"
        );
        // The next source's intact Windows runtime is installed instead.
        let root = scratch("windows-empty-bin-then-good");
        let scripted = Scripted::new([
            Reply::Serve(shadowed),
            Reply::Serve(archive_of(&runtime_release(Host::Windows, true, true))),
        ]);
        let plan = runtime_plan_for(
            Host::Windows,
            &root.0,
            vec![Source::ProjectRelease, gitee()],
        );
        let installed = install(&plan, &scripted, quick()).await.unwrap();
        assert_eq!(scripted.called().len(), 2, "the second source is tried");
        assert_eq!(installed, root.0.join(FIXTURE_RUNTIME));
        assert_eq!(entries(&root.0), vec![FIXTURE_RUNTIME.to_owned()]);
    }

    #[test]
    fn native_download_removal_kind_treats_links_as_links() {
        // A directory link (symlink or Windows junction) is removed itself with
        // remove_dir, never recursed into; a plain directory is removed recursively.
        assert_eq!(removal_for(true, true), Removal::LinkDir);
        assert_eq!(removal_for(true, false), Removal::Recursive);
        assert_eq!(removal_for(false, true), Removal::File);
        assert_eq!(removal_for(false, false), Removal::File);
        // Portable Windows attribute rules: a directory link (symlink or junction)
        // has the directory attribute and the reparse point bit, and Windows
        // `Metadata::is_dir` is false for it, so classification cannot rely on
        // `is_dir` alone.
        let directory = FILE_ATTRIBUTE_DIRECTORY;
        let reparse = FILE_ATTRIBUTE_REPARSE_POINT;
        assert_eq!(
            removal_for_attributes(directory | reparse),
            Removal::LinkDir,
            "a directory link is removed itself with remove_dir"
        );
        assert_eq!(removal_for_attributes(reparse), Removal::File);
        assert_eq!(removal_for_attributes(directory), Removal::Recursive);
        assert_eq!(removal_for_attributes(0), Removal::File);
        assert_eq!(
            removal_for_attributes(directory | reparse | 0x80),
            Removal::LinkDir
        );

        // A real directory tree is still removed recursively.
        let root = scratch("remove-tree");
        let tree = root.0.join("tree");
        std::fs::create_dir_all(tree.join("nested")).unwrap();
        std::fs::write(tree.join("nested").join("keep.txt"), b"x").unwrap();
        remove_path(&tree).unwrap();
        assert!(!tree.exists(), "the directory tree was removed");
        // On Unix a symlink to a directory is removed as a file link, leaving the target intact.
        #[cfg(unix)]
        {
            let root = scratch("remove-link");
            let target = root.0.join("target");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(target.join("keep.txt"), b"keep").unwrap();
            let link = root.0.join("link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            remove_path(&link).unwrap();
            assert!(
                std::fs::symlink_metadata(&link).is_err(),
                "the link itself was removed"
            );
            assert_eq!(std::fs::read(target.join("keep.txt")).unwrap(), b"keep");
        }
    }

    /// Actual Windows metadata: `Metadata::is_dir` is false for a directory
    /// symlink and for a junction, while the directory attribute and reparse
    /// point are set, so both must classify as directory links and be removed
    /// with remove_dir, leaving what they point at untouched.
    #[cfg(windows)]
    #[test]
    fn native_download_windows_directory_links_use_actual_metadata() {
        use std::os::windows::fs::MetadataExt;
        let root = scratch("win-dir-links");
        let target = root.0.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep").unwrap();

        // A junction is made without extra privilege.
        let junction = root.0.join("junction");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        let meta = std::fs::symlink_metadata(&junction).unwrap();
        assert!(
            !meta.is_dir(),
            "Windows metadata reports a junction as not a directory"
        );
        assert!(
            meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0,
            "a junction keeps the directory attribute"
        );
        assert!(
            meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0,
            "a junction is a reparse point"
        );
        assert_eq!(removal_for_metadata(&meta), Removal::LinkDir);
        remove_path(&junction).unwrap();
        assert!(
            std::fs::symlink_metadata(&junction).is_err(),
            "the junction itself was removed"
        );
        assert_eq!(
            std::fs::read(target.join("keep.txt")).unwrap(),
            b"keep",
            "the junction target was untouched"
        );

        // A directory symlink needs Developer Mode or a privilege; when refused the
        // junction above still covers the directory-reparse case.
        let link = root.0.join("link");
        match std::os::windows::fs::symlink_dir(&target, &link) {
            Ok(()) => {
                let meta = std::fs::symlink_metadata(&link).unwrap();
                assert!(
                    !meta.is_dir(),
                    "Windows metadata reports a directory symlink as not a directory"
                );
                assert!(meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0);
                assert!(meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0);
                assert_eq!(removal_for_metadata(&meta), Removal::LinkDir);
                remove_path(&link).unwrap();
                assert!(
                    std::fs::symlink_metadata(&link).is_err(),
                    "the symlink itself was removed"
                );
                assert_eq!(
                    std::fs::read(target.join("keep.txt")).unwrap(),
                    b"keep",
                    "the symlink target was untouched"
                );
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(1314) => {}
            Err(error) => panic!("symlink_dir: {error}"),
        }
    }

    /// Sets or clears an environment variable while held and restores the previous
    /// value on drop. Callers hold [`CONFIG_LOCK`].
    struct EnvVar {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVar {
        fn set(name: &'static str, value: Option<&str>) -> EnvVar {
            let previous = std::env::var_os(name);
            // SAFETY: holders serialise through CONFIG_LOCK and the suite runs one test at a time.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
            EnvVar { name, previous }
        }
    }

    impl Drop for EnvVar {
        fn drop(&mut self) {
            // SAFETY: as in `set`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.name, value),
                    None => std::env::remove_var(self.name),
                }
            }
        }
    }

    #[test]
    fn voice_config_external_route_available_checks_credentials_locally() {
        if crate::run_env_fixture_in_child() { return; }
        let _lock = hold_config();
        let _home = ConfigHome::new();
        let _clear = EnvVar::set("LYON_TEST_VOICE_KEY", None);
        let key_path = _home._root.0.join("voice-key.txt");
        let key_file = key_path.to_str().unwrap().to_owned();
        let path = crate::profiles::config_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let base = "http://127.0.0.1:1/v1";
        let body = json!({
            "default": "chat",
            "profiles": {
                "chat": {"base_url": base, "model": "chat-model"},
                "work": {"base_url": base, "model": "gpt-4o-transcribe"},
                "envkey": {"base_url": base, "model": "gpt-4o-transcribe", "key_env": "LYON_TEST_VOICE_KEY"},
                "filekey": {"base_url": base, "model": "gpt-4o-transcribe", "key_file": key_file},
            }
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap()).unwrap();
        let external = |profile: &str| VoiceConfig {
            source: "external".into(),
            external_profile: profile.into(),
            model: "gpt-4o-transcribe".into(),
            ..Default::default()
        };
        // Display readiness stays metadata-only: missing credentials do not hide a saved route.
        assert!(voice_external_route_ready(&external("envkey")));
        assert!(voice_external_route_ready(&external("filekey")));
        // Availability is credential-aware: an unset key_env or a missing key_file is not available.
        assert!(voice_external_route_available(&external("work")));
        assert!(voice_external_route_available(&external(
            "work/gpt-4o-mini"
        )));
        assert!(!voice_external_route_available(&external("envkey")));
        assert!(!voice_external_route_available(&external("filekey")));
        assert!(!voice_external_route_available(&external("deleted")));
        // Setting the key_env variable makes the route available; clearing it removes it again.
        {
            let _set = EnvVar::set("LYON_TEST_VOICE_KEY", Some("sk-test-key"));
            assert!(voice_external_route_available(&external("envkey")));
        }
        assert!(!voice_external_route_available(&external("envkey")));
        // A key_file with a usable key makes the route available.
        std::fs::write(&key_path, b"sk-file-key\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(voice_external_route_available(&external("filekey")));
        // A custom URL with no key is available; an explicit env: key must resolve.
        let custom = |url: &str, key: &str| VoiceConfig {
            base_url: url.into(),
            api_key: key.into(),
            ..Default::default()
        };
        assert!(voice_external_route_available(&custom(base, "")));
        assert!(voice_external_route_available(&custom(base, "sk-direct")));
        assert!(!voice_external_route_available(&custom(
            base,
            "env:LYON_TEST_VOICE_KEY"
        )));
        {
            let _set = EnvVar::set("LYON_TEST_VOICE_KEY", Some("sk-env-key"));
            assert!(voice_external_route_available(&custom(
                base,
                "env:LYON_TEST_VOICE_KEY"
            )));
        }
        assert!(!voice_external_route_available(&custom(
            "ftp://voice.example/v1",
            ""
        )));
    }

    #[tokio::test]
    async fn native_download_publication_treats_a_dangling_link_as_present() {
        let root = scratch("publish-dangling");
        assert!(
            !destination_present(&root.0.join("missing")).unwrap(),
            "only NotFound is absent"
        );
        let target = root.0.join("sensevoice-small");
        std::fs::write(&target, b"file").unwrap();
        assert!(destination_present(&target).unwrap());
        std::fs::remove_file(&target).unwrap();
        std::fs::create_dir(&target).unwrap();
        assert!(destination_present(&target).unwrap());
        std::fs::remove_dir(&target).unwrap();
        #[cfg(unix)]
        {
            let nowhere = root.0.join("nowhere");
            std::os::unix::fs::symlink(&nowhere, &target).unwrap();
            assert!(
                destination_present(&target).unwrap(),
                "a dangling symlink is present at the destination, not absent"
            );
            let from = root.0.join("new-model");
            std::fs::create_dir_all(&from).unwrap();
            std::fs::write(from.join("model.onnx"), b"new").unwrap();
            if !replaces_existing(&from, &target).await {
                assert!(
                    std::fs::symlink_metadata(&target)
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    "the dangling link stays at the destination"
                );
                return;
            }
            assert_eq!(
                std::fs::read(target.join("model.onnx")).unwrap(),
                b"new",
                "the new directory is in place"
            );
            assert_eq!(
                entries(&root.0),
                vec!["sensevoice-small".to_owned()],
                "the old link was left under an .unusable name"
            );
        }
    }

    /// A RIFF/WAVE file with a `LIST` chunk ahead of `fmt `, as many encoders write.
    fn wav_with_list_chunk() -> Vec<u8> {
        let wav = encode_wav(&[0, 1, -1, 0x1234], 16_000);
        let mut out = Vec::with_capacity(wav.len() + 26);
        out.extend_from_slice(&wav[..12]);
        out.extend_from_slice(b"LIST");
        out.extend_from_slice(&18u32.to_le_bytes());
        out.extend_from_slice(b"INFOISFTlyon-test\x00");
        out.extend_from_slice(&wav[12..]);
        let riff_len = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff_len.to_le_bytes());
        out
    }

    #[test]
    fn red_perm_04_rust_voice_daemon_security() {
        // WAV `fmt ` chunk scan: fixed offsets are wrong once a metadata chunk leads.
        let wav = wav_with_list_chunk();
        let fmt = wav_format(&wav).expect("chunks are walked, not assumed at offset 12");
        assert_eq!(
            (fmt.format, fmt.channels, fmt.bits_per_sample, fmt.sample_rate),
            (1, 1, 16, 16_000)
        );
        assert_eq!(fmt.data.len(), 8);
        assert_eq!(pcm16_mono(&wav), Some((vec![0, 1, -1, 0x1234], 16_000)));
        let plain = encode_wav(&[7, -7], 8_000);
        assert_eq!(pcm16_mono(&plain), Some((vec![7, -7], 8_000)));
        // Malformed inputs are refused, never panicking: truncated header, a chunk
        // size past the end, a `data` chunk before `fmt `, stereo, float, 8-bit.
        for bad in [
            &wav[..11],
            &wav[..40],
            b"RIFx\x00\x00\x00\x00WAVEfmt \xff\xff\xff\xff",
            b"RIFF\x24\x00\x00\x00WAVEdata\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        ] {
            assert_eq!(wav_format(bad), None, "{bad:?}");
            assert_eq!(pcm16_mono(bad), None);
        }
        let mut stereo = plain.clone();
        stereo[22..24].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(pcm16_mono(&stereo), None, "stereo is not mono PCM16");
        let mut float = plain.clone();
        float[20..22].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(pcm16_mono(&float), None, "IEEE float is not PCM16");
        assert_eq!(crate::voice_daemon::extract_pcm16_wav(&plain), Some((vec![7, -7], 8_000)));
        let scratch = scratch("red-perm-04-wav");
        let path = scratch.0.join("list.wav");
        std::fs::write(&path, &wav).unwrap();
        let (_bytes, _fname, mime, est_ms) = load_audio_file(&path).unwrap();
        assert_eq!(mime, "audio/wav");
        assert_eq!(est_ms, 0, "8 samples at 16 kHz is under a millisecond, not the file length over a bogus rate");

        // Loopback WebSocket client frames: masked, bounded lengths, exact encodings.
        let mask = [0x37, 0xFA, 0x21, 0x3D];
        let small = crate::voice_daemon::encode_ws_client_frame(0x02, b"Done", mask);
        assert_eq!(&small[..2], &[0x82, 0x80 | 4]);
        assert_eq!(&small[2..6], &mask);
        let medium = crate::voice_daemon::encode_ws_client_frame(0x01, &vec![0xAB; 70_000], mask);
        assert_eq!(&medium[..2], &[0x81, 0x80 | 127]);
        assert_eq!(u64::from_be_bytes(medium[2..10].try_into().unwrap()), 70_000);
        assert_eq!(medium.len(), 14 + 70_000);
        let edge = crate::voice_daemon::encode_ws_client_frame(0x01, &[0; 125], mask);
        assert_eq!(edge[1], 0x80 | 125, "125 still fits the short form");
        let edge = crate::voice_daemon::encode_ws_client_frame(0x01, &[0; 126], mask);
        assert_eq!(edge[1], 0x80 | 126, "126 switches to the 16-bit form");
        // The server binary is only ever taken from the private runtime directory,
        // never from the working directory or PATH.
        if let Some((bin, _lib)) = crate::voice_daemon::sherpa_ws_server_path() {
            assert!(bin.starts_with(voice_data_dir()), "{}", bin.display());
        }
    }

    use super::tts::{speech_safe, tts_args_for, tts_command_for, tts_cancel_command};

    #[test]
    fn lnx_p2_1_rust_tts_safety() {
        // Option-looking and shell-looking text never reaches a synthesizer as such.
        assert_eq!(speech_safe("--force done"), "done");
        assert_eq!(speech_safe("--help"), "");
        assert_eq!(speech_safe("done -x $(echo hi) `id` a && b | c"), "done a b c");
        assert_eq!(speech_safe("已完成 — 3 个文件"), "已完成 — 3 个文件", "prose is untouched");
        // `--` always precedes the text, for every synthesizer, and the text is last.
        let shown = |args: &[std::ffi::OsString]| -> Vec<String> {
            args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
        };
        for program in ["spd-say", "espeak-ng", "espeak"] {
            let args = shown(&tts_args_for(program, "--force done"));
            let n = args.len();
            assert_eq!(args[n - 2], "--", "{program}");
            assert_eq!(args[n - 1], "done", "{program}");
            assert!(!args[..n - 1].iter().any(|a| a.starts_with("--f")), "{program}: {args:?}");
        }
        assert_eq!(shown(&tts_args_for("spd-say", "x")), ["-w", "--", "x"], "spd-say waits so -C can interrupt");
        assert_eq!(shown(&tts_args_for("espeak", "完成")), ["-v", "zh", "--", "完成"], "Chinese gets a Chinese voice");
        assert_eq!(shown(&tts_args_for("espeak-ng", "完成")), ["-v", "zh", "--", "完成"]);
        assert_eq!(shown(&tts_args_for("espeak", "done")), ["--", "done"], "no voice switch for Latin text");
        // Whichever synthesizer is installed, the same rules hold for the real command.
        if let Some(cmd) = tts_command_for("--force 已完成") {
            let args = shown(&cmd.args);
            assert_eq!(args[args.len() - 2], "--", "{cmd:?}");
            assert_eq!(args.last().unwrap(), "已完成");
            if cmd.program != "spd-say" {
                assert!(args.contains(&"zh".to_string()), "{cmd:?}");
            }
        }
        // Cancel is the server-side `-C` for spd-say, so speech stops even though the
        // client that queued it may already be gone.
        if let Some(cancel) = tts_cancel_command() {
            assert_eq!(cancel.program, "spd-say");
            assert_eq!(shown(&cancel.args), ["-C"]);
        }
    }

    // ---- Round 64 review fixes: committer reset, fallback budget, legacy lockout ----

    /// F3: once the retries are spent and the clause is frozen as a placeholder,
    /// the committer is reset exactly as on a successful commit. Otherwise its
    /// frame history still ends at the frozen clause and the next proposal is
    /// built on audio the cursor already passed: the speech after it is lost.
    #[tokio::test]
    async fn voice_r64_exhausted_retries_reset_the_committer_before_the_next_clause() {
        const PAUSE_COMMIT_MS: u32 = segments::PAUSE_COMMIT_MS;
        let frame = SAMPLE_RATE as usize / 50;
        let pause = PAUSE_COMMIT_MS as usize / 20 + 10;
        let mut session = StreamSession::default();
        // A short first clause the warm path refuses, then a long one it decodes.
        let pcm = [r64_speech(6), r64_silence(pause), r64_speech(30), r64_silence(pause), r64_speech(30)].concat();
        let mut attempts = 0;
        let mut placeholder = None;
        for _ in 0..=usize::from(MAX_COMMIT_RETRIES) {
            let step = session
                .tick(&pcm, |buf| {
                    attempts += 1;
                    async move { (buf.len() >= 20 * frame).then(|| format!("{}", buf.len() / frame)) }
                })
                .await
                .expect("a commit is proposed");
            if let Some(failed) = step.fallback {
                placeholder = Some(failed);
                break;
            }
            assert!(step.commit_failed, "{step:?}");
        }
        let failed = placeholder.expect("the retries are spent and the clause is frozen");
        assert_eq!(failed.index, 0);
        assert_eq!(attempts, usize::from(MAX_COMMIT_RETRIES) + 1);
        assert_eq!(session.cursor(), 6 * frame, "the cursor moves past the frozen clause");
        // The committer starts from scratch: the next proposal covers exactly the
        // next speech clause and nothing before it, and it commits normally.
        let tail = &pcm[session.cursor()..];
        let mut decoded_frames = 0;
        let step = session
            .tick(tail, |buf| {
                decoded_frames = buf.len() / frame;
                async move { Some(format!("{}", buf.len() / frame)) }
            })
            .await
            .expect("the next clause commits");
        assert_eq!(step.committed_now.as_deref(), Some("30"), "{step:?}");
        assert_eq!(decoded_frames, 30, "the proposal is the 30-frame clause, not stale history before the cursor");
        assert!(step.fallback.is_none() && !step.commit_failed);
        assert_eq!(session.committed_count(), 2);
    }

    /// F4: a fallback clause is essential, not polish. Its task gets its own
    /// budget, is never aborted at the polish deadline, and when it still has not
    /// landed the audio is handed back for a retry instead of silently dropped.
    #[tokio::test]
    async fn voice_r64_fallback_clauses_get_their_own_budget_and_report_undecoded_audio() {
        let audio = vec![7i16; 320];
        // Polish is slow: it must not eat the fallback's budget; the fallback lands
        // only after the polish budget is spent.
        let mut session = StreamSession::default();
        session.committed = vec!["前一句".to_owned(), String::new()];
        session.polish = vec![None, None];
        session.attach_polish_at(0, Some(tokio::spawn(std::future::pending::<Option<String>>())));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = rx.await;
            Some("补上的那句".to_owned())
        });
        session.attach_fallback_with_audio(1, Some(handle), audio.clone());
        let release = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let _ = tx.send(());
        });
        let started = std::time::Instant::now();
        let (text, undecoded) = session.resolve_with(Duration::from_millis(10), Duration::from_secs(2)).await;
        release.await.unwrap();
        assert_eq!(text, "前一句补上的那句", "the fallback is awaited well beyond the polish budget");
        assert!(started.elapsed() >= Duration::from_millis(50), "the fallback was given its own budget");
        assert!(undecoded.is_empty(), "a filled placeholder reports nothing to retry");

        // A fallback that never lands is not aborted, and its audio is reported.
        // The task is dropped on completion; a drop probe proves it is still alive.
        let mut session = StreamSession::default();
        session.committed = vec!["前一句".to_owned(), String::new()];
        session.polish = vec![None, None];
        struct Probe(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);
        impl Drop for Probe {
            fn drop(&mut self) {
                if let Some(flag) = &self.0 {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe = Probe(Some(dropped.clone()));
        let stuck = tokio::spawn(async move {
            let _probe = probe;
            std::future::pending::<Option<String>>().await
        });
        session.attach_fallback_with_audio(1, Some(stuck), audio.clone());
        let (text, undecoded) = session.resolve_with(Duration::from_millis(10), Duration::from_millis(30)).await;
        assert_eq!(text, "前一句", "the empty placeholder stays empty");
        assert_eq!(undecoded, vec![(1, audio.clone())], "the undecoded audio is handed back for a retry, with the clause it belongs to");
        // An aborted task would be dropped at its next poll; give the runtime a
        // moment to do so before checking the probe.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst), "the fallback task is kept, not aborted");
        if let Some(Some(handle)) = session.polish.get_mut(1) {
            handle.abort();
        }

        // A fallback that decodes to nothing reports its audio too.
        let mut session = StreamSession::default();
        session.committed = vec!["前一句".to_owned(), String::new()];
        session.polish = vec![None, None];
        session.attach_fallback_with_audio(1, Some(tokio::spawn(async { None })), audio.clone());
        let (_, undecoded) = session.resolve_with(Duration::from_millis(10), Duration::from_millis(100)).await;
        assert_eq!(undecoded, vec![(1, audio.clone())], "an empty decode reports its audio");

        // `resolve` keeps the old contract: one shared budget, no retry report.
        let mut session = StreamSession::default();
        session.committed = vec![String::new()];
        session.polish = vec![None];
        session.attach_fallback_with_audio(0, Some(tokio::spawn(std::future::pending::<Option<String>>())), audio.clone());
        assert_eq!(session.resolve(Duration::from_millis(20)).await, "");
    }

    /// A fallback clause the caller retries with the full engine is put back at
    /// the index it was spoken at, not appended after later clauses; the retry
    /// report carries that index, and only an empty placeholder is ever replaced.
    #[tokio::test]
    async fn retried_fallback_clause_is_restored_at_its_index() {
        let audio = |n: i16| vec![n; 160];
        let mut session = StreamSession::default();
        session.committed = vec!["第一句".to_owned(), String::new(), "第三句".to_owned()];
        session.polish = vec![None, None, None];
        session.attach_fallback_with_audio(1, Some(tokio::spawn(async { None })), audio(2));
        let (text, undecoded) = session.resolve_with(Duration::from_millis(10), Duration::from_millis(100)).await;
        assert_eq!(undecoded.len(), 1);
        assert_eq!(undecoded[0], (1, audio(2)), "the retry report names clause 1 and its audio");
        assert_eq!(text, "第一句第三句", "the empty placeholder stays empty before the retry");
        assert!(session.restore_clause(1, "第二句"), "the retry fills its own placeholder");
        assert_eq!(session.committed_text(), "第一句第二句第三句", "the late decode lands where it was spoken");
        assert!(!session.restore_clause(1, "覆盖"), "a filled clause is never overwritten by a second retry");
        assert!(!session.restore_clause(0, "覆盖"), "a normally decoded clause is never overwritten");
        assert!(!session.restore_clause(1, "  "), "blank text leaves the placeholder empty");
        assert!(!session.restore_clause(9, "越界"), "an unknown index is refused");
        assert_eq!(session.committed_text(), "第一句第二句第三句");
    }

    /// English fillers are removed only as whole words: a substring replace
    /// turned `maximum value` into `maximvalue` and `drum beat` into `drbeat`.
    #[test]
    fn english_fillers_are_stripped_only_at_word_boundaries() {
        assert_eq!(strip_filler_repetitions("um, open the file"), "open the file");
        assert_eq!(strip_filler_repetitions("open uh the file"), "open the file");
        assert_eq!(strip_filler_repetitions("you know, run the tests"), "run the tests");
        assert_eq!(strip_filler_repetitions("run the tests you know"), "run the tests");
        assert_eq!(strip_filler_repetitions("um um let's go"), "let's go");
        assert_eq!(strip_filler_repetitions("maximum value is ten"), "maximum value is ten", "`um` inside `maximum` is not a filler");
        assert_eq!(strip_filler_repetitions("drum and uhuru"), "drum and uhuru", "`uh` inside `drum`/`uhuru` is not a filler");
        assert_eq!(strip_filler_repetitions("drum umbrella"), "drum umbrella", "`m um` across two words is not a doubled `um`");
        assert_eq!(strip_filler_repetitions("drum umbrella today"), "drum umbrella today");
        assert_eq!(strip_filler_repetitions("alum um"), "alum", "the `um` inside `alum` survives; only the standalone one goes");
        assert_eq!(strip_filler_repetitions("uh uhs"), "uhs", "`uhs` is not a doubled filler");
        assert_eq!(strip_filler_repetitions("custom made"), "custom made");
        assert_eq!(strip_filler_repetitions("嗯，打开文件"), "打开文件");
        assert_eq!(strip_filler_repetitions("嗯嗯 开始"), "开始");
        assert_eq!(strip_filler_repetitions("UM hello"), "UM hello", "matching is case-sensitive like the ASR vocabulary it targets");
    }

    /// The whole-buffer entry point reports a failure, not an empty transcript,
    /// when the raw decode held nothing but filler the local polish removes.
    #[test]
    fn whole_buffer_decode_of_filler_only_audio_is_an_error() {
        // `um um` and `嗯，` are the only content: stripped, nothing is left, and
        // the whole-buffer pipeline must fail instead of returning an empty text.
        let text = local_polish("um um 嗯，呃，", None);
        assert!(text.is_empty(), "the filler-only input is polished away entirely: {text:?}");
        let err = nonempty_transcript(&text).expect_err("an empty transcript is a failure");
        assert!(err.to_string().contains("没有识别到任何语音"), "{err}");
        assert!(nonempty_transcript("open the file").is_ok(), "real text passes");
    }

    /// Clauses are joined by script: CJK clauses touch, whitespace-delimited
    /// clauses get one space, and an empty placeholder contributes no separator.
    #[tokio::test]
    async fn clauses_are_joined_without_merging_words() {
        assert_eq!(join_clauses(&["good morn".to_owned(), "ing".to_owned()]), "good morn ing");
        assert_eq!(join_clauses(&["Hello. ".to_owned(), " World".to_owned()]), "Hello. World");
        assert_eq!(join_clauses(&["第一句".to_owned(), "第二句。".to_owned(), "第三句".to_owned()]), "第一句第二句。第三句");
        assert_eq!(join_clauses(&["第一句".to_owned(), String::new(), "then ok".to_owned()]), "第一句 then ok");
        assert_eq!(join_clauses(&[String::new(), "  ".to_owned()]), "");
        assert_eq!(join_clauses(&["ファイル".to_owned(), "を開く".to_owned()]), "ファイルを開く");
        let mut session = StreamSession::default();
        session.committed = vec!["run cargo test".to_owned(), String::new(), "now".to_owned()];
        session.polish = vec![None, None, None];
        assert_eq!(session.committed_text(), "run cargo test now");
        let (text, undecoded) = session.resolve_with(Duration::from_millis(1), Duration::from_millis(1)).await;
        assert!(undecoded.is_empty());
        assert_eq!(text, "run cargo test now");
    }

    /// A microphone recording handed to the native engine lives in a file created
    /// exclusively (a planted symlink at the name is never written through), with
    /// owner-only permissions regardless of the umask, and is removed when the
    /// guard drops on every exit path, including a cancelled decode.
    #[cfg(unix)]
    #[test]
    fn temp_recording_is_private_exclusive_and_cleaned_up() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("lyon-temp-recording-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();

        let old_umask = unsafe { libc::umask(0o022) };
        let mut first = TempRecording::create(&root).expect("a scratch file is created");
        let second = TempRecording::create(&root).expect("a second one gets its own name");
        unsafe { libc::umask(old_umask) };
        assert_ne!(first.path(), second.path(), "two recordings never share a file");
        let mode = std::fs::metadata(first.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "owner-only regardless of the umask");
        first.write(b"RIFF").unwrap();
        assert_eq!(std::fs::read(first.path()).unwrap(), b"RIFF", "the bytes reach the engine's file");

        // A planted symlink at a candidate name is never written through:
        // exclusive creation (`create_new`) refuses an existing link, which is
        // exactly the open `TempRecording::create` performs per candidate.
        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"untouched").unwrap();
        let link = root.join("planted.wav");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let refused = std::fs::OpenOptions::new().write(true).create_new(true).open(&link);
        assert!(refused.is_err(), "exclusive creation refuses a planted symlink");
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched", "the link target is never written");
        std::fs::remove_file(&link).unwrap();

        // Dropping the guard removes the file, whether or not anything was written.
        let path = second.path().to_path_buf();
        assert!(path.exists());
        drop(second);
        assert!(!path.exists(), "the recording is gone after the guard drops");

        // A cancelled decode still cleans up: the future that owns the guard is
        // polled once (the file exists), then dropped mid-await like a cancelled
        // `try_sherpa_native_stt`; the guard's Drop runs with it.
        let names_before = std::fs::read_dir(&root).unwrap().count();
        let decode = async {
            let mut guard = TempRecording::create(&root).unwrap();
            guard.write(b"secret").unwrap();
            std::future::pending::<()>().await;
        };
        let mut pinned = Box::pin(decode);
        let polled = std::future::Future::poll(pinned.as_mut(), &mut std::task::Context::from_waker(std::task::Waker::noop()));
        assert!(polled.is_pending(), "the decode is parked on its pending step");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), names_before + 1, "the scratch file exists while the decode runs");
        drop(pinned);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), names_before, "the cancelled decode leaves no recording behind");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn win_p1_16_private_recording_plan_falls_back_across_readonly_and_failing_roots() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "lyon-p1-16-recordings-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("model")).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let model = root.join("model").join("model.int8.onnx");
        let tokens = root.join("model").join("tokens.txt");
        std::fs::write(&model, b"m").unwrap();
        std::fs::write(&tokens, b"t").unwrap();
        let model_files = vec![model, tokens];

        let not_a_dir = root.join("blocked");
        std::fs::write(&not_a_dir, b"file").unwrap();
        let readonly = root.join("readonly");
        let fallback = root.join("fallback");
        std::fs::create_dir_all(&readonly).unwrap();
        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700)).unwrap();
        let euid = unsafe { libc::geteuid() };
        let (guard, plan) = create_recording_with_plan_in(
            b"audio-bytes",
            &model_files,
            &[not_a_dir, readonly.clone(), fallback.clone()],
        )
        .expect("fallback recording is planned");
        if euid != 0 {
            assert_eq!(guard.path().parent(), Some(fallback.as_path()));
            assert!(std::fs::read_dir(&readonly).unwrap().next().is_none());
        }
        assert_eq!(plan.relative.len(), 3);
        assert_eq!(plan.relative[0], "model.int8.onnx");
        assert_eq!(plan.relative[1], "tokens.txt");
        assert!(plan.relative[2].is_ascii());
        assert!(plan.relative[2].starts_with("../"));
        assert_eq!(std::fs::read(guard.path()).unwrap(), b"audio-bytes");
        let recorded = guard.path().to_path_buf();
        drop(guard);
        assert!(!recorded.exists(), "fallback recording is removed on drop");
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Every candidate's scratch file is cleaned when planning fails because
        // both roots need non-ASCII path names and 8.3 aliases are not used.
        let unicode_model = root.join("模型目录");
        let unicode_candidate = root.join("临时目录");
        std::fs::create_dir_all(&unicode_model).unwrap();
        std::fs::create_dir_all(&unicode_candidate).unwrap();
        let unicode_target = unicode_model.join("model.int8.onnx");
        std::fs::write(&unicode_target, b"m").unwrap();
        let error = create_recording_with_plan_in(
            b"secret",
            &[unicode_target],
            std::slice::from_ref(&unicode_candidate),
        )
        .err()
        .expect("unreachable ASCII-relative plan must fail");
        assert!(error.contains("ASCII"), "{error}");
        assert!(error.contains("8.3"), "{error}");
        assert!(
            std::fs::read_dir(&unicode_candidate).unwrap().next().is_none(),
            "failed planning removes the scratch recording"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn win_p1_16_fake_sherpa_reads_relative_wav_from_unicode_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "lyon-p1-16-fake-{}-张三 with space",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let voice = root.join("voice");
        let model_dir = voice.join("models").join("sensevoice-small");
        let runtime_bin_dir = root.join("runtime").join("bin");
        let out_dir = root.join("out");
        for dir in [&model_dir, &runtime_bin_dir, &out_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let model = model_dir.join("model.int8.onnx");
        let tokens = model_dir.join("tokens.txt");
        std::fs::write(&model, b"model-data").unwrap();
        std::fs::write(&tokens, b"token-data").unwrap();
        let exe = runtime_bin_dir.join("sherpa-onnx-offline");
        let script = format!(
            "#!/bin/sh\nset -eu\nout=\"{}\"\npwd > \"$out/cwd.txt\"\n\
             : > \"$out/args.txt\"\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >> \"$out/args.txt\"; done\n\
             for last do :; done\ncp \"$last\" \"$out/read.wav\"\n\
             printf '%s\\n' '{{\"text\":\"<|zh|>你好 世界<|nospeech|>\",\"lang\":\"zh\"}}'\n",
            out_dir.display()
        );
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let audio = b"RIFF-private-fixed-wav-bytes";
        let (guard, plan) = create_recording_with_plan_in(
            audio,
            &[model, tokens],
            std::slice::from_ref(&voice),
        )
        .expect("unicode root recording is planned");
        assert!(plan.cwd.ends_with("sensevoice-small"));
        assert!(plan.relative.iter().all(|arg| arg.is_ascii()));
        assert_eq!(plan.relative[0], "model.int8.onnx");
        assert_eq!(plan.relative[1], "tokens.txt");
        assert!(plan.relative[2].ends_with(".wav"));

        let mut cmd = tokio::process::Command::new(&exe);
        cmd.current_dir(&plan.cwd);
        cmd.env("LYON_TEST_SHREPA_OUT", &out_dir);
        cmd.arg("--num-threads=2")
            .arg(format!("--sense-voice-model={}", plan.relative[0]))
            .arg(format!("--tokens={}", plan.relative[1]))
            .arg(&plan.relative[2]);
        let recording_path = guard.path().to_path_buf();
        let output = run_native_decoder(cmd, guard)
            .await
            .expect("fake sherpa runs through the production decoder runner");
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let (text, lang) = parse_sherpa_output(
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
        .expect("deterministic recognition output");
        assert_eq!(text, "你好 世界");
        assert_eq!(lang, "zh");

        let cwd_seen = std::fs::read_to_string(out_dir.join("cwd.txt")).unwrap();
        assert_eq!(
            std::fs::canonicalize(cwd_seen.trim()).unwrap(),
            std::fs::canonicalize(&plan.cwd).unwrap(),
            "child cwd is the Unicode model directory"
        );
        let args_seen = std::fs::read_to_string(out_dir.join("args.txt")).unwrap();
        let args: Vec<&str> = args_seen.lines().collect();
        assert_eq!(
            args,
            [
                "--num-threads=2",
                "--sense-voice-model=model.int8.onnx",
                "--tokens=tokens.txt",
                plan.relative[2].as_str()
            ]
        );
        assert!(args.iter().all(|arg| arg.is_ascii()));
        assert_eq!(std::fs::read(out_dir.join("read.wav")).unwrap(), audio);
        assert!(
            !recording_path.exists(),
            "completed decode deletes the scratch recording"
        );

        // Cancellation while a real blocking child has the WAV open kills and
        // reaps the child before the recording is removed (important on Windows,
        // where an open reader causes a sharing violation).
        let names_before = std::fs::read_dir(&voice).unwrap().count();
        let model_files = vec![
            model_dir.join("model.int8.onnx"),
            model_dir.join("tokens.txt"),
        ];
        let blocking_exe = runtime_bin_dir.join("sherpa-blocking");
        let blocking_script = format!(
            "#!/bin/sh\nset -eu\nout=\"{}\"\nfor last do :; done\n\
             exec 9<\"$last\"\n\
             cat \"$last\" > \"$out/cancel-read.wav\"\n\
             printf '%s\\n' \"$$\" > \"$out/cancel-pid.txt\"\n\
             : > \"$out/cancel-ready\"\nexec sleep 60\n",
            out_dir.display()
        );
        std::fs::write(&blocking_exe, blocking_script).unwrap();
        std::fs::set_permissions(&blocking_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (recording, plan) = create_recording_with_plan_in(
            b"secret",
            &model_files,
            std::slice::from_ref(&voice),
        )
        .expect("planned before cancellation");
        let cancelled_path = recording.path().to_path_buf();
        let mut cmd = tokio::process::Command::new(&blocking_exe);
        cmd.current_dir(&plan.cwd);
        cmd.env("LYON_TEST_SHREPA_OUT", &out_dir);
        cmd.arg(format!("--sense-voice-model={}", plan.relative[0]))
            .arg(format!("--tokens={}", plan.relative[1]))
            .arg(&plan.relative[2]);
        let mut future = Box::pin(run_native_decoder(cmd, recording));
        let ready = out_dir.join("cancel-ready");
        tokio::select! {
            result = &mut future => {
                panic!(
                    "blocking fake decoder unexpectedly finished: {:?}",
                    result.map(|output| output.status)
                );
            }
            _ = async {
                for _ in 0..1000 {
                    if ready.exists() {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                panic!("blocking fake decoder never opened the WAV");
            } => {}
        }
        assert_eq!(
            std::fs::read(out_dir.join("cancel-read.wav")).unwrap(),
            b"secret",
            "blocking decoder opened and read the WAV before cancellation"
        );
        assert_eq!(
            std::fs::read_dir(&voice).unwrap().count(),
            names_before + 1,
            "scratch recording exists while the child blocks"
        );
        let pid = std::fs::read_to_string(out_dir.join("cancel-pid.txt"))
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        drop(future);
        assert!(
            unsafe { libc::kill(pid, 0) } != 0,
            "cancelled decode left child {pid} running"
        );
        assert!(
            !cancelled_path.exists(),
            "cancelled decode removed the recording after terminating the child"
        );
        assert_eq!(
            std::fs::read_dir(&voice).unwrap().count(),
            names_before,
            "cancelled decode leaves no recording"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// F6: the legacy engine and model path are normalised away with the rest of
    /// the stale shape, so a migrated config is capture-ready as soon as the
    /// native assets exist instead of being locked out forever.
    #[test]
    fn voice_r64_normalize_legacy_clears_the_engine_and_model_path() {
        for engine in ["whisper-cli", " Whisper-CLI ", "http", "HTTP"] {
            let mut cfg = VoiceConfig {
                local_engine: engine.into(),
                local_model_path: "/nonexistent/model.bin".into(),
                ..Default::default()
            };
            assert!(cfg.normalize_legacy(), "{engine}");
            assert_eq!(cfg.local_engine, "native", "{engine}: the engine becomes native");
            assert!(cfg.local_model_path.is_empty(), "{engine}: {:?}", cfg.local_model_path);
            assert!(!cfg.normalize_legacy(), "a normalised config is stable ({engine})");
            // A normalised config is no longer refused for its engine: it is ready as
            // soon as the native runtime and model exist (and not before).
            assert_eq!(
                crate::voice::voice_local_capture_ready(&cfg),
                crate::voice::sherpa_bin_path().is_some() && crate::voice::native_model_dir(crate::voice::preferred_native_model_id(&cfg)).is_some(),
                "{engine}: readiness depends only on the native assets"
            );
        }
        let mut current = VoiceConfig::default();
        assert!(!current.normalize_legacy(), "a current config is left alone");
        assert_eq!(current.local_engine, "native");
        assert_eq!(current.model, BUILTIN_MODEL_ID);
        assert_eq!(current.schema_version, VOICE_SCHEMA_VERSION);
    }

    /// WIN-P1-15: the `UnsafeCell` import belongs to the module that uses it, so the
    /// Windows build compiles without a sibling-only import inside `winmm_capture`.
    #[test]
    fn voice_r64_unsafecell_import_lives_in_the_consuming_capture_module() {
        let source = include_str!("voice.rs");
        let production = &source[..source.find("\nmod tests {").expect("tests module")];
        let winmm = production.find("mod winmm_capture").expect("winmm_capture");
        let platform = production
            .rfind("mod platform_capture")
            .expect("platform_capture");
        assert!(winmm < platform, "winmm_capture precedes platform_capture");
        assert!(
            !production[winmm..platform].contains("UnsafeCell"),
            "winmm_capture must not carry the UnsafeCell import"
        );
        let import = production
            .rfind("use std::cell::UnsafeCell;")
            .expect("UnsafeCell import");
        assert!(import > platform, "the import must live in platform_capture");
        assert_eq!(
            production.matches("use std::cell::UnsafeCell;").count(),
            1,
            "exactly one UnsafeCell import"
        );
    }

    #[test]
    fn voice_v3_normalize_legacy_migrates_v0_json_and_preserves_v3_toggles() {
        let legacy_json = r#"{
            "source": "local",
            "backend": "local",
            "model": "gpt-4o-transcribe",
            "polish": false,
            "streaming_subtitles": false,
            "local_engine": "auto",
            "local_http_url": "http://127.0.0.1:8080/asr",
            "native_model": "whisper-base"
        }"#;
        let mut cfg: VoiceConfig = serde_json::from_str(legacy_json).expect("legacy json parses");
        assert_eq!(cfg.schema_version, 0, "absent schema_version deserializes as 0");
        assert!(cfg.normalize_legacy(), "legacy v0 config must report migration");
        assert_eq!(cfg.schema_version, VOICE_SCHEMA_VERSION);
        assert_eq!(cfg.source, "local");
        assert_eq!(cfg.backend, "local");
        assert_eq!(cfg.native_model, BUILTIN_MODEL_ID);
        assert_eq!(cfg.model, BUILTIN_MODEL_ID);
        assert_eq!(cfg.local_engine, "native");
        assert!(cfg.local_http_url.is_empty());
        assert!(!cfg.polish, "legacy default-on polish is not informed consent");
        assert!(cfg.streaming_subtitles, "v0 -> v3 one-time migration enables live subtitles");
        assert!(!cfg.normalize_legacy(), "migrated v3 config is stable");

        // Once on schema_version == 3, explicit user opt-outs stay off.
        cfg.polish = false;
        cfg.streaming_subtitles = false;
        assert!(!cfg.normalize_legacy(), "explicit v3 toggles are preserved");
        assert!(!cfg.polish);
        assert!(!cfg.streaming_subtitles);
    }

    #[test]
    fn voice_v3_cleanup_legacy_assets_removes_old_and_keeps_sensevoice_and_symlinks() {
        let root = scratch("cleanup-legacy");
        let models = root.0.join("models");
        let runtime = root.0.join("runtime");
        let daemon = root.0.join("daemon");
        let outside = scratch("cleanup-symlink-target");
        let victim = outside.0.join("keep.txt");
        std::fs::write(&victim, b"do-not-delete").unwrap();

        std::fs::create_dir_all(models.join("sensevoice-small")).unwrap();
        std::fs::write(models.join("sensevoice-small").join("model.int8.onnx"), b"ok").unwrap();
        std::fs::create_dir_all(models.join("whisper-base")).unwrap();
        std::fs::write(models.join("whisper-base").join("base.onnx"), b"old").unwrap();
        std::fs::create_dir_all(models.join("paraformer-zh")).unwrap();
        std::fs::create_dir_all(models.join(".lyon-voice-staging-999999-1")).unwrap();
        let own_staging = models.join(format!(".lyon-voice-staging-{}-42", std::process::id()));
        std::fs::create_dir_all(&own_staging).unwrap();
        std::fs::write(models.join(".download-123.tar.bz2"), b"partial").unwrap();

        std::fs::create_dir_all(runtime.join("sherpa-onnx-v2.0.4-linux-x64-shared-no-tts")).unwrap();
        std::fs::create_dir_all(runtime.join("sherpa-onnx-v1.10.0-linux-x64")).unwrap();
        std::fs::write(runtime.join(".download-999.tar.bz2"), b"old").unwrap();

        std::fs::create_dir_all(&daemon).unwrap();
        for i in 1..=8 {
            let p = daemon.join(format!("lyon-voice-daemon-{i:02}.log"));
            std::fs::write(&p, format!("log {i}")).unwrap();
            // Space out mtimes slightly or rely on deterministic name tie-breaking.
            std::thread::sleep(Duration::from_millis(12));
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside.0, models.join("symlink-legacy")).unwrap();
            std::os::unix::fs::symlink(&outside.0, runtime.join("symlink-old-rt")).unwrap();
        }

        let report = cleanup_legacy_voice_assets_in(&root.0);
        assert!(models.join("sensevoice-small").is_dir(), "sensevoice-small preserved");
        assert!(own_staging.is_dir(), "own active staging preserved");
        assert!(!models.join("whisper-base").exists(), "whisper-base removed");
        assert!(!models.join("paraformer-zh").exists(), "paraformer-zh removed");
        assert!(!models.join(".lyon-voice-staging-999999-1").exists(), "stale staging removed");
        assert!(!models.join(".download-123.tar.bz2").exists(), "stale archive removed");
        assert_eq!(report.removed_models, 4, "{report:?}");

        assert!(runtime.join("sherpa-onnx-v2.0.4-linux-x64-shared-no-tts").is_dir(), "v2.0.4 runtime preserved");
        assert!(!runtime.join("sherpa-onnx-v1.10.0-linux-x64").exists(), "v1.10.0 runtime removed");
        assert!(!runtime.join(".download-999.tar.bz2").exists(), "stale runtime archive removed");
        assert_eq!(report.removed_runtimes, 2, "{report:?}");

        let remaining_logs: Vec<String> = std::fs::read_dir(&daemon)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining_logs.len(), 5, "kept 5 newest daemon logs: {remaining_logs:?}");
        assert_eq!(report.pruned_logs, 3, "{report:?}");
        assert!(daemon.join("lyon-voice-daemon-08.log").is_file());
        assert!(!daemon.join("lyon-voice-daemon-01.log").exists());

        #[cfg(unix)]
        {
            assert!(report.skipped_symlinks >= 2, "{report:?}");
            assert!(victim.is_file(), "symlink target must remain untouched");
            assert_eq!(std::fs::read(&victim).unwrap(), b"do-not-delete");
        }
    }

    fn fake_chat_server(
        delay: std::time::Duration,
        body_text: Option<&'static str>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                hits2.fetch_add(1, Ordering::SeqCst);
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                std::thread::sleep(delay);
                if let Some(text) = body_text {
                    let body = json!({"choices":[{"message":{"content":text}}]}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(), body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        (format!("http://{addr}/v1"), hits)
    }

    #[tokio::test]
    async fn voice_remote_polish_requires_endpoint_bound_consent_and_cancels_on_revoke() {
        let clause = "帮我修一下 terminal.rs 的 bug";
        let (base, hits) = fake_chat_server(Duration::ZERO, Some(clause));
        let model = Model::new(&base, None, "m").unwrap();
        let client = reqwest::Client::new();

        // Default off / legacy migration is not consent.
        let default = VoiceConfig::default();
        assert!(!default.polish);
        assert!(!polish_allowed(&default, &model));
        assert_eq!(polish_clause_async(&client, &model, clause, &default, None).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "default config must not contact model");

        let polish_only = VoiceConfig { polish: true, ..Default::default() };
        assert_eq!(polish_clause_async(&client, &model, clause, &polish_only, None).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "polish without confirmed endpoint must not send");

        let mut consented = VoiceConfig { polish: true, ..Default::default() };
        consented.consent_endpoint = endpoint_identity(&model);
        consented.consent_model = model.name.clone();
        assert!(polish_allowed(&consented, &model));
        assert!(privacy_disclosure(&consented, Some(&model)).contains("已确认"));
        assert!(!privacy_disclosure(&polished_unconsented(&consented), Some(&model)).contains("已确认"));
        let out = polish_clause_async(&client, &model, clause, &consented, None).await;
        assert_eq!(out.as_deref(), Some(clause));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Endpoint change invalidates the binding.
        let (other_base, other_hits) = fake_chat_server(Duration::ZERO, Some(clause));
        let other = Model::new(&other_base, None, "m").unwrap();
        assert!(!consent_matches(&consented, &other));
        assert_eq!(polish_clause_async(&client, &other, clause, &consented, None).await, None);
        assert_eq!(other_hits.load(Ordering::SeqCst), 0);

        // Revoke during an in-flight request cancels it immediately.
        let (slow_base, slow_hits) = fake_chat_server(Duration::from_secs(2), Some(clause));
        let slow = Model::new(&slow_base, None, "m").unwrap();
        let mut slow_cfg = VoiceConfig { polish: true, ..Default::default() };
        slow_cfg.consent_endpoint = endpoint_identity(&slow);
        slow_cfg.consent_model = slow.name.clone();
        let task = tokio::spawn({
            let client = client.clone();
            let cfg = slow_cfg.clone();
            async move { polish_clause_async(&client, &slow, clause, &cfg, None).await }
        });
        for _ in 0..50 {
            if slow_hits.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(slow_hits.load(Ordering::SeqCst) > 0, "request reached endpoint");
        let start = Instant::now();
        revoke_polish_policy();
        assert_eq!(task.await.unwrap(), None);
        assert!(start.elapsed() < Duration::from_millis(500), "revoke canceled in-flight request");

        // Revoking without any subscriber must still be retained: the next authorized
        // request captures the new epoch and must succeed instead of being cancelled.
        revoke_polish_policy();
        let reauthorized = polish_clause_async(&client, &model, clause, &consented, None).await;
        assert_eq!(reauthorized.as_deref(), Some(clause), "reauthorized request must not be cancelled");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn policy_epoch_retains_revocation_before_subscription() {
        let (tx, rx) = tokio::sync::watch::channel(0u64);
        let epoch = epoch_of(&tx);
        drop(rx);
        let next = bump_policy_epoch(&tx);
        assert_ne!(next, epoch);
        assert_eq!(epoch_of(&tx), next, "watch value must stay authoritative without receivers");
        tokio::time::timeout(Duration::from_millis(100), revoked_at(&tx, epoch))
            .await
            .expect("revocation before subscription is retained");
    }

    #[tokio::test]
    async fn policy_epoch_reauthorization_survives_until_next_revoke() {
        let (tx, rx) = tokio::sync::watch::channel(0u64);
        bump_policy_epoch(&tx);
        drop(rx);
        let current = epoch_of(&tx);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), revoked_at(&tx, current))
                .await
                .is_err(),
            "a request started after revocation must not be cancelled"
        );
        bump_policy_epoch(&tx);
        tokio::time::timeout(Duration::from_millis(100), revoked_at(&tx, current))
            .await
            .expect("only a later revocation cancels the reauthorized request");
    }

    #[tokio::test]
    async fn policy_epoch_revoke_cancels_in_flight_wait() {
        let tx = Arc::new(tokio::sync::watch::channel(0u64).0);
        let epoch = epoch_of(&tx);
        let waiter_tx = tx.clone();
        let mut waiter = tokio::spawn(async move { revoked_at(&waiter_tx, epoch).await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "waiter is in flight before revocation");
        bump_policy_epoch(&tx);
        tokio::time::timeout(Duration::from_millis(200), &mut waiter)
            .await
            .expect("revocation wakes the in-flight waiter")
            .unwrap();
    }

    fn polished_unconsented(cfg: &VoiceConfig) -> VoiceConfig {
        let mut c = cfg.clone();
        c.consent_endpoint.clear();
        c
    }

    #[tokio::test]
    async fn streaming_abort_all_tasks_cancels_queued_polish_and_fallback() {
        let mut session = StreamSession::default();
        session.committed.push("a".into());
        let h = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(30)).await; Some("x".to_string()) });
        session.attach_polish(Some(h));
        session.abort_all_tasks();
        assert!(session.polish.iter().all(Option::is_none));
        assert!(session.fallback_indexes.is_empty());
    }


    #[test]
    fn r_tl_p0_6_windows_installer_extracts_voice_without_external_tar() {
        let ps1 = include_str!("../install.ps1");
        let code: Vec<&str> =
            ps1.lines().map(str::trim_start).filter(|l| !l.starts_with('#')).collect();
        let code = code.join("\n");
        assert!(!code.contains("tar.exe"), "no system or Git Bash tar.exe call:\n{code}");
        assert!(!code.contains("-xjf"), "no external tar extraction flags");
        assert!(!code.contains("ExtractToDirectory"), "no bulk ZIP extraction");
        assert!(code.contains("--extract-voice-archive=$archive"), "voice archive goes through lyon.exe");
        assert!(code.contains("--extract-voice-into=$stage"), "voice extraction targets a private stage");
        let voice = code.find("function Save-VoiceAsset").expect("Save-VoiceAsset");
        let tail = &code[voice..];
        assert!(tail.contains("& $exe \"--extract-voice-archive=$archive\""));
        assert!(tail.contains("function Install-Voice([Net.Http.HttpClient]$client, [string]$tmp, [string]$exe)"));
        assert!(tail.contains("Save-VoiceAsset $client $tmp $voiceModel $voiceModelsDir 'model' $exe"));
        assert!(tail.contains("Save-VoiceAsset $client $tmp $voiceRuntime $voiceRuntimeDir 'runtime' $exe"));
        assert!(tail.contains("if ($LASTEXITCODE -ne 0"), "extraction exit status is checked");
        assert!(tail.contains("Test-VoicePayload $kind $staged"), "payload checked before publication");
        let main = include_str!("../src/main.rs");
        assert!(main.contains("voice::unpack_voice_archive(&archive, &into)"));
        assert!(main.contains("extract_voice_archive: Option<PathBuf>")
            && main.contains("#[arg(long, hide = true"));
    }

    #[test]
    fn r_tl_p0_6_x_windows_installer_contract_offline_zip() {
        let raw = include_str!("../install.ps1");
        let ps1: Vec<&str> = raw.lines().map(str::trim_start).filter(|l| !l.starts_with('#')).collect();
        let code = ps1.join("\n");
        let find = |needle: &str| ps1.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("missing {needle}"));
        // Both offline and remote flows hash the stream, bound it, and extract
        // through the same production helper before any version probe.
        let expand = find("function Expand-LyonExecutable");
        let expand_end = find("function Initialize-LyonPathScopes");
        let body = &ps1[expand..expand_end];
        let max_check = body.iter().position(|l| l.contains("if ($stream.Length -gt $maxExeBytes)"))
            .expect("archive size check");
        let required = body.iter().position(|l| l.contains("Assert-ArchiveHash $stream $name $sums -Required:$Required"))
            .expect("checksum validation");
        let zip_open = body.iter().position(|l| l.contains("ZipArchive]::new($stream"))
            .expect("zip open");
        assert!(max_check < required && required < zip_open, "size check, checksum, then ZIP parse");
        assert!(code.contains("Expand-LyonExecutable $stream $name $sums $stage -Required:$isZip -IsZip:$isZip"));
        assert!(code.contains("Expand-LyonExecutable $stream $asset (Join-Path $tmp 'SHA256SUMS') $stage -Required -IsZip"));
        assert_eq!(code.matches("Expand-LyonExecutable").count(), 3);
        assert_eq!(code.matches("Copy-BoundedStream").count(), 3);
        assert!(code.contains("Copy-BoundedStream $entryStream $stage $entry.Length $maxExeBytes"));
        assert!(code.contains("Copy-BoundedStream $stream $stage $stream.Length $maxExeBytes"));
        assert!(!code.contains("ExtractToFile"));
        assert!(!code.contains("ExtractToDirectory"));
        assert!(code.contains("if ($Required) { throw \"Missing SHA256SUMS beside $name\" }"));
        assert!(code.contains("if ($hashes.Count -gt 1) { throw \"Duplicate SHA-256 entries"));
        assert!(code.contains("if ($hashes.Count -eq 0) { throw \"Missing SHA-256 for $name in SHA256SUMS\" }"));
        assert!(code.contains("if ($digest -ne $hashes[0].ToLowerInvariant()) { throw \"Mismatched SHA-256"));
        assert!(code.contains("SHA256SUMS must not have a BOM"));
        assert!(code.contains("SHA256SUMS is not valid UTF-8"));
        assert!(code.contains("$maxManifestBytes = 1MB") && code.contains("$maxExeBytes = 512MB"));
        // Exact single regular root entry; no traversal, absolute, drive, UNC, ADS,
        // symlink or reparse metadata, empty exe or extra entries can pass.
        assert_eq!(code.matches("Expected exactly one regular lyon.exe in the ZIP").count(), 2);
        assert_eq!(code.matches("if ($zip.Entries.Count -ne 1)").count(), 1);
        assert_eq!(code.matches("if ($entry.FullName -cne 'lyon.exe' -or $entry.Length -le 0").count(), 1);
        assert_eq!(code.matches("($entry.ExternalAttributes -band 0x410)").count(), 1);
        assert_eq!(code.matches("-band 0xF000) -notin 0,0x8000").count(), 1);
        assert_eq!(code.matches("Staged lyon.exe is missing or empty").count(), 1);
        assert_eq!(code.matches("$newVer = Get-ExeVersion $stage 'staged lyon.exe'").count(), 2);
        assert_eq!(code.matches("if ($stage -and (Test-Path -LiteralPath $stage -PathType Leaf))").count(), 2);
        let ver_fn = find("function Get-ExeVersion([string]$path, [string]$label)");
        let ver_body = ps1[ver_fn..ver_fn + 10].join("\n");
        assert!(ver_body.contains("$code -ne 0") && ver_body.contains("if ($code -ne 0 -or $text -notmatch '\\ALyon ([0-9]+\\.[0-9]+\\.[0-9]+"));
        let replace = find("[IO.File]::Replace($stage, $exe, $backup)");
        assert!(replace < find("function Restore-PreviousExe"));
        // One shared transaction verifies the installed executable, snapshots
        // both PATH scopes, applies them, then commits by deleting the backup.
        let trans = find("function Install-LyonStagedExe");
        let trans_end = find("function Install-LyonFile");
        let tb = &ps1[trans..trans_end];
        let tfind = |needle: &str| tb.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("missing transaction {needle}"));
        let swap = tfind("$backup = Install-StagedExe $stage $exe");
        let installed = tfind("$installedVer = Get-ExeVersion $exe 'installed lyon.exe'");
        let snapshots = tfind("$pathSnapshot = Initialize-LyonPathScopes");
        let scopes = tfind("Set-LyonPathScopes $installDir $pathSnapshot");
        let committed = scopes + tb[scopes..].iter().position(|l| l.contains("$swapped = $false")).expect("commit clears swapped");
        let cleanup = tfind("Remove-Item -LiteralPath $backup -Force");
        assert!(swap < installed && installed < snapshots && snapshots < scopes && scopes < committed && committed < cleanup);
        let tb_text = tb.join("\n");
        assert!(tb_text.contains("Restore-LyonPathScopes $pathSnapshot"));
        assert!(tb_text.contains("Restore-PreviousExe $exe $backup"));
        let init = find("function Initialize-LyonPathScopes");
        let init_text = ps1[init..init + 6].join("\n");
        assert!(init_text.contains("'User','Process'"));
        let restore = find("function Restore-LyonPathScopes");
        let restore_text = ps1[restore..restore + 8].join("\n");
        assert!(restore_text.contains("'User','Process'"));
        // Voice files are installed into models/ and runtime/ under <voice>; opt-out stays.
        assert!(code.contains("-SkipVoice") && code.contains("LYON_SKIP_VOICE"));
        assert!(code.contains("Write-Warning \"voice bundle not installed;"));
    }
    #[cfg(unix)]
    fn installer_zip(data: &[u8], forged_uncompressed: Option<u32>) -> Vec<u8> {
        use std::io::Write as _;
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.start_file("lyon.exe", zip::write::FileOptions::default()).unwrap();
        w.write_all(data).unwrap();
        let mut bytes: Vec<u8> = w.finish().unwrap().into_inner();
        let mut patched = 0;
        for i in 0..bytes.len().saturating_sub(46) {
            if &bytes[i..i + 4] == b"PK\x01\x02" {
                bytes[i + 4..i + 6].copy_from_slice(&0x0314u16.to_le_bytes());
                bytes[i + 38..i + 42].copy_from_slice(&(0o100644u32 << 16).to_le_bytes());
                if let Some(declared) = forged_uncompressed {
                    bytes[i + 24..i + 28].copy_from_slice(&declared.to_le_bytes());
                }
                patched += 1;
            } else if let Some(declared) = forged_uncompressed
                && &bytes[i..i + 4] == b"PK\x03\x04" {
                    bytes[i + 22..i + 26].copy_from_slice(&declared.to_le_bytes());
                }
        }
        assert_eq!(patched, 1, "one central directory record");
        bytes
    }

    /// Drives the production PowerShell functions under `pwsh` with hostile
    /// manifest/ZIP fixtures and a fake Windows version/probe/PATH boundary.
    #[cfg(unix)]
    #[test]
    fn r_tl_p0_6_windows_installer_pwsh_fixtures() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let pwsh = std::env::var_os("LYON_PWSH")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                let path = std::env::var_os("PATH")?;
                std::env::split_paths(&path)
                    .map(|dir| dir.join("pwsh"))
                    .find(|candidate| candidate.is_file())
            });
        let Some(pwsh) = pwsh else {
            eprintln!("skipping pwsh installer fixtures: pwsh not found");
            return;
        };
        let root = scratch("pwsh-installer");
        let base = &root.0;
        let fixtures = base.join("fixtures");
        let hash_hex = |bytes: &[u8]| {
            let mut h = Sha256::new();
            h.update(bytes);
            hex(&h.finalize())
        };
        let zip_new = installer_zip(b"MZnew-payload", None);
        let zip_forged = installer_zip(b"MZforged-payload-long", Some(4));
        let forged_central = zip_forged.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        assert_eq!(u32::from_le_bytes(zip_forged[forged_central + 24..forged_central + 28].try_into().unwrap()), 4);
        let name = "lyon-windows-x86_64.zip";
        let manifest = |hash: &str, entry: &str| format!("{hash}  {entry}\n");
        let write_variant = |variant: &str, archive: &[u8], sums: Option<String>| {
            let dir = fixtures.join(variant);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), archive).unwrap();
            if let Some(sums) = sums {
                std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
            }
        };
        let good_zip_hash = hash_hex(&zip_new);
        let good_forged_hash = hash_hex(&zip_forged);
        write_variant("missing_manifest", &zip_new, None);
        write_variant("missing_entry", &zip_new, Some(manifest(&good_zip_hash, "other.zip")));
        write_variant("malformed", &zip_new, Some("not-a-checksum line\n".into()));
        write_variant(
            "duplicate",
            &zip_new,
            Some(format!("{good_zip_hash}  {name}\n{good_zip_hash}  {name}\n")),
        );
        write_variant("mismatch", &zip_new, Some(manifest(&"0".repeat(64), name)));
        write_variant("valid", &zip_new, Some(manifest(&good_zip_hash, name)));
        write_variant("forged", &zip_forged, Some(manifest(&good_forged_hash, name)));
        let bare = fixtures.join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::write(bare.join("lyon.exe"), b"MZbare-new").unwrap();
        let hash_dir = fixtures.join("hash");
        std::fs::create_dir_all(&hash_dir).unwrap();
        let payload = b"MZpayload-hash";
        std::fs::write(hash_dir.join("payload.bin"), payload).unwrap();
        let payload_hash = hash_hex(payload);
        std::fs::write(hash_dir.join("valid.sums"), manifest(&payload_hash, "payload.bin")).unwrap();
        std::fs::write(
            hash_dir.join("missing_entry.sums"),
            manifest(&payload_hash, "other.bin"),
        )
        .unwrap();
        std::fs::write(hash_dir.join("malformed.sums"), "not-a-checksum line\n").unwrap();
        std::fs::write(
            hash_dir.join("duplicate.sums"),
            format!("{payload_hash}  payload.bin\n{payload_hash}  payload.bin\n"),
        )
        .unwrap();
        std::fs::write(
            hash_dir.join("mismatch.sums"),
            manifest(&"f".repeat(64), "payload.bin"),
        )
        .unwrap();
        let version_dir = fixtures.join("version");
        std::fs::create_dir_all(&version_dir).unwrap();
        for (file, body) in [
            ("ok.sh", "#!/bin/sh\necho 'Lyon 1.2.3'\n"),
            ("fail.sh", "#!/bin/sh\necho 'Lyon 1.2.3'\nexit 7\n"),
            ("unexpected.sh", "#!/bin/sh\necho 'Lyon nope'\n"),
            ("silent.sh", "#!/bin/sh\nexit 0\n"),
        ] {
            let path = version_dir.join(file);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let harness = base.join("harness.ps1");
        let script = r###"
param([string]$Prod, [string]$Root)
$ErrorActionPreference = 'Stop'
$raw = Get-Content -LiteralPath $Prod -Raw
$start = $raw.IndexOf('    $maxManifestBytes = 1MB')
$end = $raw.IndexOf('    if ($File) {', $start)
if ($start -lt 0 -or $end -le $start) { throw 'cannot locate installer definitions' }
Invoke-Expression ($raw.Substring($start, $end - $start))

function Fail([string]$Message) { throw "FIXTURE ASSERT: $Message" }
function Assert-Equal($Actual, $Expected, [string]$Message) {
    if ($Actual -cne $Expected) { Fail "${Message}: got '$Actual', want '$Expected'" }
}
function Expect-Throw([scriptblock]$Block, [string]$Needle) {
    $threw = $false
    try { & $Block | Out-Null } catch {
        $threw = $true
        if ($Needle -and $_.Exception.Message -notmatch [regex]::Escape($Needle)) {
            Fail "want '$Needle', got '$($_.Exception.Message)'"
        }
    }
    if (!$threw) { Fail "expected failure containing '$Needle'" }
}
$fx = Join-Path $Root 'fixtures'
$installs = Join-Path $Root 'installs'
$archiveName = 'lyon-windows-x86_64.zip'

function Reset-Paths {
    $script:PathMap = @{ User = 'C:\old-user'; Process = 'C:\old-process' }
    $script:FailPathScope = ''
    $script:ProbeMode = 'ok'
    $env:LYON_INSTALL_SOURCE = ''
    $env:LYON_NO_TELEMETRY = '1'
}
$script:OldExe = "#!/bin/sh`necho 'Lyon 0.9.0'`n"
function Prepare-Install([string]$Dir) {
    if (Test-Path -LiteralPath $Dir) { Remove-Item -LiteralPath $Dir -Recurse -Force }
    [IO.Directory]::CreateDirectory($Dir) | Out-Null
    $old = Join-Path $Dir 'lyon.exe'
    [IO.File]::WriteAllText($old, $script:OldExe)
    & chmod 755 $old
}
function Assert-NoStaging([string]$Dir, [string]$Label) {
    $left = @(Get-ChildItem -LiteralPath $Dir -File | Where-Object { $_.Name -ne 'lyon.exe' })
    if ($left.Count -ne 0) { Fail "$Label left staging/backup: $($left.Name -join ',')" }
}
function Assert-PathOld([string]$Label) {
    Assert-Equal $script:PathMap['User'] 'C:\old-user' "$Label user PATH"
    Assert-Equal $script:PathMap['Process'] 'C:\old-process' "$Label process PATH"
}

# Direct checksum function fixtures: missing/malformed/duplicate/mismatch and stream rewind.
$hashDir = Join-Path $fx 'hash'
$bytes = [IO.File]::ReadAllBytes((Join-Path $hashDir 'payload.bin'))
$s = [IO.MemoryStream]::new($bytes)
Assert-ArchiveHash $s 'payload.bin' (Join-Path $hashDir 'valid.sums')
Assert-Equal $s.Position 0 'valid checksum rewinds stream'
$s.Position = 0
Assert-ArchiveHash $s 'payload.bin' (Join-Path $hashDir 'absent.sums')
Assert-Equal $s.Position 0 'bare executable without manifest rewinds stream'
Expect-Throw { Assert-ArchiveHash $s 'payload.bin' (Join-Path $hashDir 'absent.sums') -Required } 'Missing SHA256SUMS'
Expect-Throw { Assert-ArchiveHash $s 'payload.bin' (Join-Path $hashDir 'missing_entry.sums') } 'Missing SHA-256'
Expect-Throw { Assert-ArchiveHash $s 'payload.bin' (Join-Path $hashDir 'malformed.sums') } 'Malformed'
Expect-Throw { Assert-ArchiveHash $s 'payload.bin' (Join-Path $hashDir 'duplicate.sums') } 'Duplicate'
Expect-Throw { Assert-ArchiveHash $s 'payload.bin' (Join-Path $hashDir 'mismatch.sums') } 'Mismatched'

# Real version probe fixtures: success, non-zero exit, unexpected text, no output, missing file.
$ver = Join-Path $fx 'version'
Assert-Equal (Get-ExeVersion (Join-Path $ver 'ok.sh') 'ok') '1.2.3' 'valid version output'
Expect-Throw { Get-ExeVersion (Join-Path $ver 'fail.sh') 'fail' } 'Unexpected version output'
Expect-Throw { Get-ExeVersion (Join-Path $ver 'unexpected.sh') 'unexpected' } 'Unexpected version output'
Expect-Throw { Get-ExeVersion (Join-Path $ver 'silent.sh') 'silent' } 'Unexpected version output'
Expect-Throw { Get-ExeVersion (Join-Path $ver 'not-there.sh') 'missing' } ''

# Mock only the Windows execution/PATH boundary; extraction, hashing and
# transaction/rollback are the production functions.
function Get-LyonPathScope([string]$scope) { return $script:PathMap[$scope] }
function Set-LyonPathScope([string]$scope, $value) {
    if ($script:FailPathScope -ceq $scope) {
        $script:FailPathScope = ''
        throw "simulated PATH failure for $scope"
    }
    $script:PathMap[$scope] = $value
}
function Get-ExeVersion([string]$path, [string]$label) {
    if ($script:ProbeMode -ceq 'stage_fail' -and $label -eq 'staged lyon.exe') {
        throw "Unexpected version output from ${label}: stage boom"
    }
    if ($script:ProbeMode -ceq 'installed_mismatch' -and $label -eq 'installed lyon.exe') {
        return '9.9.9'
    }
    return '1.2.3'
}
$script:BeaconMode = 'ok'
function Send-InstallBeacon([string]$src, [string]$prevVer, [string]$newVer) {
    if ($script:BeaconMode -ceq 'throw') { throw 'beacon down' }
}
function Run-Flow([string]$Archive, [string]$Dir, [string]$Probe = 'ok', [string]$FailScope = '') {
    Reset-Paths
    $script:ProbeMode = $Probe
    $script:FailPathScope = $FailScope
    Prepare-Install $Dir
    $script:LastError = $null
    try { Install-LyonFile $Archive $Dir $true } catch { $script:LastError = $_.Exception.Message }
    $script:ProbeMode = 'ok'
    $script:FailPathScope = ''
}

# Missing/malformed/duplicate/mismatched manifests reject before changing the exe or PATH.
$cases = @(
    @('missing_manifest', 'Missing SHA256SUMS'),
    @('missing_entry', 'Missing SHA-256'),
    @('malformed', 'Malformed SHA256SUMS'),
    @('duplicate', 'Duplicate SHA-256'),
    @('mismatch', 'Mismatched SHA-256')
)
foreach ($case in $cases) {
    $variant = $case[0]
    $dir = Join-Path $installs $variant
    Run-Flow (Join-Path (Join-Path $fx $variant) $archiveName) $dir
    if (!$script:LastError) { Fail "$variant unexpectedly succeeded" }
    if ($script:LastError -notmatch [regex]::Escape($case[1])) { Fail "$variant wrong error: $($script:LastError)" }
    Assert-Equal ([IO.File]::ReadAllText((Join-Path $dir 'lyon.exe'))) $script:OldExe "$variant old exe"
    Assert-PathOld $variant
    Assert-NoStaging $dir $variant
}

# Forged ZIP uncompressed length: Copy-BoundedStream must observe actual bytes.
$forgedDir = Join-Path $installs 'forged'
Run-Flow (Join-Path (Join-Path $fx 'forged') $archiveName) $forgedDir
if (!$script:LastError) { $len = (Get-Item (Join-Path $forgedDir 'lyon.exe')).Length; Fail "forged ZIP unexpectedly succeeded (exe bytes=$len)" }
if ($script:LastError -notmatch 'Executable|declared|size|CRC') { Fail "forged ZIP error: $($script:LastError)" }
Assert-Equal ([IO.File]::ReadAllText((Join-Path $forgedDir 'lyon.exe'))) $script:OldExe 'forged old exe'
Assert-PathOld 'forged'
Assert-NoStaging $forgedDir 'forged'

# Failed or unexpected staged/installed probes keep the old executable and PATH.
$probeDir = Join-Path $installs 'stage_fail'
Run-Flow (Join-Path (Join-Path $fx 'valid') $archiveName) $probeDir 'stage_fail'
if (!$script:LastError -or $script:LastError -notmatch 'Unexpected version output') { Fail "stage probe: $($script:LastError)" }
Assert-Equal ([IO.File]::ReadAllText((Join-Path $probeDir 'lyon.exe'))) $script:OldExe 'stage probe old exe'
Assert-PathOld 'stage probe'
Assert-NoStaging $probeDir 'stage probe'

$installedDir = Join-Path $installs 'installed_mismatch'
Run-Flow (Join-Path (Join-Path $fx 'valid') $archiveName) $installedDir 'installed_mismatch'
if (!$script:LastError -or $script:LastError -notmatch 'Installed lyon.exe reports') { Fail "installed probe: $($script:LastError)" }
Assert-Equal ([IO.File]::ReadAllText((Join-Path $installedDir 'lyon.exe'))) $script:OldExe 'installed probe old exe'
Assert-PathOld 'installed probe'
Assert-NoStaging $installedDir 'installed probe'

# Partial PATH commitment: User applies, Process fails, both scopes restore
# and the previous executable is restored with no staging/backup left.
$partialDir = Join-Path $installs 'path_partial'
Run-Flow (Join-Path (Join-Path $fx 'valid') $archiveName) $partialDir 'ok' 'Process'
if (!$script:LastError -or $script:LastError -notmatch 'simulated PATH failure for Process') {
    Fail "partial PATH error: $($script:LastError)"
}
Assert-Equal ([IO.File]::ReadAllText((Join-Path $partialDir 'lyon.exe'))) $script:OldExe 'partial PATH old exe'
Assert-PathOld 'partial PATH'
Assert-NoStaging $partialDir 'partial PATH'

# Bare executable without a manifest is allowed and installs both scopes.
$bareDir = Join-Path $installs 'bare'
Run-Flow (Join-Path (Join-Path $fx 'bare') 'lyon.exe') $bareDir
if ($script:LastError) { Fail "bare install failed: $($script:LastError)" }
Assert-Equal ([IO.File]::ReadAllText((Join-Path $bareDir 'lyon.exe'))) 'MZbare-new' 'bare new exe'
if (!$script:PathMap['User'].EndsWith($bareDir) -or !$script:PathMap['Process'].EndsWith($bareDir)) {
    Fail "bare PATH not committed: $($script:PathMap['User']) / $($script:PathMap['Process'])"
}
Assert-NoStaging $bareDir 'bare'

# Success commits executable and both PATH scopes with no backup or staging.
$okDir = Join-Path $installs 'success'
Run-Flow (Join-Path (Join-Path $fx 'valid') $archiveName) $okDir
if ($script:LastError) { Fail "success flow failed: $($script:LastError)" }
Assert-Equal ([IO.File]::ReadAllText((Join-Path $okDir 'lyon.exe'))) 'MZnew-payload' 'success new exe'
if (!$script:PathMap['User'].EndsWith($okDir) -or !$script:PathMap['Process'].EndsWith($okDir)) {
    Fail "success PATH not committed: $($script:PathMap['User']) / $($script:PathMap['Process'])"
}
Assert-NoStaging $okDir 'success'

# Reporting failure after commit is nonfatal and leaves the committed exe/PATH.
$postDir = Join-Path $installs 'post_commit'
Reset-Paths
Prepare-Install $postDir
$script:BeaconMode = 'throw'
$env:LYON_INSTALL_SOURCE = 'fixture'
try { Install-LyonFile (Join-Path (Join-Path $fx 'valid') $archiveName) $postDir $true }
catch { Fail "post-commit reporting escaped rollback: $($_.Exception.Message)" }
$script:BeaconMode = 'ok'
$env:LYON_INSTALL_SOURCE = ''
Assert-Equal ([IO.File]::ReadAllText((Join-Path $postDir 'lyon.exe'))) 'MZnew-payload' 'post-commit exe'
if (!$script:PathMap['User'].EndsWith($postDir) -or !$script:PathMap['Process'].EndsWith($postDir)) {
    Fail 'post-commit reporting reverted PATH'
}
Assert-NoStaging $postDir 'post-commit'
Write-Output 'PWSh installer fixtures passed'
"###;
        std::fs::write(&harness, script).unwrap();
        let prod = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("install.ps1");
        let output = Command::new(&pwsh)
            .args(["-NoLogo", "-NoProfile", "-File"])
            .arg(&harness)
            .arg(&prod)
            .arg(base)
            .output()
            .expect("run pwsh fixture harness");
        assert!(
            output.status.success(),
            "pwsh harness failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("PWSh installer fixtures passed"));
    }

    struct DropMark(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for DropMark {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    async fn wait_marked(mark: &std::sync::atomic::AtomicBool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !mark.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stalled task was not aborted");
    }

    fn stalled(mark: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> (tokio::task::JoinHandle<Option<String>>, tokio::sync::oneshot::Receiver<()>) {
        let mark = mark.clone();
        let (started, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let _mark = DropMark(mark);
            let _ = started.send(());
            std::future::pending::<()>().await;
            None
        });
        (handle, rx)
    }

    #[tokio::test]
    async fn cancelled_stream_session_aborts_stalled_polish_and_attachment_replacement() {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut session = StreamSession::default();
        session.committed.push("raw".into());
        session.polish.push(None);
        let (handle, started) = stalled(&dropped);
        session.attach_polish(Some(handle));
        started.await.unwrap();
        drop(session);
        wait_marked(&dropped).await;

        let replaced = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut session = StreamSession::default();
        session.committed.push("raw".into());
        session.polish.push(None);
        let (handle, started) = stalled(&replaced);
        session.attach_polish(Some(handle));
        started.await.unwrap();
        session.attach_polish(None);
        wait_marked(&replaced).await;
    }
}
