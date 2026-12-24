//! Lyon Voice: cross-platform zero-dependency audio capture, DSP/VAD conditioning,
//! workspace vocabulary priming, 99+ language multilingual STT routing, hallucination
//! filtering, and optional two-pass code-term semantic polish.

use crate::{Result, model::Model, platform};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

pub const SAMPLE_RATE: u32 = 16_000;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const MAX_AUDIO_BYTES: usize = 20 * 1024 * 1024;
const DEFAULT_STT_FALLBACKS: &[&str] = &[
    "gpt-4o-transcribe",
    "whisper-large-v3-turbo",
    "whisper-1",
];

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
    NATIVE_MODELS.iter().find(|m| m.id.eq_ignore_ascii_case(id.trim()))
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
        return PathBuf::from(home).join(".local").join("share").join("lyon").join("voice");
    }
    std::env::temp_dir().join("lyon-voice")
}

/// Curated multilingual presets shown in `/voice lang` (plus any valid ISO-639-1 code).
pub const VOICE_LANGUAGES: &[(&str, &str)] = &[
    ("auto", "自动检测 · 支持中英等多国语言混说 (Auto-detect / Multilingual)"),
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
            vad_silence_ms: 850,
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
        let data = serde_json::to_vec_pretty(self)?;
        platform::atomic_config(&path, &data)?;
        Ok(())
    }

    /// True ONLY when the user explicitly selected a `/connect` external model for voice
    /// (`source == "external"` + `external_profile`) or set `LYON_VOICE_URL`.
    /// Never silently leaks audio to the active chat LLM endpoint!
    #[allow(dead_code)]
    pub fn external_configured(&self) -> bool {
        !self.base_url.trim().is_empty()
            || (self.source.eq_ignore_ascii_case("external") && !self.external_profile.trim().is_empty())
    }

    pub fn needs_initial_setup(&self) -> bool {
        self.source.trim().is_empty() && self.base_url.trim().is_empty()
    }

    pub fn resolved_api_key(&self) -> Option<String> {
        let raw = self.api_key.trim();
        if let Some(var) = raw.strip_prefix("env:") {
            return std::env::var(var.trim()).ok().filter(|v| !v.trim().is_empty());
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
    let speech_thresh = (noise_floor * 2.8).max(0.010);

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
                if name.starts_with('.') || matches!(name.as_str(), "target" | "node_modules" | "dist" | "build") {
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
        "Lyon", "Rust", "Go", "Cargo", "GitHub", "Gitee", "SSH", "MCP", "API",
        "Docker", "PowerShell", "macOS", "Linux", "Windows", "DECSTBM", "PTY",
        "/voice", "/model", "/effort", "/skills", "/resume", "/doctor",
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
        let samples = Arc::new(Mutex::new(Vec::<i16>::with_capacity(SAMPLE_RATE as usize * 10)));
        let error = Arc::new(Mutex::new(None));

        let vad_auto = cfg.vad_auto_stop;
        let vad_silence_ms = cfg.vad_silence_ms.clamp(400, 6000);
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

    /// Non-destructively copies the latest `max_samples` PCM16 samples for live partial subtitles.
    pub fn snapshot_pcm(&self, max_samples: usize) -> Vec<i16> {
        let Ok(guard) = self.samples.lock() else {
            return Vec::new();
        };
        if guard.is_empty() {
            return Vec::new();
        }
        let start = guard.len().saturating_sub(max_samples);
        guard[start..].to_vec()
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
            silence_limit_ms,
        }
    }

    /// Feeds a chunk of PCM16 samples; returns `true` when VAD trailing silence triggers stop.
    fn push(&mut self, chunk: &[i16]) -> (f32, bool) {
        let rms = frame_rms(chunk);
        let chunk_ms = ((chunk.len() as u64 * 1000) / u64::from(SAMPLE_RATE)) as u32;
        if rms >= 0.015 {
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
    use std::io::Read;
    use std::process::{Command, Stdio};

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
        #[cfg(target_os = "macos")]
        {
            for cand in ["ffmpeg", "rec", "sox"] {
                if which_in_path(cand).is_some() {
                    return Some(cand.to_owned());
                }
            }
            None
        }
        #[cfg(not(target_os = "macos"))]
        {
            for cand in ["pw-record", "parecord", "arecord", "ffmpeg", "rec"] {
                if which_in_path(cand).is_some() {
                    return Some(cand.to_owned());
                }
            }
            None
        }
    }

    pub fn missing_capture_help() -> String {
        #[cfg(target_os = "macos")]
        {
            "未找到麦克风录音工具（ffmpeg / sox）。请运行 `brew install ffmpeg` 或 `brew install sox`，也可直接用 `/voice <音频路径>` 转写本地音频文件。".into()
        }
        #[cfg(not(target_os = "macos"))]
        {
            "未找到麦克风录音工具（pw-record / parecord / arecord / ffmpeg）。若在无麦 SSH 服务器上，可直接用 `/voice <音频路径>` 转写本地音频文件。".into()
        }
    }

    fn spawn_recorder(backend: &str) -> Result<std::process::Child> {
        let exe = which_in_path(backend).ok_or_else(|| format!("未找到录音程序 {backend}"))?;
        let mut cmd = Command::new(exe);
        match backend {
            "pw-record" => {
                cmd.args(["--format", "s16", "--rate", "16000", "--channels", "1", "-"]);
            }
            "parecord" => {
                cmd.args(["--raw", "--format=s16le", "--rate=16000", "--channels=1"]);
            }
            "arecord" => {
                cmd.args(["-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1"]);
            }
            "rec" => {
                cmd.args(["-q", "-t", "raw", "-b", "16", "-e", "signed-integer", "-r", "16000", "-c", "1", "-"]);
            }
            "sox" => {
                cmd.args(["-q", "-d", "-t", "raw", "-b", "16", "-e", "signed-integer", "-r", "16000", "-c", "1", "-"]);
            }
            "ffmpeg" => {
                #[cfg(target_os = "macos")]
                cmd.args([
                    "-hide_banner", "-loglevel", "error",
                    "-f", "avfoundation", "-i", ":0",
                    "-ac", "1", "-ar", "16000", "-f", "s16le", "-",
                ]);
                #[cfg(not(target_os = "macos"))]
                {
                    let pulse_sock = detect_linux_pulse_server();
                    let has_alsa = has_linux_alsa_capture();
                    if let Some(ref ps) = pulse_sock {
                        if std::env::var_os("PULSE_SERVER").is_none() {
                            cmd.env("PULSE_SERVER", ps);
                        }
                        cmd.args([
                            "-hide_banner", "-loglevel", "error",
                            "-f", "pulse", "-i", "default",
                            "-ac", "1", "-ar", "16000", "-f", "s16le", "-",
                        ]);
                    } else if has_alsa {
                        cmd.args([
                            "-hide_banner", "-loglevel", "error",
                            "-f", "alsa", "-i", "default",
                            "-ac", "1", "-ar", "16000", "-f", "s16le", "-",
                        ]);
                    } else {
                        return Err("当前环境未检测到可用麦克风服务（无 PulseAudio/PipeWire/WSLg/ALSA 录音设备，常见于无麦 SSH 服务器）；请在本机终端使用，或直接运行 `/voice <音频路径>`。".into());
                    }
                }
            }
            _ => return Err(format!("不支持的录音后端: {backend}").into()),
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(cmd.spawn()?)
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
            let p = PathBuf::from(&xdg).join("pulse").join("native");
            if p.exists() {
                return Some(format!("unix:{}", p.display()));
            }
            let pw = PathBuf::from(&xdg).join("pipewire-0");
            if pw.exists() {
                return Some(format!("unix:{}", pw.display()));
            }
        }
        None
    }

    #[cfg(not(target_os = "macos"))]
    fn has_linux_alsa_capture() -> bool {
        std::fs::read_to_string("/proc/asound/pcm")
            .map(|s| s.contains("capture"))
            .unwrap_or(false)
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
            return Err(format!("无法打开 Windows 麦克风（winmm 错误码 {rc}），请检查系统麦克风权限。").into());
        }

        // 4 rotating 50ms buffers = 800 samples = 1600 bytes each
        const BUF_COUNT: usize = 4;
        const BUF_BYTES: usize = 1600;
        let mut backing: Vec<Box<[u8; BUF_BYTES]>> = (0..BUF_COUNT)
            .map(|_| Box::new([0u8; BUF_BYTES]))
            .collect();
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
        .trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace() || "。！？，、…·「」【】".contains(c))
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
    if HALLUCINATIONS.iter().any(|&h| norm == h || (norm.len() <= 36 && norm.starts_with(h))) {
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
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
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
        let lang = val["language"].as_str().unwrap_or_default().trim().to_owned();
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
        return Err(format!("音频文件过大（超过 {} MiB 上限）。", MAX_AUDIO_BYTES / (1024 * 1024)).into());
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
        let fmt = if model_id.contains("gpt-4o") { "json" } else { "verbose_json" };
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
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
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
    if active_model.api == crate::model::Api::Gemini || base.contains("generativelanguage.googleapis.com") {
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
            return Ok((text, String::new(), format!("multimodal:{}", active_model.name)));
        }
        return Err("Gemini 音频返回空内容".into());
    }

    // OpenAI-compatible Chat Completions with `input_audio` (works on gpt-4o-audio / Qwen-Omni / Gemini OpenAI gateways)
    let fmt = if mime.contains("mp3") || mime.contains("mpeg") { "mp3" } else { "wav" };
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
    Ok((text, String::new(), format!("multimodal:{}", active_model.name)))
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
    let base = voice_data_dir().join("runtime");
    let exe = if cfg!(windows) { "sherpa-onnx-offline.exe" } else { "sherpa-onnx-offline" };
    let direct = base.join("bin").join(exe);
    if direct.is_file() {
        return Some((direct, base.join("lib")));
    }
    if let Ok(rd) = std::fs::read_dir(&base) {
        for e in rd.flatten() {
            let p = e.path().join("bin").join(exe);
            if p.is_file() {
                return Some((p, e.path().join("lib")));
            }
        }
    }
    None
}

pub fn native_model_dir(id: &str) -> Option<PathBuf> {
    let spec = find_native_spec(id)?;
    let models_root = voice_data_dir().join("models");
    for cand in [models_root.join(spec.id), models_root.join(spec.extracted_dir)] {
        if cand.is_dir() && has_native_model_files(&cand, spec.kind) {
            return Some(cand);
        }
    }
    None
}

fn has_native_model_files(dir: &Path, kind: &str) -> bool {
    if kind == "sensevoice" {
        (dir.join("model.int8.onnx").is_file() || dir.join("model.onnx").is_file())
            && dir.join("tokens.txt").is_file()
    } else {
        std::fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                n.contains("encoder") && n.ends_with(".onnx")
            })
    }
}

/// Chooses the best native model id for the user's configured language (1A strategy):
/// SenseVoice-Small-INT8 for auto/zh/zh-TW/yue/en/ja/ko; Whisper-Base/Turbo for other 99+ languages.
pub fn preferred_native_model_id(cfg: &VoiceConfig) -> &'static str {
    let lang = normalize_language(&cfg.language);
    let sensevoice_supported = matches!(lang.as_str(), "auto" | "zh" | "zh-TW" | "yue" | "en" | "ja" | "ko");
    if !sensevoice_supported {
        if native_model_dir("whisper-turbo").is_some() {
            return "whisper-turbo";
        }
        return "whisper-base";
    }
    if let Some(spec) = find_native_spec(&cfg.native_model) {
        return spec.id;
    }
    "sensevoice-small"
}

fn download_mirror_urls(archive_name: &str, upstream_url: &str) -> Vec<String> {
    let mut urls = Vec::new();
    if let Ok(mirror) = std::env::var("LYON_VOICE_MIRROR")
        && !mirror.trim().is_empty()
    {
        let m = mirror.trim().trim_end_matches('/');
        urls.push(format!("{m}/{archive_name}"));
    }
    // 1. User's own GitHub Release (`king-ly01/lyon` `voice-models-v1`)
    urls.push(format!(
        "https://github.com/{VOICE_GITHUB_REPO}/releases/download/{VOICE_MODELS_TAG}/{archive_name}"
    ));
    // 2. Upstream official sherpa-onnx release fallback
    urls.push(upstream_url.to_owned());
    urls
}

/// Attempts anonymous China-fast download from the user's Gitee mirror branch `voice-models-v1`
/// (which splits >95 MiB archives into `.part00/.part01/...` to stay under Gitee's 100 MiB file limit).
async fn try_fetch_from_gitee_mirror(archive_name: &str, dest_archive: &Path) -> bool {
    if std::env::var("LYON_VOICE_SKIP_GITEE").is_ok_and(|v| v == "1") {
        return false;
    }
    let tmp_clone = std::env::temp_dir().join(format!(
        "lyon-voice-gitee-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    let status = tokio::process::Command::new("git")
        .args([
            "clone",
            "--depth=1",
            "--branch",
            VOICE_MODELS_TAG,
            "--single-branch",
            VOICE_GITEE_REPO,
        ])
        .arg(&tmp_clone)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    let ok = match status {
        Ok(s) if s.success() => {
            let direct = tmp_clone.join(archive_name);
            if direct.is_file() {
                std::fs::copy(&direct, dest_archive).is_ok()
            } else {
                // Reassemble split parts `<archive_name>.part00`, `.part01`, ...
                let mut parts: Vec<PathBuf> = std::fs::read_dir(&tmp_clone)
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with(&format!("{archive_name}.part")))
                    })
                    .collect();
                parts.sort();
                if parts.is_empty() {
                    false
                } else {
                    let mut assembled_ok = true;
                    if let Ok(mut out) = std::fs::File::create(dest_archive) {
                        for part in parts {
                            if let Ok(mut f) = std::fs::File::open(&part) {
                                if std::io::copy(&mut f, &mut out).is_err() {
                                    assembled_ok = false;
                                    break;
                                }
                            } else {
                                assembled_ok = false;
                                break;
                            }
                        }
                    } else {
                        assembled_ok = false;
                    }
                    assembled_ok
                }
            }
        }
        _ => false,
    };
    let _ = std::fs::remove_dir_all(&tmp_clone);
    ok
}

async fn download_and_extract_tar_bz2(
    client: &reqwest::Client,
    archive_name: &str,
    upstream_url: &str,
    dest_dir: &Path,
) -> Result<()> {
    std::fs::create_dir_all(dest_dir)?;
    let archive_path = dest_dir.join(format!(
        ".download-{}.tar.bz2",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    let mut last_err = String::new();
    let mut downloaded = try_fetch_from_gitee_mirror(archive_name, &archive_path).await;
    if !downloaded {
        for url in download_mirror_urls(archive_name, upstream_url) {
            match client.get(&url).send().await {
                Ok(mut resp) if resp.status().is_success() => {
                    let mut file = tokio::fs::File::create(&archive_path).await?;
                    let mut ok = true;
                    while let Some(chunk_res) = resp.chunk().await.transpose() {
                        match chunk_res {
                            Ok(bytes) => {
                                use tokio::io::AsyncWriteExt;
                                if let Err(e) = file.write_all(&bytes).await {
                                    last_err = e.to_string();
                                    ok = false;
                                    break;
                                }
                            }
                            Err(e) => {
                                last_err = e.to_string();
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        downloaded = true;
                        break;
                    }
                    let _ = tokio::fs::remove_file(&archive_path).await;
                }
                Ok(resp) => last_err = format!("{url}: HTTP {}", resp.status().as_u16()),
                Err(e) => last_err = format!("{url}: {e}"),
            }
        }
    }
    if !downloaded {
        let _ = std::fs::remove_file(&archive_path);
        return Err(format!("下载原生语音组件失败：{last_err}").into());
    }
    let tar_out = tokio::process::Command::new("tar")
        .arg("-xjf")
        .arg(&archive_path)
        .arg("-C")
        .arg(dest_dir)
        .output()
        .await;
    let _ = std::fs::remove_file(&archive_path);
    let out = tar_out.map_err(|e| format!("解压原生语音包失败（需要系统 tar）：{e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("解压原生语音包失败：{}", stderr.trim()).into());
    }
    Ok(())
}

/// Downloads and installs the native `sherpa-onnx` runtime + requested compact offline model
/// into `~/.local/share/lyon/voice/` (shared between Rust Lyon and Go Lyon Business).
pub async fn ensure_native_model_installed(model_id: &str) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let spec = find_native_spec(model_id)
        .ok_or_else(|| format!("未知原生语音模型：{model_id}（可选：sensevoice-small | whisper-base | whisper-turbo）"))?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(600))
        .user_agent("Lyon-Voice/0.38.0")
        .build()?;

    let (bin, lib) = if let Some(pair) = sherpa_bin_path() {
        pair
    } else {
        let (archive, _dir) = runtime_archive_for_host()
            .ok_or("当前系统架构暂未提供预编译 sherpa-onnx 运行时，请通过 `/connect` 接入外部模型后再在 `/voice model` 选用。")?;
        let url = format!(
            "https://github.com/k2-fsa/sherpa-onnx/releases/download/{SHERPA_RELEASE_TAG}/{archive}"
        );
        download_and_extract_tar_bz2(&client, archive, &url, &voice_data_dir().join("runtime")).await?;
        sherpa_bin_path().ok_or("已解压运行时但未找到 sherpa-onnx-offline 可执行文件")?
    };

    let model_dir = if let Some(d) = native_model_dir(spec.id) {
        d
    } else {
        let url = format!(
            "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/{}",
            spec.archive_name
        );
        let models_root = voice_data_dir().join("models");
        download_and_extract_tar_bz2(&client, spec.archive_name, &url, &models_root).await?;
        let extracted = models_root.join(spec.extracted_dir);
        let canonical = models_root.join(spec.id);
        if extracted.is_dir() && !canonical.exists() {
            let _ = std::fs::rename(&extracted, &canonical);
        }
        native_model_dir(spec.id).ok_or_else(|| format!("已解压模型包但未找到 {} 模型文件", spec.id))?
    };

    Ok((bin, lib, model_dir))
}

/// Parses `sherpa-onnx-offline` stdout, extracting clean text and optional detected language tag.
pub fn parse_sherpa_output(stdout: &str, stderr: &str) -> Option<(String, String)> {
    // sherpa-onnx-offline prints a JSON object per file (with `"text"` and `"lang"`) to stderr or stdout.
    for stream in [stdout, stderr] {
        for line in stream.lines().rev() {
            let trimmed = line.trim();
            if trimmed.starts_with('{') && trimmed.ends_with('}')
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
) -> Result<(String, String, String)> {
    let model_id = preferred_native_model_id(cfg);
    let spec = find_native_spec(model_id).unwrap();
    let (bin, lib, model_dir) = ensure_native_model_installed(model_id).await?;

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
        let model_file = if model_dir.join("model.int8.onnx").is_file() {
            model_dir.join("model.int8.onnx")
        } else {
            model_dir.join("model.onnx")
        };
        let sv_lang = match normalize_language(&cfg.language).as_str() {
            "zh" | "zh-TW" => "zh",
            "en" => "en",
            "ja" => "ja",
            "ko" => "ko",
            "yue" => "yue",
            _ => "auto",
        };
        cmd.arg(format!("--sense-voice-model={}", model_file.display()))
            .arg(format!("--tokens={}", model_dir.join("tokens.txt").display()))
            .arg(format!("--sense-voice-language={sv_lang}"))
            .arg("--sense-voice-use-itn=true");
    } else {
        let find_file = |needle: &str| -> Option<PathBuf> {
            let mut candidates: Vec<PathBuf> = std::fs::read_dir(&model_dir)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
                    n.contains(needle)
                })
                .collect();
            // Prefer int8 quantized onnx when both exist
            candidates.sort_by_key(|p| !p.to_string_lossy().contains("int8"));
            candidates.into_iter().next()
        };
        let enc = find_file("encoder").ok_or("未找到 Whisper encoder.onnx")?;
        let dec = find_file("decoder").ok_or("未找到 Whisper decoder.onnx")?;
        let tok = find_file("tokens").ok_or("未找到 Whisper tokens.txt")?;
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
) -> Result<(String, String, String)> {
    // 1. Native built-in compact model: prefer warm resident WS daemon (~100-350ms, 0ms model reload!)
    //    and fall back transparently to one-shot `sherpa-onnx-offline` subprocess if unavailable.
    if matches!(cfg.local_engine.as_str(), "auto" | "native" | "sherpa-onnx") {
        let model_id = preferred_native_model_id(cfg);
        if crate::voice_daemon::sherpa_ws_server_path().is_some()
            && native_model_dir(model_id).is_some()
            && let Some((pcm, sr)) = crate::voice_daemon::extract_pcm16_wav(audio_bytes)
            && let Ok(res) = crate::voice_daemon::transcribe_pcm_warm(&pcm, sr, cfg).await
        {
            return Ok(res);
        }
        match try_sherpa_native_stt(cfg, audio_bytes, language).await {
            Ok(res) => return Ok(res),
            Err(e) if cfg.local_engine == "native" || cfg.local_engine == "sherpa-onnx" => return Err(e),
            Err(_) => {}
        }
    }

    // 2. Local OpenAI-compatible HTTP STT server (only when explicitly configured by user)
    if !cfg.local_http_url.trim().is_empty()
        && matches!(cfg.local_engine.as_str(), "auto" | "http")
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

    // 3. Local whisper-cli binary if installed and configured
    if matches!(cfg.local_engine.as_str(), "auto" | "whisper-cli")
        && !cfg.local_model_path.trim().is_empty()
        && Path::new(cfg.local_model_path.trim()).is_file()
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
                return Ok((text, language.unwrap_or("auto").to_owned(), "local:whisper-cli".into()));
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
    let resp = tokio::time::timeout(Duration::from_secs(6), req.send()).await.ok()?.ok()?;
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
    transcribe_audio_bytes(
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
pub async fn transcribe_audio_bytes(
    audio_bytes: &[u8],
    filename: &str,
    mime: &str,
    audio_ms: u32,
    cfg: &VoiceConfig,
    active_model: Option<&Model>,
    workspace: Option<&Path>,
) -> Result<TranscriptionResult> {
    let started = Instant::now();
    let prompt_vocab = build_stt_prompt(workspace, cfg);
    let lang_param = iso639_param(&cfg.language);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let mut errors: Vec<String> = Vec::new();
    let mut raw_result: Option<(String, String, String)> = None;

    // Resolve explicitly selected external `/connect` profile/model (never leaks to chat model!)
    let mut resolved_ext_model: Option<Model> = None;
    let (external_base, external_key, external_model_id) = if !cfg.base_url.trim().is_empty() {
        (
            Some(cfg.base_url.trim().trim_end_matches('/').to_owned()),
            cfg.resolved_api_key(),
            cfg.model.trim().to_owned(),
        )
    } else if cfg.source.eq_ignore_ascii_case("external") && !cfg.external_profile.trim().is_empty() {
        match crate::profiles::resolve_spec(cfg.external_profile.trim(), None) {
            Ok(m) => {
                let b = m.base.as_str().trim_end_matches('/').to_owned();
                let k = m.key.clone();
                let mid = m.name.clone();
                resolved_ext_model = Some(m);
                (Some(b), k, mid)
            }
            Err(e) => {
                errors.push(format!("解析 /connect 外部语音模型({})失败: {e}", cfg.external_profile));
                (None, None, String::new())
            }
        }
    } else {
        (None, None, String::new())
    };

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

    let backend_mode = if cfg.source.eq_ignore_ascii_case("local") && cfg.backend == "auto" {
        "local".to_owned()
    } else {
        cfg.backend.trim().to_ascii_lowercase()
    };

    // Route 1: User-selected external `/connect` model via `/v1/audio/transcriptions`
    if matches!(backend_mode.as_str(), "auto" | "external" | "openai" | "custom")
        && let Some(ref base) = external_base
    {
        let endpoint = if base.ends_with("/audio/transcriptions") || base.ends_with("/audio/translations") {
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
                    && let Ok(mres) = try_multimodal_audio_stt(&client, ext_m, audio_bytes, mime, cfg, &prompt_vocab).await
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
    let needs_polish = (cfg.polish || (!cfg.translate_to.trim().is_empty() && !cfg.translate_to.trim().eq_ignore_ascii_case("en")))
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
    let source_state = if cfg.source.eq_ignore_ascii_case("external") && !cfg.external_profile.is_empty() {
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
        if cfg.streaming_subtitles { "开" } else { "关" },
        if cfg.reflex_enabled { "开" } else { "关" },
        if cfg.speak_replies { "开" } else { "关" },
        if cfg.polish { "开" } else { "关" },
        if cfg.autosend { "开" } else { "关（填框确认）" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let err = condition_audio(silence, SAMPLE_RATE).unwrap_err().to_string();
        assert!(err.contains("未检测到有效人声"), "{err}");
    }

    #[test]
    fn hallucination_guard_filters_whisper_artifacts_and_keeps_real_multilingual_text() {
        for bad in [
            "Thank you for watching.",
            "谢谢观看！",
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
            "日本語とEnglishの混在テストです",
            "한국어 음성 인식 테스트",
            "Bonjour, vérifie le fichier main.rs s'il te plaît",
        ] {
            assert_eq!(filter_hallucination(good).as_deref(), Some(good));
        }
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

        let model = Model::new(&format!("http://{addr}/v1"), Some("sk-test".into()), "mock-chat").unwrap();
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
                    (axum::http::StatusCode::OK, axum::Json(json!({"text": "LEAKED"})))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let chat_model = Model::new(&format!("http://{addr}/v1"), Some("sk-chat".into()), "mock-chat").unwrap();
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
        assert!(!leaked.load(Ordering::SeqCst), "audio MUST NOT be sent to unconfigured chat endpoint!");
        server.abort();
    }

    #[test]
    fn sherpa_sensevoice_output_parser_strips_tags_and_extracts_lang() {
        let sample = r#"{"text": "<|zh|><|NEUTRAL|><|Speech|><|withitn|>帮我修一下 terminal.rs 的 bug。", "lang": "<|zh|>"}"#;
        let (text, lang) = parse_sherpa_output(sample, "").expect("parsed");
        assert_eq!(text, "帮我修一下 terminal.rs 的 bug。");
        assert_eq!(lang, "zh");
    }
}
