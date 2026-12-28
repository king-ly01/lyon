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
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

mod segments;

pub const SAMPLE_RATE: u32 = 16_000;

/// Shared by the settings command and both PCM capture backends.
pub(crate) fn clamp_vad_ms(ms: u32) -> u32 { ms.clamp(600, 15_000) }
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const MAX_AUDIO_BYTES: usize = 20 * 1024 * 1024;
const DEFAULT_STT_FALLBACKS: &[&str] =
    &["gpt-4o-transcribe", "whisper-large-v3-turbo", "whisper-1"];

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
}

pub const NATIVE_MODELS: &[NativeModelSpec] = &[
    NativeModelSpec {
        id: "sensevoice-small",
        label: "SenseVoice-Small-INT8（默认原生小模型 · 中/英/日/韩/粤 + 中英混说 + 70ms 极速）",
        size_mb: 156,
        archive_name: "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2",
        extracted_dir: "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17",
        kind: "sensevoice",
    },
    NativeModelSpec {
        id: "whisper-base",
        label: "Whisper-Base-INT8（99+ 全球多国语言轻量离线模型）",
        size_mb: 198,
        archive_name: "sherpa-onnx-whisper-base.tar.bz2",
        extracted_dir: "sherpa-onnx-whisper-base",
        kind: "whisper",
    },
    NativeModelSpec {
        id: "whisper-turbo",
        label: "Whisper-Large-V3-Turbo-INT8（99+ 全球多国语言旗舰离线模型）",
        size_mb: 538,
        archive_name: "sherpa-onnx-whisper-turbo.tar.bz2",
        extracted_dir: "sherpa-onnx-whisper-turbo",
        kind: "whisper",
    },
];

pub fn find_native_spec(id: &str) -> Option<&'static NativeModelSpec> {
    NATIVE_MODELS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(id.trim()))
}

pub fn voice_data_dir() -> PathBuf {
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
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("lyon")
            .join("voice");
    }
    std::env::temp_dir().join("lyon-voice")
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VoiceConfig {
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
    /// False (default) = insert into prompt box for review; True = send immediately after recognition.
    pub autosend: bool,
    /// Local fallback engine: "auto" | "native" | "whisper-cli" | "http".
    pub local_engine: String,
    /// Optional local model file/dir path (e.g. ggml-small-q5_1.bin).
    pub local_model_path: String,
    /// Optional local HTTP STT URL.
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
            source: String::new(),
            backend: "auto".into(),
            external_profile: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            model: "gpt-4o-transcribe".into(),
            language: "auto".into(),
            translate_to: String::new(),
            vad_auto_stop: true,
            vad_silence_ms: 3200,
            max_duration_secs: 60,
            polish: false,
            autosend: false,
            local_engine: "auto".into(),
            local_model_path: String::new(),
            local_http_url: String::new(),
            native_model: "sensevoice-small".into(),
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
        let mut cfg = config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<VoiceConfig>(&s).ok())
            .unwrap_or_default();
        if let Ok(v) = std::env::var("LYON_VOICE_BACKEND")
            && !v.trim().is_empty()
        {
            cfg.backend = v.trim().to_ascii_lowercase();
        }
        if let Ok(v) = std::env::var("LYON_VOICE_URL")
            && !v.trim().is_empty()
        {
            cfg.base_url = v.trim().to_owned();
        }
        if let Ok(v) = std::env::var("LYON_VOICE_KEY")
            && !v.trim().is_empty()
        {
            cfg.api_key = v.trim().to_owned();
        }
        if let Ok(v) = std::env::var("LYON_VOICE_MODEL")
            && !v.trim().is_empty()
        {
            cfg.model = v.trim().to_owned();
        }
        if let Ok(v) = std::env::var("LYON_VOICE_LANG")
            && !v.trim().is_empty()
        {
            cfg.language = normalize_language(&v);
        }
        cfg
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
        !self.base_url.trim().is_empty()
            || (self.source.eq_ignore_ascii_case("external")
                && !self.external_profile.trim().is_empty())
    }

    pub fn needs_initial_setup(&self) -> bool {
        self.source.trim().is_empty() && self.base_url.trim().is_empty()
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
/// profile as fallbacks.
pub(crate) fn voice_resolve_external_route(spec: &str) -> std::result::Result<Model, String> {
    resolve_external_profile(spec, false)
}

/// Whether the configured local speech-to-text route can run capture:
/// native sherpa assets, an explicit local HTTP STT endpoint, or a configured
/// whisper-cli model file, matching [`try_local_stt`]'s routing.
fn executable_in_path(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let names = if cfg!(windows) {
        vec![bin.to_owned(), format!("{bin}.exe")]
    } else {
        vec![bin.to_owned()]
    };
    std::env::split_paths(&path).any(|dir| {
        names.iter().any(|name| {
            let candidate = dir.join(name);
            let Ok(meta) = std::fs::metadata(&candidate) else {
                return false;
            };
            if !meta.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 == 0 {
                    return false;
                }
            }
            true
        })
    })
}

pub(crate) fn voice_local_capture_ready(cfg: &VoiceConfig) -> bool {
    let engine = cfg.local_engine.trim().to_ascii_lowercase();
    let native = || {
        sherpa_bin_path().is_some()
            && native_model_dir(preferred_native_model_id(cfg)).is_some()
    };
    let http = || external_url(&cfg.local_http_url).is_some();
    let whisper_cli = || {
        !cfg.local_model_path.trim().is_empty()
            && Path::new(cfg.local_model_path.trim()).is_file()
            && executable_in_path("whisper-cli")
    };
    match engine.as_str() {
        "native" | "sherpa-onnx" => native(),
        "http" => http(),
        "whisper-cli" => whisper_cli(),
        "auto" => native() || http() || whisper_cli(),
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
    preview: Mutex<segments::PreviewCursor>,
    stop_flag: Arc<AtomicBool>,
    cancel_flag: Arc<AtomicBool>,
    vad_done: Arc<AtomicBool>,
    speech_detected: Arc<AtomicBool>,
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
        let speech_detected = Arc::new(AtomicBool::new(false));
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
            .ok_or_else(|| platform_capture::missing_capture_help())?;

        let s_stop = stop_flag.clone();
        let s_cancel = cancel_flag.clone();
        let s_vad = vad_done.clone();
        let s_speech = speech_detected.clone();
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
                    s_speech,
                    s_level,
                    s_elapsed,
                    s_buf,
                    vad_auto,
                    vad_silence_ms,
                    max_ms,
                ) {
                    if let Ok(mut guard) = s_err.lock() {
                        *guard = Some(e.to_string());
                    }
                }
            })?;

        Ok(Self {
            preview: Mutex::default(),
            stop_flag,
            cancel_flag,
            vad_done,
            speech_detected,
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

    pub fn has_speech(&self) -> bool {
        self.speech_detected.load(Ordering::Relaxed)
    }

    /// Copies complete frames only once per new speech interval, without draining the recording.
    pub fn snapshot_pcm(&self, max_samples: usize) -> Vec<i16> {
        let Ok(guard) = self.samples.lock() else {
            return Vec::new();
        };
        let Ok(mut cursor) = self.preview.lock() else { return Vec::new(); };
        cursor.next(&guard, max_samples).unwrap_or_default().to_vec()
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
            .chunks_exact(2)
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
        speech_detected: Arc<AtomicBool>,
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
                    let mut chunk = Vec::with_capacity((n + 1) / 2);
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
                    if vad.heard_speech {
                        speech_detected.store(true, Ordering::Relaxed);
                    }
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
    use std::ffi::c_void;

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
    const WHDR_DONE: u32 = 0x0000_0001;
    const CALLBACK_NULL: u32 = 0;

    #[repr(C)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut WaveHdr,
        reserved: usize,
    }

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

    #[allow(clippy::too_many_arguments)]
    pub fn record_loop(
        _backend: &str,
        stop_flag: Arc<AtomicBool>,
        cancel_flag: Arc<AtomicBool>,
        vad_done: Arc<AtomicBool>,
        speech_detected: Arc<AtomicBool>,
        level_milli: Arc<AtomicU32>,
        elapsed_ms: Arc<AtomicU32>,
        samples: Arc<Mutex<Vec<i16>>>,
        vad_auto: bool,
        vad_silence_ms: u32,
        max_ms: u32,
    ) -> Result<()> {
        let fmt = WaveFormatEx {
            w_format_tag: WAVE_FORMAT_PCM,
            n_channels: CHANNELS,
            n_samples_per_sec: SAMPLE_RATE,
            n_avg_bytes_per_sec: SAMPLE_RATE * u32::from(CHANNELS) * 2,
            n_block_align: CHANNELS * 2,
            w_bits_per_sample: BITS_PER_SAMPLE,
            cb_size: 0,
        };
        let mut hwi: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { waveInOpen(&mut hwi, WAVE_MAPPER, &fmt, 0, 0, CALLBACK_NULL) };
        if rc != 0 || hwi.is_null() {
            return Err(format!(
                "无法打开 Windows 麦克风（winmm 错误码 {rc}），请检查系统麦克风权限。"
            )
            .into());
        }

        // 4 rotating 50ms buffers = 800 samples = 1600 bytes each
        const BUF_COUNT: usize = 4;
        const BUF_BYTES: usize = 1600;
        let mut backing: Vec<Box<[u8; BUF_BYTES]>> =
            (0..BUF_COUNT).map(|_| Box::new([0u8; BUF_BYTES])).collect();
        let mut hdrs: Vec<Box<WaveHdr>> = backing
            .iter_mut()
            .map(|b| {
                Box::new(WaveHdr {
                    lp_data: b.as_mut_ptr(),
                    dw_buffer_length: BUF_BYTES as u32,
                    dw_bytes_recorded: 0,
                    dw_user: 0,
                    dw_flags: 0,
                    dw_loops: 0,
                    lp_next: std::ptr::null_mut(),
                    reserved: 0,
                })
            })
            .collect();

        let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
        for h in &mut hdrs {
            unsafe {
                let _ = waveInPrepareHeader(hwi, h.as_mut(), hdr_size);
                let _ = waveInAddBuffer(hwi, h.as_mut(), hdr_size);
            }
        }
        let start_rc = unsafe { waveInStart(hwi) };
        if start_rc != 0 {
            unsafe {
                let _ = waveInReset(hwi);
                for h in &mut hdrs {
                    let _ = waveInUnprepareHeader(hwi, h.as_mut(), hdr_size);
                }
                let _ = waveInClose(hwi);
            }
            return Err(format!("启动 Windows 麦克风失败（错误码 {start_rc}）。").into());
        }

        let started = Instant::now();
        let mut vad = VadTracker::new(vad_auto, vad_silence_ms);

        'outer: loop {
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
            let mut processed_any = false;
            for (idx, h) in hdrs.iter_mut().enumerate() {
                if (h.dw_flags & WHDR_DONE) != 0 {
                    processed_any = true;
                    let n = (h.dw_bytes_recorded as usize).min(BUF_BYTES);
                    let raw = &backing[idx][..n];
                    let mut chunk = Vec::with_capacity(n / 2);
                    for pair in raw.chunks_exact(2) {
                        chunk.push(i16::from_le_bytes([pair[0], pair[1]]));
                    }
                    let (rms, trigger) = vad.push(&chunk);
                    if vad.heard_speech {
                        speech_detected.store(true, Ordering::Relaxed);
                    }
                    level_milli.store((rms * 1000.0).min(1000.0) as u32, Ordering::Relaxed);
                    if !cancel_flag.load(Ordering::Relaxed)
                        && let Ok(mut guard) = samples.lock()
                    {
                        guard.extend_from_slice(&chunk);
                    }
                    h.dw_bytes_recorded = 0;
                    h.dw_flags &= !WHDR_DONE;
                    unsafe {
                        let _ = waveInAddBuffer(hwi, h.as_mut(), hdr_size);
                    }
                    if trigger {
                        vad_done.store(true, Ordering::Relaxed);
                        stop_flag.store(true, Ordering::SeqCst);
                        break 'outer;
                    }
                }
            }
            if !processed_any {
                std::thread::sleep(Duration::from_millis(12));
            }
        }

        unsafe {
            let _ = waveInReset(hwi);
            for h in &mut hdrs {
                let _ = waveInUnprepareHeader(hwi, h.as_mut(), hdr_size);
            }
            let _ = waveInClose(hwi);
        }
        Ok(())
    }
}

// ============================================================================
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

/// Pure-Rust zero-dependency `multipart/form-data` encoder for `/v1/audio/transcriptions`.
pub fn build_multipart_audio(
    boundary: &str,
    model: &str,
    filename: &str,
    mime: &str,
    audio_bytes: &[u8],
    language: Option<&str>,
    prompt: &str,
    response_format: &str,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(audio_bytes.len() + 1024);
    let mut push_field = |name: &str, val: &str| {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    };
    push_field("model", model);
    push_field("temperature", "0");
    if !response_format.is_empty() {
        push_field("response_format", response_format);
    }
    if let Some(lang) = language
        && !lang.is_empty()
    {
        push_field("language", lang);
    }
    if !prompt.is_empty() {
        push_field("prompt", prompt);
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(audio_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn parse_transcription_response(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let text = val["text"].as_str().unwrap_or_default().trim().to_owned();
        let lang = val["language"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !text.is_empty() {
            return Some((text, lang));
        }
    }
    Some((trimmed.to_owned(), String::new()))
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
    // Estimate WAV duration if RIFF/WAVE header present
    let est_ms = if data.len() > 44 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        let byte_rate = u32::from_le_bytes([data[28], data[29], data[30], data[31]]).max(1);
        let payload = (data.len() - 44) as u64;
        ((payload * 1000) / u64::from(byte_rate)) as u32
    } else {
        0
    };
    Ok((data, fname, mime, est_ms))
}

async fn try_openai_stt(
    client: &reqwest::Client,
    endpoint_url: &str,
    api_key: Option<&str>,
    models: &[String],
    filename: &str,
    mime: &str,
    audio_bytes: &[u8],
    language: Option<&str>,
    prompt: &str,
) -> Result<(String, String, String)> {
    let mut last_err = String::new();
    for model_id in models {
        let boundary = format!(
            "----LyonVoice{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(42)
        );
        // gpt-4o-transcribe prefers `json`, whisper-* supports `verbose_json` (returns detected language)
        let fmt = if model_id.contains("gpt-4o") {
            "json"
        } else {
            "verbose_json"
        };
        let body = build_multipart_audio(
            &boundary,
            model_id,
            filename,
            mime,
            audio_bytes,
            language,
            prompt,
            fmt,
        );
        let mut req = client
            .post(endpoint_url)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body);
        if let Some(key) = api_key
            && !key.is_empty()
        {
            req = req.bearer_auth(key);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    if let Some((text, lang)) = parse_transcription_response(&txt) {
                        return Ok((text, lang, format!("cloud:{model_id}")));
                    }
                    last_err = format!("{model_id}: 响应为空");
                    continue;
                }
                let snippet: String = txt.chars().take(180).collect();
                last_err = format!("{model_id} HTTP {}: {snippet}", status.as_u16());
                // Only fall back to next model if the server rejected the model or format (400/404/422)
                if !matches!(status.as_u16(), 400 | 404 | 422 | 501) {
                    break;
                }
            }
            Err(e) => {
                last_err = format!("{model_id}: {e}");
                break;
            }
        }
    }
    Err(last_err.into())
}

async fn try_multimodal_audio_stt(
    client: &reqwest::Client,
    active_model: &Model,
    audio_bytes: &[u8],
    mime: &str,
    cfg: &VoiceConfig,
    prompt: &str,
) -> Result<(String, String, String)> {
    let b64 = base64_encode(audio_bytes);
    let instruction = if !cfg.translate_to.trim().is_empty() {
        format!(
            "Transcribe the speech in this audio and translate it accurately into {}. Output ONLY the final text with no commentary. {}",
            cfg.translate_to.trim(),
            prompt
        )
    } else if normalize_language(&cfg.language) != "auto" {
        format!(
            "Transcribe the speech in this audio verbatim in language '{}'. Output ONLY the transcribed text with accurate punctuation and code identifiers, with no commentary. {}",
            normalize_language(&cfg.language),
            prompt
        )
    } else {
        format!(
            "Transcribe the speech in this audio verbatim in the exact spoken language(s), preserving any mixed-language code-switching and code identifiers. Output ONLY the transcribed text with no commentary. {}",
            prompt
        )
    };

    let base = active_model.base.as_str().trim_end_matches('/');
    // Gemini native generateContent with inlineData audio
    if active_model.api == crate::model::Api::Gemini
        || base.contains("generativelanguage.googleapis.com")
    {
        let url = format!("{base}/models/{}:generateContent", active_model.name);
        let payload = json!({
            "contents": [{
                "role": "user",
                "parts": [
                    { "text": instruction },
                    { "inlineData": { "mimeType": mime, "data": b64 } }
                ]
            }],
            "generationConfig": { "temperature": 0 }
        });
        let mut req = client.post(&url).json(&payload);
        if let Some(key) = active_model.key.as_deref()
            && !key.is_empty()
        {
            req = req.header("x-goog-api-key", key);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let val: Value = resp.json().await?;
        if !status.is_success() {
            return Err(format!("Gemini audio HTTP {}: {val}", status.as_u16()).into());
        }
        let text = val["candidates"][0]["content"]["parts"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !text.is_empty() {
            return Ok((
                text,
                String::new(),
                format!("multimodal:{}", active_model.name),
            ));
        }
        return Err("Gemini 音频返回空内容".into());
    }

    // OpenAI-compatible Chat Completions with `input_audio` (works on gpt-4o-audio / Qwen-Omni / Gemini OpenAI gateways)
    let fmt = if mime.contains("mp3") || mime.contains("mpeg") {
        "mp3"
    } else {
        "wav"
    };
    let url = format!("{base}/chat/completions");
    let payload = json!({
        "model": active_model.name,
        "temperature": 0,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": instruction },
                { "type": "input_audio", "input_audio": { "data": b64, "format": fmt } }
            ]
        }]
    });
    let mut req = client.post(&url).json(&payload);
    if let Some(key) = active_model.key.as_deref()
        && !key.is_empty()
    {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let val: Value = resp.json().await?;
    if !status.is_success() {
        return Err(format!("multimodal audio HTTP {}", status.as_u16()).into());
    }
    let text = val["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if text.is_empty() {
        return Err("多模态音频识别返回空内容".into());
    }
    Ok((
        text,
        String::new(),
        format!("multimodal:{}", active_model.name),
    ))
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
            "sherpa-onnx-v2.0.4-linux-aarch64-shared-no-tts.tar.bz2",
            "sherpa-onnx-v2.0.4-linux-aarch64-shared-no-tts",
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

pub fn sherpa_bin_path() -> Option<(PathBuf, PathBuf)> {
    sherpa_bin_in(&voice_data_dir().join("runtime"))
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
/// platform's libraries is not installed.
fn runtime_complete_for(dir: &Path, host: Host) -> bool {
    if !nonempty_file(&dir.join("bin").join(host.exe())) {
        return false;
    }
    if host == Host::Windows {
        // The loader takes bin/onnxruntime.dll from the executable's own directory
        // before anything on PATH, so a copy that is present but empty shadows a
        // valid lib/onnxruntime.dll: lib is only accepted when bin has no copy.
        let beside = dir.join("bin").join("onnxruntime.dll");
        return if std::fs::symlink_metadata(&beside).is_ok() {
            nonempty_file(&beside)
        } else {
            nonempty_file(&dir.join("lib").join("onnxruntime.dll"))
        };
    }
    [dir.join("bin"), dir.join("lib")]
        .iter()
        .any(|place| host.has_dependencies(place))
}

/// `path` is a file with bytes in it.
fn nonempty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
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
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
        })
}

pub fn native_model_dir(id: &str) -> Option<PathBuf> {
    let spec = find_native_spec(id)?;
    let models_root = voice_data_dir().join("models");
    for cand in [
        models_root.join(spec.id),
        models_root.join(spec.extracted_dir),
    ] {
        if cand.is_dir() && has_native_model_files(&cand, spec.kind) {
            return Some(cand);
        }
    }
    None
}

/// The SenseVoice model file in `dir`: the INT8 file when it has bytes, else the
/// FP one, else none. An empty file never wins, even next to a valid one.
pub(crate) fn sense_voice_model_file(dir: &Path) -> Option<PathBuf> {
    ["model.int8.onnx", "model.onnx"]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|path| nonempty_file(path))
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
        .find(|dir| dir.is_dir() && has_native_model_files(dir, spec.kind))
}

/// Chooses the best native model id for the user's configured language (1A strategy):
/// SenseVoice-Small-INT8 for auto/zh/zh-TW/yue/en/ja/ko; Whisper-Base/Turbo for other 99+ languages.
pub fn preferred_native_model_id(cfg: &VoiceConfig) -> &'static str {
    preferred_native_model_id_with(cfg, |id| native_model_dir(id).is_some())
}

/// The best native model id for the user's configured language (1A strategy):
/// SenseVoice-Small-INT8 for auto/zh/zh-TW/yue/en/ja/ko, Whisper-Base/Turbo for
/// other 99+ languages. An explicit choice that supports the language is kept
/// even while it is not installed yet, so the selected and the effective model
/// agree; otherwise an installed Whisper Turbo wins over Base.
fn preferred_native_model_id_with(
    cfg: &VoiceConfig,
    installed: impl Fn(&str) -> bool,
) -> &'static str {
    let lang = normalize_language(&cfg.language);
    let sensevoice_supported = matches!(
        lang.as_str(),
        "auto" | "zh" | "zh-TW" | "yue" | "en" | "ja" | "ko"
    );
    let selected = find_native_spec(&cfg.native_model);
    if !sensevoice_supported {
        if let Some(spec) = selected
            && spec.kind == "whisper"
        {
            return spec.id;
        }
        if installed("whisper-turbo") {
            return "whisper-turbo";
        }
        return "whisper-base";
    }
    match selected {
        Some(spec) => spec.id,
        None => "sensevoice-small",
    }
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
}

const LIMITS: Limits = Limits {
    connect: CONNECT,
    stall: STALL,
    total: TOTAL,
    unpack: UNPACK,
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
        }
    }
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

/// A directory below `parent` that is removed when the guard is dropped.
struct Staging(PathBuf);

impl Staging {
    fn new(parent: &Path, what: &str) -> Staging {
        let path = parent.join(format!(
            ".lyon-voice-{what}-{}-{}",
            std::process::id(),
            crate::platform::serial()
        ));
        let _ = std::fs::create_dir_all(&path);
        Staging(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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
    let staging = Staging::new(parent, "gitee");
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

/// Unpacks the tar.bz2 at `archive` into the empty `into` with the system tar,
/// cut off after `limits.unpack`. Bytes that are not a bzip2 stream are refused first.
async fn unpack(archive: &Path, into: &Path, limits: Limits) -> Attempt<()> {
    let mut head = [0u8; 3];
    let mut file = std::fs::File::open(archive).map_err(|e| format!("无法读取下载的文件：{e}"))?;
    file.read_exact(&mut head)
        .map_err(|_| "收到的不是 tar.bz2 文件（可能是错误页或空文件）".to_owned())?;
    if &head != b"BZh" {
        return Err("收到的不是 tar.bz2 文件（可能是错误页）".to_owned());
    }
    let stderr = archive.with_extension("tar.stderr");
    let mut command = tokio::process::Command::new("tar");
    command.arg("-xjf").arg(archive).arg("-C").arg(into);
    let status = run_bounded(
        &mut command,
        &stderr,
        limits.unpack,
        "解压原生语音包失败（需要系统 tar）",
    )
    .await
    .map_err(|reason| format!("解压原生语音包失败：{reason}"))?;
    if !status.success() {
        let said = last_stderr(&stderr).unwrap_or_else(|| "没有输出".to_owned());
        return Err(format!("解压原生语音包失败：{said}"));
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

/// The same for a guard being dropped, which cannot wait on the runtime.
fn rename_retry_blocking(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..RENAME_TRIES {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => last = Some(error),
        }
        if attempt + 1 < RENAME_TRIES {
            std::thread::sleep(Duration::from_millis(20 * (attempt as u64 + 1)));
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// What stood at a publication target — a directory, a regular file or a
/// symlink — moved out of the way. It goes back where it was when the guard is
/// dropped unless the publication committed, so a publication that fails or is
/// cancelled while retrying leaves neither the target missing nor the old
/// target under an `.unusable` name.
struct Aside {
    target: PathBuf,
    path: PathBuf,
    moved: bool,
}

impl Aside {
    /// A new sibling name for the old target, on the same filesystem.
    fn name_for(target: &Path) -> PathBuf {
        target.with_extension(format!(
            "unusable-{}-{}",
            std::process::id(),
            crate::platform::serial()
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// The old target has been moved to [`Aside::path`]; from here on it must
    /// be put back or deleted with [`Aside::commit`].
    fn moved(&mut self) {
        self.moved = true;
    }

    /// Puts the old target back where it was.
    fn restore(&mut self) -> std::io::Result<()> {
        if !self.moved {
            return Ok(());
        }
        rename_retry_blocking(&self.path, &self.target)?;
        self.moved = false;
        Ok(())
    }

    /// Deletes the old target — regular file, symlink or directory — now that
    /// the new one is in place. A symlink is removed itself, never followed.
    fn commit(&mut self) {
        if self.moved {
            let _ = remove_path(&self.path);
            self.moved = false;
        }
    }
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

impl Drop for Aside {
    fn drop(&mut self) {
        if self.moved {
            let _ = self.restore();
        }
    }
}

/// Moves `from` onto `to`. What already stands at `to` — a directory, a regular
/// file or a symlink — is moved aside first; if the move fails or the task is
/// cancelled before the new directory is in place, the guard puts the old one
/// back, and once it is in place the old one is deleted, so no `.unusable` name
/// stays behind either way. The caller only installs what it found unusable.
async fn replace_directory(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut old = None;
    if destination_present(to)? {
        let mut aside = Aside {
            target: to.to_path_buf(),
            path: Aside::name_for(to),
            moved: false,
        };
        rename_retry(to, aside.path()).await?;
        aside.moved();
        old = Some(aside);
    }
    match rename_retry(from, to).await {
        Ok(()) => {
            if let Some(old) = &mut old {
                old.commit();
            }
            Ok(())
        }
        Err(error) => {
            if let Some(old) = &mut old {
                let _ = old.restore();
            }
            Err(error)
        }
    }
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
    let staging = Staging::new(&plan.root, "staging");
    let archive = staging.path().join("download.tar.bz2");
    fetcher.fetch(source, &plan.archive, &archive).await?;
    let unpacked = staging.path().join("unpacked");
    std::fs::create_dir_all(&unpacked).map_err(|e| format!("无法创建临时目录：{e}"))?;
    unpack(&archive, &unpacked, limits).await?;
    let found = plan
        .payload
        .recognize(&unpacked)
        .ok_or_else(|| format!("包里没有完整的 {}（文件缺失或为空）", plan.payload.noun()))?;
    let name = plan
        .payload
        .install_as(&found)
        .filter(|name| !name.is_empty())
        .ok_or("包里的目录没有名字")?;
    let target = plan.root.join(&name);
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
pub async fn ensure_native_model_installed(model_id: &str) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let spec = find_native_spec(model_id).ok_or_else(|| {
        format!(
            "未知原生语音模型：{model_id}（可选：sensevoice-small | whisper-base | whisper-turbo）"
        )
    })?;
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT)
        .user_agent("Lyon-Voice/0.38.1")
        .build()?;
    let network = Network {
        client: &client,
        limits: LIMITS,
    };
    let settings = settings();
    let region = region();

    let (bin, lib) = if let Some(pair) = sherpa_bin_path() {
        pair
    } else {
        let (archive, _dir) = runtime_archive_for_host().ok_or(
            "当前系统架构暂未提供预编译 sherpa-onnx 运行时，请通过 `/connect` 接入外部模型后再在 `/voice model` 选用。",
        )?;
        let plan = Plan::runtime(
            archive,
            &settings,
            region,
            &voice_data_dir().join("runtime"),
        );
        install(&plan, &network, LIMITS).await?;
        sherpa_bin_path()
            .ok_or("已解压运行时但未找到完整的 sherpa-onnx-offline（可执行文件或共享库缺失）")?
    };

    let model_dir = if let Some(d) = native_model_dir(spec.id) {
        d
    } else {
        let plan = Plan::model(spec, &settings, region, &voice_data_dir().join("models"));
        install(&plan, &network, LIMITS).await?;
        native_model_dir(spec.id)
            .ok_or_else(|| format!("已解压模型包但未找到完整的 {} 模型文件", spec.id))?
    };

    Ok((bin, lib, model_dir))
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

async fn try_sherpa_native_stt(
    cfg: &VoiceConfig,
    audio_bytes: &[u8],
    language: Option<&str>,
    allow_install: bool,
) -> Result<(String, String, String)> {
    let model_id = preferred_native_model_id(cfg);
    let spec = find_native_spec(model_id).unwrap();
    let (bin, lib, model_dir) = if allow_install {
        ensure_native_model_installed(model_id).await?
    } else {
        let (bin, lib) = sherpa_bin_path()
            .ok_or("本地原生语音模型未安装：缺少 sherpa-onnx 运行时（录音不会自动下载）")?;
        let model_dir = native_model_dir(model_id)
            .ok_or_else(|| format!("本地原生语音模型 {model_id} 未安装（录音不会自动下载）"))?;
        (bin, lib, model_dir)
    };

    let tmp_wav = std::env::temp_dir().join(format!(
        "lyon-native-voice-{}-{}.wav",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    std::fs::write(&tmp_wav, audio_bytes)?;

    let mut cmd = tokio::process::Command::new(&bin);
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
            let existing = std::env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{};{existing}", lib.display()));
        }
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2)
        .to_string();
    cmd.arg(format!("--num-threads={threads}"));

    if spec.kind == "sensevoice" {
        let model_file = sense_voice_model_file(&model_dir).ok_or("未找到 SenseVoice 模型文件")?;
        let tokens_file =
            sense_voice_tokens_file(&model_dir).ok_or("未找到 SenseVoice tokens.txt")?;
        let sv_lang = match normalize_language(&cfg.language).as_str() {
            "zh" | "zh-TW" => "zh",
            "en" => "en",
            "ja" => "ja",
            "ko" => "ko",
            "yue" => "yue",
            _ => "auto",
        };
        cmd.arg(format!("--sense-voice-model={}", model_file.display()))
            .arg(format!("--tokens={}", tokens_file.display()))
            .arg(format!("--sense-voice-language={sv_lang}"))
            .arg("--sense-voice-use-itn=true");
    } else {
        let (enc, dec, tok) = whisper_model_files(&model_dir)
            .ok_or("未找到 Whisper encoder.onnx / decoder.onnx / tokens.txt")?;
        cmd.arg(format!("--whisper-encoder={}", enc.display()))
            .arg(format!("--whisper-decoder={}", dec.display()))
            .arg(format!("--tokens={}", tok.display()));
        if let Some(l) = language {
            cmd.arg(format!("--whisper-language={l}"));
        }
        if cfg.translate_to.trim().eq_ignore_ascii_case("en") {
            cmd.arg("--whisper-task=translate");
        }
    }
    cmd.arg(&tmp_wav);

    let out = cmd.output().await;
    let _ = std::fs::remove_file(&tmp_wav);
    let o = out.map_err(|e| format!("启动原生离线语音引擎失败：{e}"))?;
    let stdout = String::from_utf8_lossy(&o.stdout);
    let stderr = String::from_utf8_lossy(&o.stderr);
    if let Some((text, lang)) = parse_sherpa_output(&stdout, &stderr) {
        return Ok((text, lang, format!("native:{model_id}")));
    }
    let snippet: String = stderr.lines().rev().take(3).collect::<Vec<_>>().join(" | ");
    Err(format!("原生离线语音模型识别失败（{model_id}）：{snippet}").into())
}

async fn try_local_stt(
    client: &reqwest::Client,
    cfg: &VoiceConfig,
    audio_bytes: &[u8],
    filename: &str,
    mime: &str,
    language: Option<&str>,
    prompt: &str,
    allow_install: bool,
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
                    try_sherpa_native_stt(cfg, &encode_wav(part, rate), language, false).await
                }).await;
            }
            if warm && let Ok(res) = crate::voice_daemon::transcribe_pcm_warm(&pcm, rate, cfg).await {
                return Ok(res);
            }
        }
        match try_sherpa_native_stt(cfg, audio_bytes, language, false).await {
            Ok(res) => return Ok(res),
            Err(e) if native_explicit => return Err(e),
            Err(_) => {}
        }
    }

    // 2. Local OpenAI-compatible HTTP STT server (only when explicitly configured by user)
    //    A working configured HTTP route runs before any missing-native provisioning.
    if !cfg.local_http_url.trim().is_empty() && matches!(local_engine.as_str(), "auto" | "http")
    {
        let local_models = vec!["whisper-1".to_owned(), "whisper-large-v3-turbo".to_owned()];
        if let Ok(res) = try_openai_stt(
            client,
            cfg.local_http_url.trim(),
            None,
            &local_models,
            filename,
            mime,
            audio_bytes,
            language,
            prompt,
        )
        .await
        {
            return Ok((res.0, res.1, "local-http".into()));
        }
    }

    // 3. Explicit audio files (never microphone capture) may provision a missing native model.
    if allow_install && native_mode && !native_ready {
        match try_sherpa_native_stt(cfg, audio_bytes, language, true).await {
            Ok(res) => return Ok(res),
            Err(e) if native_explicit => return Err(e),
            Err(_) => {}
        }
    }

    // 4. Local whisper-cli binary if installed and configured
    if matches!(local_engine.as_str(), "auto" | "whisper-cli")
        && !cfg.local_model_path.trim().is_empty()
        && Path::new(cfg.local_model_path.trim()).is_file()
        && executable_in_path("whisper-cli")
    {
        let tmp = std::env::temp_dir().join(format!("lyon-voice-{}.wav", std::process::id()));
        std::fs::write(&tmp, audio_bytes)?;
        let mut cmd = tokio::process::Command::new("whisper-cli");
        cmd.args(["-m", cfg.local_model_path.trim(), "-f"])
            .arg(&tmp)
            .args(["--no-timestamps", "--prompt", prompt]);
        if let Some(lang) = language {
            cmd.args(["-l", lang]);
        } else {
            cmd.args(["-l", "auto"]);
        }
        let out = cmd.output().await;
        let _ = std::fs::remove_file(&tmp);
        if let Ok(o) = out
            && o.status.success()
        {
            let text = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            if !text.is_empty() {
                return Ok((
                    text,
                    language.unwrap_or("auto").to_owned(),
                    "local:whisper-cli".into(),
                ));
            }
        }
    }

    Err("原生本地语音模型未就绪，请运行 `/voice setup` 安装默认小模型，或运行 `/voice connect` 接入外部语音模型。".into())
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
        false,
    )
    .await
}

/// Full transcription pipeline from arbitrary audio bytes (`.wav/.mp3/.m4a/.ogg/.flac/.webm`).
/// Explicit audio files may provision a missing native model; microphone capture goes
/// through [`transcribe_pcm`], which never downloads during recording.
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
        true,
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
    allow_install: bool,
) -> Result<TranscriptionResult> {
    let started = Instant::now();
    let prompt_vocab = build_stt_prompt(workspace, cfg);
    let lang_param = iso639_param(&cfg.language);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let mut errors: Vec<String> = Vec::new();
    let mut raw_result: Option<(String, String, String)> = None;

    let backend_mode = if cfg.source.eq_ignore_ascii_case("local") && cfg.backend == "auto" {
        "local".to_owned()
    } else {
        cfg.backend.trim().to_ascii_lowercase()
    };

    // Resolve the explicitly selected external route strictly: a valid custom
    // http(s) URL, or an exact saved `/connect` profile/model. A stale route
    // fails closed instead of being reinterpreted through the chat default.
    let mut resolved_ext_model: Option<Model> = None;
    let mut external_base: Option<String> = None;
    let mut external_key: Option<String> = None;
    let mut external_model_id = String::new();
    let external_active = matches!(
        backend_mode.as_str(),
        "auto" | "external" | "openai" | "custom"
    );
    if external_active {
        if !cfg.base_url.trim().is_empty() {
            let raw = cfg.base_url.trim();
            let Some(base) = external_url(raw) else {
                return Err(format!(
                    "外部语音地址无效（{}）。请修正 LYON_VOICE_URL 或运行 `/voice model` 重新配置。",
                    redact(raw)
                )
                .into());
            };
            external_base = Some(base);
            external_key = cfg.resolved_api_key();
            external_model_id = cfg.model.trim().to_owned();
        } else if cfg.source.eq_ignore_ascii_case("external") {
            let spec = cfg.external_profile.trim();
            if spec.is_empty() {
                return Err(
                    "外部语音模型未配置（缺少 /connect 配置或自定义地址）。请运行 `/voice model` 重新选择。"
                        .into(),
                );
            }
            let model = resolve_external_profile(spec, false).map_err(|e| {
                format!(
                    "解析 /connect 外部语音模型({spec})失败: {e}。请运行 `/voice model` 重新选择外部语音模型。"
                )
            })?;
            external_base = Some(model.base.as_str().trim_end_matches('/').to_owned());
            external_key = model.key.clone();
            external_model_id = model.name.clone();
            resolved_ext_model = Some(model);
        }
    }

    let mut stt_models: Vec<String> = Vec::new();
    if !external_model_id.is_empty() {
        stt_models.push(external_model_id);
    }
    if !cfg.model.trim().is_empty() && !stt_models.iter().any(|m| m == cfg.model.trim()) {
        stt_models.push(cfg.model.trim().to_owned());
    }
    for &fb in DEFAULT_STT_FALLBACKS {
        if !stt_models.iter().any(|m| m == fb) {
            stt_models.push(fb.to_owned());
        }
    }

    // Route 1: User-selected external `/connect` model via `/v1/audio/transcriptions`
    if matches!(
        backend_mode.as_str(),
        "auto" | "external" | "openai" | "custom"
    ) && let Some(ref base) = external_base
    {
        let endpoint =
            if base.ends_with("/audio/transcriptions") || base.ends_with("/audio/translations") {
                base.clone()
            } else if cfg.translate_to.trim().eq_ignore_ascii_case("en") {
                format!("{base}/audio/translations")
            } else {
                format!("{base}/audio/transcriptions")
            };
        match try_openai_stt(
            &client,
            &endpoint,
            external_key.as_deref(),
            &stt_models,
            filename,
            mime,
            audio_bytes,
            lang_param.as_deref(),
            &prompt_vocab,
        )
        .await
        {
            Ok(res) => raw_result = Some(res),
            Err(e) => {
                // If user selected a multimodal `/connect` model (e.g. Gemini / gpt-4o-audio),
                // try multimodal audio on THAT explicitly selected external model before falling back to local!
                if let Some(ref ext_m) = resolved_ext_model
                    && let Ok(mres) = try_multimodal_audio_stt(
                        &client,
                        ext_m,
                        audio_bytes,
                        mime,
                        cfg,
                        &prompt_vocab,
                    )
                    .await
                {
                    raw_result = Some(mres);
                } else {
                    errors.push(format!("外部语音模型: {e}"));
                }
            }
        }
    }

    // Route 2: Explicit multimodal mode on active model
    if raw_result.is_none()
        && backend_mode == "multimodal"
        && let Some(m) = active_model
    {
        match try_multimodal_audio_stt(&client, m, audio_bytes, mime, cfg, &prompt_vocab).await {
            Ok(res) => raw_result = Some(res),
            Err(e) => errors.push(format!("多模态音频识别: {e}")),
        }
    }

    // Route 3: Native built-in compact offline model (default when source=local/unset, or automatic fallback when external fails)
    if raw_result.is_none() && matches!(backend_mode.as_str(), "auto" | "local" | "native") {
        match try_local_stt(
            &client,
            cfg,
            audio_bytes,
            filename,
            mime,
            lang_param.as_deref(),
            &prompt_vocab,
            allow_install,
        )
        .await
        {
            Ok(res) => raw_result = Some(res),
            Err(e) => errors.push(format!("原生本地小模型: {e}")),
        }
    }

    let (raw_text, detected_lang, backend_used) = raw_result.ok_or_else(|| {
        format!(
            "语音识别失败（{}）。请运行 `/voice model` 选择本地原生小模型或 `/connect` 已接入的外部语音模型。",
            errors.join("；")
        )
    })?;

    // Stage 5: Hallucination & silence-artifact guard + 0ms deterministic offline workspace term restorer
    let clean_raw = filter_hallucination(&raw_text)
        .ok_or("未检测到有效语音内容（已拦截静音幻觉），请靠近麦克风重试。")?;
    let clean = crate::voice_daemon::restore_workspace_terms(&clean_raw, workspace);

    // Stage 4: Optional semantic & code-term polish (or translation when target != en)
    let needs_polish = (cfg.polish
        || (!cfg.translate_to.trim().is_empty()
            && !cfg.translate_to.trim().eq_ignore_ascii_case("en")))
        && active_model.is_some();
    let (final_text, polished) = if needs_polish
        && let Some(m) = active_model
        && let Some(improved) = polish_transcript(&client, m, &clean, cfg, &prompt_vocab).await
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
    })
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
        format!("未安装（/voice model 选本地即可自动下载 {native_id}）")
    };
    let source_state =
        if cfg.source.eq_ignore_ascii_case("external") && !cfg.external_profile.is_empty() {
            format!("外部模型（来自 /connect: {}）", cfg.external_profile)
        } else if !cfg.base_url.trim().is_empty() {
            format!("外部端点 ({} · {})", cfg.base_url, cfg.model)
        } else if cfg.source.eq_ignore_ascii_case("local") {
            format!("本地原生小模型 ({native_id})")
        } else {
            "尚未选择（首次 /voice 或 /voice model 弹出选择）".into()
        };
    format!(
        "采集: {capture} · 当前语音源: {source_state} · 常驻热引擎: {} · 原生小模型: {native_state} · 语种: {} · 实时字幕: {} · 本地反射: {} · 语音播报: {} · 精校: {} · 自动发送: {}",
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
    fn multipart_builder_includes_model_prompt_optional_language_and_wav() {
        let wav = encode_wav(&[100, -100, 200], SAMPLE_RATE);
        let body = build_multipart_audio(
            "TESTBOUNDARY",
            "gpt-4o-transcribe",
            "speech.wav",
            "audio/wav",
            &wav,
            Some("ja"),
            "Vocabulary: Lyon, Rust.",
            "json",
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"model\"\r\n\r\ngpt-4o-transcribe"));
        assert!(text.contains("name=\"language\"\r\n\r\nja"));
        assert!(text.contains("name=\"prompt\"\r\n\r\nVocabulary: Lyon, Rust."));
        assert!(text.contains("filename=\"speech.wav\""));
        assert!(text.contains("RIFF"));

        let auto_body = build_multipart_audio(
            "TESTBOUNDARY",
            "gpt-4o-transcribe",
            "speech.wav",
            "audio/wav",
            &wav,
            None,
            "",
            "json",
        );
        let auto_text = String::from_utf8_lossy(&auto_body);
        assert!(!auto_text.contains("name=\"language\""));
    }

    #[test]
    fn preview_cancel_rerecord_and_finish_keep_the_full_recording() {
        let recorder = || LiveRecorder {
            preview: Mutex::default(), stop_flag: Arc::default(), cancel_flag: Arc::default(),
            vad_done: Arc::default(), speech_detected: Arc::default(), level_milli: Arc::default(),
            elapsed_ms: Arc::default(), samples: Arc::default(), error: Arc::default(),
            backend_name: "fixture".into(), handle: None,
        };
        let rate = SAMPLE_RATE as usize;
        let first = recorder();
        first.samples.lock().unwrap().resize(7840, 2000);
        assert_eq!(first.snapshot_pcm(8 * rate).len(), 7680);
        first.cancel();
        let rec = recorder();
        rec.samples.lock().unwrap().resize(7840, 2000);
        assert_eq!(rec.snapshot_pcm(8 * rate).len(), 7680);
        rec.samples.lock().unwrap().resize(8000, 0);
        // The voiced half-frame was not submitted before it was complete.
        assert_eq!(rec.snapshot_pcm(8 * rate).len(), 8000);
        rec.samples.lock().unwrap().resize(10 * rate, 2000);
        assert_eq!(rec.snapshot_pcm(8 * rate).len(), 8 * rate);
        for n in 1..=20 {
            rec.samples.lock().unwrap().resize(10 * rate + n * rate/2, 0);
            assert!(rec.snapshot_pcm(8 * rate).is_empty());
        }
        rec.samples.lock().unwrap().resize(21 * rate + 7, 2000);
        assert_eq!(rec.snapshot_pcm(8 * rate).len(), 8 * rate);
        let full = rec.samples.lock().unwrap().clone();
        assert_eq!(full.len(), 21 * rate + 7);
        assert_eq!(rec.finish().unwrap(), full);
    }

    #[tokio::test]
    async fn external_auto_receives_complete_minute_from_pcm_and_file() {
        use axum::{Router, routing::post};
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route("/v1/audio/transcriptions", post(move |body: axum::body::Bytes| {
            let tx = tx.clone();
            async move {
                tx.send(body).unwrap();
                axum::Json(json!({"text":"完整音频", "language":"zh"}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let cfg = VoiceConfig {
            backend: "auto".into(), base_url: format!("http://{addr}/v1"),
            api_key: "test".into(), model: "whisper-1".into(), polish: false,
            ..VoiceConfig::default()
        };
        let rate = SAMPLE_RATE as usize;
        let raw = synth_speech_with_silence()[rate..2*rate].repeat(60);
        let (conditioned, _) = condition_audio(raw.clone(), SAMPLE_RATE).unwrap();
        assert_eq!(conditioned.len(), 60 * rate);
        let file = encode_wav(&raw, SAMPLE_RATE);
        let pcm = encode_wav(&conditioned, SAMPLE_RATE);
        let a = transcribe_pcm(raw, &cfg, None, None).await.unwrap();
        let b = transcribe_audio_bytes(&file, "minute.wav", "audio/wav", 60000, &cfg, None, None).await.unwrap();
        for (result, name, data) in [(a, "speech.wav", pcm), (b, "minute.wav", file)] {
            assert_eq!(result.backend_used, "cloud:whisper-1");
            let body = rx.try_recv().unwrap();
            let start = body.windows(4).position(|w| w == b"RIFF").unwrap();
            assert!(String::from_utf8_lossy(&body[..start]).contains(name));
            assert!(body[start..].starts_with(&data));
            assert!(body[start+data.len()..].starts_with(b"\r\n--"));
        }
        assert!(rx.try_recv().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn end_to_end_mock_stt_with_fallback_and_polish() {
        use axum::{Router, routing::post};
        let app = Router::new()
            .route(
                "/v1/audio/transcriptions",
                post(|body: axum::body::Bytes| async move {
                    let s = String::from_utf8_lossy(&body);
                    // Simulate gateway rejecting gpt-4o-transcribe and succeeding on whisper-large-v3-turbo!
                    if s.contains("gpt-4o-transcribe") {
                        (
                            axum::http::StatusCode::NOT_FOUND,
                            axum::Json(json!({"error": {"message": "model not found"}})),
                        )
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({
                                "text": "帮我修一下 terminal 点 RS 的 bug",
                                "language": "zh"
                            })),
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
        let cfg = VoiceConfig {
            backend: "auto".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-test".into(),
            model: "gpt-4o-transcribe".into(),
            language: "auto".into(),
            polish: true,
            ..VoiceConfig::default()
        };
        let res = transcribe_pcm(synth_speech_with_silence(), &cfg, Some(&model), None)
            .await
            .expect("transcription should succeed via explicitly configured external STT + polish");
        assert_eq!(res.backend_used, "cloud:whisper-large-v3-turbo");
        assert_eq!(res.detected_language, "zh");
        assert_eq!(res.text, "帮我修一下 terminal.rs 的 bug");
        assert!(res.polished);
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
        }
    }

    fn whisper_plan(root: &Path, sources: Vec<Source>) -> Plan {
        Plan {
            archive: NATIVE_MODELS[1].archive_name.to_owned(),
            sources,
            payload: Payload::Model(&NATIVE_MODELS[1]),
            root: root.to_path_buf(),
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

    /// Whether the system `tar` can unpack bzip2 archives, as the installer needs.
    fn tar_handles_bzip2() -> bool {
        let probe = scratch("tar-probe");
        let src = probe.0.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f"), b"x").unwrap();
        std::process::Command::new("tar")
            .arg("-cjf")
            .arg(probe.0.join("p.tar.bz2"))
            .arg("-C")
            .arg(&src)
            .arg(".")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    fn git_works() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// A tar.bz2 fixture holding `files` at those relative paths, as the releases ship them.
    fn packed(files: &[(&str, &[u8])]) -> Vec<u8> {
        let work = scratch("pack");
        let src = work.0.join("src");
        std::fs::create_dir_all(&src).unwrap();
        for (name, bytes) in files {
            let path = src.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
        }
        let archive = work.0.join("fixture.tar.bz2");
        let made = std::process::Command::new("tar")
            .arg("-cjf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .output()
            .unwrap();
        assert!(
            made.status.success(),
            "tar -cjf: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        std::fs::read(&archive).unwrap()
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

    /// The Whisper model archive: encoder, decoder and tokens, all with bytes.
    fn whisper_archive() -> Vec<u8> {
        let dir = NATIVE_MODELS[1].extracted_dir;
        let encoder = format!("{dir}/base-encoder.int8.onnx");
        let decoder = format!("{dir}/base-decoder.int8.onnx");
        let tokens = format!("{dir}/base-tokens.txt");
        packed(&[
            (encoder.as_str(), b"encoder" as &[u8]),
            (decoder.as_str(), b"decoder" as &[u8]),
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
        let installed = install(&plan, &scripted, quick()).await.unwrap();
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
    async fn native_download_rejects_incomplete_whisper_payloads() {
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
        let dir = NATIVE_MODELS[1].extracted_dir;
        let enc = format!("{dir}/base-encoder.int8.onnx");
        let dec = format!("{dir}/base-decoder.int8.onnx");
        let tok = format!("{dir}/base-tokens.txt");
        let incomplete: Vec<(Vec<u8>, &str)> = vec![
            (
                packed(&[(enc.as_str(), b"encoder" as &[u8])]),
                "encoder alone",
            ),
            (
                packed(&[
                    (enc.as_str(), b"encoder" as &[u8]),
                    (dec.as_str(), b"decoder" as &[u8]),
                ]),
                "no tokens",
            ),
            (
                packed(&[
                    (enc.as_str(), b"encoder" as &[u8]),
                    (dec.as_str(), b"" as &[u8]),
                    (tok.as_str(), b"tokens" as &[u8]),
                ]),
                "empty decoder",
            ),
            (
                packed(&[
                    (enc.as_str(), b"encoder" as &[u8]),
                    (dec.as_str(), b"decoder" as &[u8]),
                    (tok.as_str(), b"" as &[u8]),
                ]),
                "empty tokens",
            ),
        ];
        for (bad, what) in incomplete {
            let root = scratch("whisper-incomplete");
            let scripted = Scripted::new([Reply::Serve(bad.clone())]);
            let plan = whisper_plan(&root.0, vec![Source::ProjectRelease]);
            let error = install(&plan, &scripted, quick())
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("包里没有完整的 whisper-base 模型"),
                "{what}: {error}"
            );
            assert_eq!(
                entries(&root.0),
                Vec::<String>::new(),
                "{what}: incomplete payload was promoted"
            );
            // The next source's complete Whisper model is installed instead.
            let root = scratch("whisper-incomplete-then-good");
            let scripted = Scripted::new([Reply::Serve(bad), Reply::Serve(whisper_archive())]);
            let plan = whisper_plan(&root.0, vec![Source::ProjectRelease, gitee()]);
            let installed = install(&plan, &scripted, quick()).await.unwrap();
            assert_eq!(scripted.called().len(), 2, "{what}");
            assert_eq!(installed, root.0.join("whisper-base"), "{what}");
            assert!(has_native_model_files(&installed, "whisper"), "{what}");
            assert_eq!(entries(&root.0), vec!["whisper-base".to_owned()], "{what}");
        }
    }

    #[tokio::test]
    async fn native_download_aborted_attempts_leave_no_staging() {
        if !git_works() || !tar_handles_bzip2() {
            eprintln!("skipping: git or tar with bzip2 is not installed");
            return;
        }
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

    #[test]
    fn native_download_model_selectors_ignore_empty_files() {
        // An empty INT8 file next to a valid FP one: the FP model is selected and counts as installed.
        let dir = scratch("select-sense");
        std::fs::write(dir.0.join("model.int8.onnx"), b"").unwrap();
        std::fs::write(dir.0.join("model.onnx"), b"fp").unwrap();
        assert_eq!(
            sense_voice_model_file(&dir.0),
            Some(dir.0.join("model.onnx"))
        );
        assert_eq!(sense_voice_tokens_file(&dir.0), None);
        assert!(!has_native_model_files(&dir.0, "sensevoice"));
        std::fs::write(dir.0.join("tokens.txt"), b"tokens").unwrap();
        assert!(has_native_model_files(&dir.0, "sensevoice"));
        assert_eq!(
            sense_voice_tokens_file(&dir.0),
            Some(dir.0.join("tokens.txt"))
        );
        std::fs::write(dir.0.join("model.int8.onnx"), b"int8").unwrap();
        assert_eq!(
            sense_voice_model_file(&dir.0),
            Some(dir.0.join("model.int8.onnx")),
            "a non-empty INT8 model still wins"
        );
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
    async fn native_download_publication_restores_the_old_target_when_cancelled_or_failed() {
        // The new directory cannot be renamed in, so the publication keeps retrying
        // with the old target already moved aside; an abort while it retries must put
        // the old target back and leave no `.unusable` directory.
        let root = scratch("publish-abort");
        let target = root.0.join("sensevoice-small");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old.onnx"), b"old").unwrap();
        let missing = root.0.join("missing-staging");
        let aborted = tokio::time::timeout(
            Duration::from_millis(80),
            replace_directory(&missing, &target),
        )
        .await;
        assert!(
            aborted.is_err(),
            "the failing rename retried past the abort"
        );
        assert_eq!(
            std::fs::read(target.join("old.onnx")).unwrap(),
            b"old",
            "the old target was not put back after the abort"
        );
        assert_eq!(
            entries(&root.0),
            vec!["sensevoice-small".to_owned()],
            "an .unusable directory stayed behind after the abort"
        );

        // The same when the retries run out and the publication reports the error.
        let root = scratch("publish-failed");
        let target = root.0.join("sensevoice-small");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old.onnx"), b"old").unwrap();
        let failed = replace_directory(&root.0.join("missing-staging"), &target).await;
        assert!(failed.is_err(), "moving a missing directory succeeded");
        assert_eq!(
            std::fs::read(target.join("old.onnx")).unwrap(),
            b"old",
            "the old target was not put back after the failure"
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
        replace_directory(&from, &target).await.unwrap();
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
            replace_directory(&from, &target).await.unwrap();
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
        // fr: an explicit Whisper choice is kept even while absent and with another Whisper installed.
        let fr_turbo = cfg("fr", "whisper-turbo");
        assert_eq!(
            preferred_native_model_id_with(&fr_turbo, |id| id == "whisper-base"),
            "whisper-turbo"
        );
        assert_eq!(
            preferred_native_model_id_with(&fr_turbo, |_| false),
            "whisper-turbo"
        );
        let fr_base = cfg("fr", "whisper-base");
        assert_eq!(
            preferred_native_model_id_with(&fr_base, |id| id == "whisper-turbo"),
            "whisper-base",
            "an explicit Whisper Base stays selected over an installed Turbo"
        );
        // An incompatible explicit choice (SenseVoice cannot do fr) gives way to Whisper.
        let fr_sense = cfg("fr", "sensevoice-small");
        assert_eq!(
            preferred_native_model_id_with(&fr_sense, |id| id == "whisper-turbo"),
            "whisper-turbo"
        );
        assert_eq!(
            preferred_native_model_id_with(&fr_sense, |id| id == "whisper-base"),
            "whisper-base",
            "fr with SenseVoice selected falls back to Whisper"
        );
        let fr_unset = cfg("fr", "");
        assert_eq!(
            preferred_native_model_id_with(&fr_unset, |_| false),
            "whisper-base"
        );
        assert_eq!(
            preferred_native_model_id_with(&fr_unset, |id| id == "whisper-turbo"),
            "whisper-turbo"
        );
        // A supported language keeps its explicit choice; otherwise SenseVoice is the default.
        assert_eq!(
            preferred_native_model_id_with(&cfg("zh", "whisper-turbo"), |_| false),
            "whisper-turbo"
        );
        assert_eq!(
            preferred_native_model_id_with(&cfg("zh", ""), |_| true),
            "sensevoice-small"
        );
        assert_eq!(
            preferred_native_model_id_with(&cfg("en", "sensevoice-small"), |_| true),
            "sensevoice-small"
        );
    }

    #[tokio::test]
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
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"text": "CHAT"})),
                    )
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
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"text": "hello from work"})),
                    )
                }
            }),
        );
        let chat_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chat_addr = chat_listener.local_addr().unwrap();
        let chat_server = tokio::spawn(async move {
            let _ = axum::serve(chat_listener, chat_app).await;
        });
        let work_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let work_addr = work_listener.local_addr().unwrap();
        let work_server = tokio::spawn(async move {
            let _ = axum::serve(work_listener, work_app).await;
        });
        let chat_base = format!("http://{chat_addr}/v1");
        let work_base = format!("http://{work_addr}/v1");
        write_profiles(
            &[
                ("chat", chat_base.as_str(), "chat-model"),
                ("work", work_base.as_str(), "gpt-4o-transcribe"),
            ],
            "chat",
            "chat",
        );
        let wav = encode_wav(&synth_speech_with_silence(), SAMPLE_RATE);
        let cfg = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            ..Default::default()
        };
        let res = transcribe_audio_bytes(&wav, "speech.wav", "audio/wav", 100, &cfg, None, None)
            .await
            .expect("the saved profile resolves exactly");
        assert_eq!(res.text, "hello from work");
        assert_eq!(res.backend_used, "cloud:gpt-4o-transcribe");
        assert!(
            work_hit.load(Ordering::SeqCst),
            "the saved profile's endpoint was used"
        );
        assert!(
            !chat_hit.load(Ordering::SeqCst),
            "the chat default profile was not used"
        );
        chat_server.abort();
        work_server.abort();
    }

    #[tokio::test]
    async fn voice_config_stale_external_route_fails_closed() {
        if crate::run_env_fixture_in_child() { return; }
        use axum::{Router, routing::post};
        let _lock = hold_config();
        let _home = ConfigHome::new();
        let leaked = Arc::new(AtomicBool::new(false));
        let flag = leaked.clone();
        let app = Router::new().route(
            "/v1/audio/transcriptions",
            post(move || {
                let flag = flag.clone();
                async move {
                    flag.store(true, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"text": "LEAKED TO CHAT"})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let chat_base = format!("http://{addr}/v1");
        write_profiles(
            &[("chat", chat_base.as_str(), "chat-model")],
            "chat",
            "chat",
        );
        let wav = encode_wav(&synth_speech_with_silence(), SAMPLE_RATE);

        // A deleted profile is stale: fail closed, with no request to the chat default.
        let stale = VoiceConfig {
            source: "external".into(),
            external_profile: "deleted".into(),
            model: "gpt-4o-transcribe".into(),
            local_engine: "whisper-cli".into(),
            local_model_path: "/nonexistent/model.bin".into(),
            ..Default::default()
        };
        let error =
            transcribe_audio_bytes(&wav, "speech.wav", "audio/wav", 100, &stale, None, None)
                .await
                .expect_err("a stale external profile fails closed")
                .to_string();
        assert!(error.contains("deleted"), "{error}");
        assert!(
            !leaked.load(Ordering::SeqCst),
            "a stale profile leaked audio to the chat default profile"
        );

        // An invalid custom URL is stale too and sends nothing.
        let invalid_url = VoiceConfig {
            base_url: "ftp://voice.example/v1".into(),
            local_engine: "whisper-cli".into(),
            local_model_path: "/nonexistent/model.bin".into(),
            ..Default::default()
        };
        let error = transcribe_audio_bytes(
            &wav,
            "speech.wav",
            "audio/wav",
            100,
            &invalid_url,
            None,
            None,
        )
        .await
        .expect_err("an invalid custom URL fails closed")
        .to_string();
        assert!(error.contains("外部语音地址无效"), "{error}");
        assert!(
            !leaked.load(Ordering::SeqCst),
            "an invalid custom URL sent audio"
        );
        server.abort();
    }

    // ---- LYON-VOICE-MIRROR-25: Windows loader layout and link cleanup ----

    #[tokio::test]
    async fn native_download_windows_empty_bin_dll_does_not_shadow_valid_lib() {
        if !tar_handles_bzip2() {
            eprintln!("skipping: no tar with bzip2 support");
            return;
        }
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
            replace_directory(&from, &target).await.unwrap();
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
}
