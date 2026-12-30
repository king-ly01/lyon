#[allow(unused_imports)]
use super::*;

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
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) cancel_flag: Arc<AtomicBool>,
    pub(crate) vad_done: Arc<AtomicBool>,
    pub(crate) level_milli: Arc<AtomicU32>,
    pub(crate) elapsed_ms: Arc<AtomicU32>,
    pub(crate) samples: Arc<Mutex<Vec<i16>>>,
    pub(crate) error: Arc<Mutex<Option<String>>>,
    pub(crate) backend_name: String,
    pub(crate) handle: Option<std::thread::JoinHandle<()>>,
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

pub(crate) struct VadTracker {
    pub(crate) heard_speech: bool,
    pub(crate) speech_ms: u32,
    pub(crate) trailing_silence_ms: u32,
    pub(crate) auto_stop: bool,
    pub(crate) silence_limit_ms: u32,
}

impl VadTracker {
    pub(crate) fn new(auto_stop: bool, silence_limit_ms: u32) -> Self {
        Self {
            heard_speech: false,
            speech_ms: 0,
            trailing_silence_ms: 0,
            auto_stop,
            silence_limit_ms: clamp_vad_ms(silence_limit_ms),
        }
    }

    /// Feeds a chunk of PCM16 samples; returns `true` when VAD trailing silence triggers stop.
    pub(crate) fn push(&mut self, chunk: &[i16]) -> (f32, bool) {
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

pub(crate) fn detect_audio_mime(path: &Path) -> (&'static str, &'static str) {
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

pub(crate) const SHERPA_RELEASE_TAG: &str = "v2.0.4";

pub(crate) fn runtime_archive_for_host() -> Option<(&'static str, &'static str)> {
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

pub fn sherpa_bin_path() -> Option<(PathBuf, PathBuf)> {
    sherpa_bin_in(&voice_data_dir_checked().ok()?.join("runtime"))
}

/// The desktop hosts the runtime archives are built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Host {
    Linux,
    MacOs,
    Windows,
}

pub(crate) fn host() -> Host {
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
    pub(crate) fn exe(self) -> &'static str {
        match self {
            Host::Windows => "sherpa-onnx-offline.exe",
            _ => "sherpa-onnx-offline",
        }
    }

    /// Whether `name`, already lower case, is a shared library of this host's
    /// release: `.so` (with its version suffix) on Linux, `.dylib` on macOS,
    /// `.dll` on Windows.
    pub(crate) fn is_library(self, name: &str) -> bool {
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
    pub(crate) fn has_dependencies(self, place: &Path) -> bool {
        let library = |needle: &'static str| {
            nonempty_entry(place, move |name| {
                self.is_library(name) && name.contains(needle)
            })
        };
        library("onnxruntime") && library("sherpa-onnx")
    }
}

/// The `sherpa-onnx-offline` executable below `base`, with the `lib` directory beside it.
pub(crate) fn sherpa_bin_in(base: &Path) -> Option<(PathBuf, PathBuf)> {
    runtime_dir_in(base).map(|dir| (dir.join("bin").join(host().exe()), dir.join("lib")))
}

/// The directory below `base` that holds a complete `sherpa-onnx-offline` for
/// the host the installer runs on: `base` itself or one of its children.
pub(crate) fn runtime_dir_in(base: &Path) -> Option<PathBuf> {
    runtime_dir_in_for(base, host())
}

/// The directory below `base` that holds a complete `sherpa-onnx-offline` for
/// `host`: `base` itself or one of its children.
pub(crate) fn runtime_dir_in_for(base: &Path, host: Host) -> Option<PathBuf> {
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
pub(crate) fn runtime_complete_for(dir: &Path, host: Host) -> bool {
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
pub(crate) fn nonempty_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type().is_file() && meta.len() > 0
    })
}

/// Whether `dir` directly holds a non-empty file whose lower-case name passes `wanted`.
pub(crate) fn nonempty_entry(dir: &Path, wanted: impl Fn(&str) -> bool) -> bool {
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
pub(crate) fn has_native_model_files(dir: &Path, kind: &str) -> bool {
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
pub(crate) fn model_dir_in(unpacked: &Path, spec: &NativeModelSpec) -> Option<PathBuf> {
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
pub(crate) fn is_real_directory(path: &Path) -> bool {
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
pub(crate) type Attempt<T> = std::result::Result<T, String>;

/// A source may take this long to connect, this long in all, and this long
/// without delivering anything: a source that neither fails nor finishes is
/// the hang the user sees.
pub(crate) const CONNECT: Duration = Duration::from_secs(12);

pub(crate) const STALL: Duration = Duration::from_secs(60);

pub(crate) const TOTAL: Duration = Duration::from_secs(600);

/// Unpacking the largest model takes a while, but not forever.
pub(crate) const UNPACK: Duration = Duration::from_secs(300);

/// Above every published archive: a source that sends more is not sending the archive.
pub(crate) const ARCHIVE_LIMIT: u64 = 2 * 1024 * 1024 * 1024;

/// Above every published archive once expanded: a stream that keeps expanding
/// past this is a decompression bomb, not a payload.
pub(crate) const UNPACKED_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

/// A real release has a few hundred entries below a modest path depth.
pub(crate) const MAX_MEMBER_COUNT: usize = 20_000;

pub(crate) const MAX_MEMBER_PATH_LEN: usize = 4096;

/// The time zones of mainland China.
pub(crate) const MAINLAND_ZONES: &[&str] = &[
    "Asia/Shanghai",
    "Asia/Urumqi",
    "Asia/Kashgar",
    "Asia/Chongqing",
    "Asia/Harbin",
];

/// The bounds one installation runs under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) connect: Duration,
    pub(crate) stall: Duration,
    pub(crate) total: Duration,
    pub(crate) unpack: Duration,
    pub(crate) unpacked_limit: u64,
    pub(crate) member_limit: usize,
}

pub(crate) const LIMITS: Limits = Limits {
    connect: CONNECT,
    stall: STALL,
    total: TOTAL,
    unpack: UNPACK,
    unpacked_limit: UNPACKED_LIMIT,
    member_limit: MAX_MEMBER_COUNT,
};

/// Where the user seems to be, which decides whether Gitee or GitHub is tried first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Region {
    Mainland,
    Overseas,
}

/// Local hints to the region: `true` for mainland China, `None` where a hint says nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RegionHints {
    /// The Windows "Country or region" setting.
    pub(crate) geo: Option<bool>,
    /// The territory of the Windows user locale, the `CN` of `zh-CN`.
    pub(crate) locale: Option<bool>,
    /// The territory of the POSIX locale: `LC_ALL`, then `LC_MESSAGES`, then `LANG`.
    pub(crate) posix: Option<bool>,
    /// The system time zone.
    pub(crate) zone: Option<bool>,
    /// Whether the UI language is Simplified Chinese. It is the default for everyone,
    /// so it only decides when no other hint does.
    pub(crate) ui_chinese: bool,
}

/// The first hint that says anything decides; the UI language is the last resort.
pub(crate) fn region_from(hints: &RegionHints) -> Region {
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
pub(crate) fn territory(locale: &str) -> Option<&str> {
    let name = locale.split(['.', '@']).next()?;
    let (language, territory) = name.rsplit_once(['_', '-'])?;
    (!language.is_empty()
        && territory.len() == 2
        && territory.bytes().all(|b| b.is_ascii_alphabetic()))
    .then_some(territory)
}

#[cfg(windows)]
pub(crate) fn windows_names() -> (Option<String>, Option<String>) {
    win_names::names()
}

#[cfg(not(windows))]
pub(crate) fn windows_names() -> (Option<String>, Option<String>) {
    (None, None)
}

/// The system time zone: `TZ` when it names one, else what the OS is set to.
pub(crate) fn system_zone() -> Option<String> {
    if let Some(zone) = std::env::var("TZ")
        .ok()
        .filter(|z| z.contains('/') && !z.starts_with(':'))
    {
        return Some(zone);
    }
    system_zone_file()
}

#[cfg(unix)]
pub(crate) fn system_zone_file() -> Option<String> {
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
pub(crate) fn system_zone_file() -> Option<String> {
    None
}

/// The user's region from local hints only, in the order [`RegionHints`] lists
/// them. Nothing is asked of the network.
pub(crate) fn region() -> Region {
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
pub(crate) struct Settings {
    /// `LYON_VOICE_MIRROR`: a trusted root tried before every default, at `<root>/<archive>`.
    pub(crate) mirror: Option<String>,
    /// `LYON_VOICE_SKIP_GITEE=1`: Gitee is never tried.
    pub(crate) skip_gitee: bool,
}

/// Reads the choices from `LYON_VOICE_MIRROR` and `LYON_VOICE_SKIP_GITEE`.
pub(crate) fn settings_from(mirror: Option<String>, skip_gitee: Option<String>) -> Settings {
    Settings {
        mirror: mirror
            .map(|m| m.trim().trim_end_matches('/').to_owned())
            .filter(|m| !m.is_empty()),
        skip_gitee: skip_gitee.is_some_and(|v| v == "1"),
    }
}

pub(crate) fn settings() -> Settings {
    settings_from(
        std::env::var("LYON_VOICE_MIRROR").ok(),
        std::env::var("LYON_VOICE_SKIP_GITEE").ok(),
    )
}

/// One place an archive is fetched from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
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
    pub(crate) fn label(&self) -> String {
        match self {
            Source::Mirror(root) => format!("镜像 {}", origin(root)),
            Source::Gitee { .. } => "Gitee".to_owned(),
            Source::ProjectRelease => "GitHub 项目发布".to_owned(),
            Source::Upstream(_) => "GitHub 上游发布".to_owned(),
        }
    }
}

/// The project's GitHub release URL for `archive`.
pub(crate) fn project_url(archive: &str) -> String {
    format!("https://github.com/{VOICE_GITHUB_REPO}/releases/download/{VOICE_MODELS_TAG}/{archive}")
}

/// Where to try the archive, best first: the user's mirror; then the two default
/// channels, Gitee first in mainland China and GitHub first elsewhere, with
/// Gitee left out when `LYON_VOICE_SKIP_GITEE=1`; then the upstream release,
/// which is only reached once both channels have failed.
pub(crate) fn sources(settings: &Settings, region: Region, upstream: Option<String>) -> Vec<Source> {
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
pub(crate) enum Payload {
    /// The runtime for `host`, whose dependency layout must match it.
    Runtime(Host),
    Model(&'static NativeModelSpec),
}

impl Payload {
    /// The unpacked directory that holds the payload, if the archive holds it.
    pub(crate) fn recognize(&self, unpacked: &Path) -> Option<PathBuf> {
        match self {
            Payload::Runtime(host) => runtime_dir_in_for(unpacked, *host),
            Payload::Model(spec) => model_dir_in(unpacked, spec),
        }
    }

    /// What the recognised directory is installed as below the root.
    pub(crate) fn install_as(&self, recognized: &Path) -> Option<String> {
        match self {
            Payload::Runtime(_) => recognized
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            Payload::Model(spec) => Some(spec.id.to_owned()),
        }
    }

    /// What the user calls it.
    pub(crate) fn noun(&self) -> String {
        match self {
            Payload::Runtime(_) => "sherpa-onnx 运行时".to_owned(),
            Payload::Model(spec) => format!("{} 模型", spec.id),
        }
    }
}

/// One archive to install: which sources to try, what it holds and where that goes.
pub(crate) struct Plan {
    pub(crate) archive: String,
    pub(crate) sources: Vec<Source>,
    pub(crate) payload: Payload,
    /// The directory the payload is installed below.
    pub(crate) root: PathBuf,
    /// The pinned SHA-256 (hex) the downloaded archive must hash to; `None` only
    /// for fixture-driven tests whose bytes are made up on the spot.
    pub(crate) sha256: Option<String>,
}

impl Plan {
    pub(crate) fn runtime(archive: &str, settings: &Settings, region: Region, root: &Path) -> Plan {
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

    pub(crate) fn model(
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
pub(crate) fn pinned_digest(archive: &str, pinned: &'static str) -> String {
    let _ = archive;
    pinned.to_owned()
}
