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
pub(crate) mod sherpa_launch;

#[cfg_attr(not(test), allow(unused_imports))]
pub use segments::{PAUSE_COMMIT_MS, PREVIEW_INTERVAL_MS};

#[cfg(any(windows, test))]
mod winmm_capture;

#[cfg(unix)]
mod platform_capture;

#[cfg(windows)]
#[path = "platform_capture_windows.rs"]
mod platform_capture;

#[cfg(windows)]
mod win_names;

#[cfg(test)]
mod tests;

mod part2;
#[allow(unused_imports)]
pub(crate) use part2::*;
mod part3;
#[allow(unused_imports)]
pub(crate) use part3::*;
mod part4;
#[allow(unused_imports)]
pub(crate) use part4::*;
mod part5;
#[allow(unused_imports)]
pub(crate) use part5::*;
mod part6;
#[allow(unused_imports)]
pub(crate) use part6::*;

pub const SAMPLE_RATE: u32 = 16_000;

/// Shared by the settings command and both PCM capture backends.
pub(crate) fn clamp_vad_ms(ms: u32) -> u32 { ms.clamp(600, 15_000) }

pub(crate) const CHANNELS: u16 = 1;

pub(crate) const BITS_PER_SAMPLE: u16 = 16;

pub(crate) const MAX_AUDIO_BYTES: usize = 20 * 1024 * 1024;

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
pub(crate) fn is_temp_fallback_dir(dir: &Path) -> bool {
    let set = |name: &str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
    let configured = set("LYON_VOICE_DIR") || set("XDG_DATA_HOME") || home_dir().is_some() || (cfg!(windows) && set("LOCALAPPDATA"));
    !configured && temp_parent_of(dir).is_some()
}

/// The user's home directory, or `None` when no home is configured. An empty
/// `HOME`/`USERPROFILE` is "no home", exactly like `install.sh`'s `-n "${HOME:-}"`
/// test: a blank value must not turn into a working-directory-relative voice root
/// (`.local/share/lyon/voice` below the cwd) that skips the ownership checks the
/// per-user temp fallback goes through.
pub(crate) fn home_dir() -> Option<std::ffi::OsString> {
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
pub(crate) fn voice_data_dir_default() -> PathBuf {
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
pub(crate) fn gid_is_exclusively_ours(gid: u32) -> bool {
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
pub(crate) fn group_exclusive_to(uid: u32, gid: u32, passwd: &str, group: &str) -> bool {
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
pub(crate) fn external_url(raw: &str) -> Option<String> {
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
pub(crate) fn resolve_external_profile(spec: &str, metadata_only: bool) -> std::result::Result<Model, String> {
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
