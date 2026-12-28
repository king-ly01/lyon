//! Persistent resident voice ASR daemon, pure-Rust RFC-6455 WebSocket client,
//! deterministic offline workspace term restorer, and cross-platform native TTS speaker.
//!
//! Eliminates the 2–4s cold model reload penalty of spawning `sherpa-onnx-offline` per utterance
//! by keeping `sherpa-onnx-offline-websocket-server` warm on 127.0.0.1 and enabling live
//! simulated-streaming subtitles (~100–350ms warm decode) with zero extra dependencies.

use crate::{Result, voice};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// ============================================================================
// 1. Persistent Resident `sherpa-onnx-offline-websocket-server` Daemon
// ============================================================================

struct ResidentServer {
    child: Child,
    port: u16,
    model_id: String,
    language: String,
    started_at: Instant,
    last_used: Instant,
    requests_served: u64,
}

impl ResidentServer {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ResidentServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn daemon_slot() -> &'static Mutex<Option<ResidentServer>> {
    static SLOT: OnceLock<Mutex<Option<ResidentServer>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

static WARMING: AtomicBool = AtomicBool::new(false);

fn ensure_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Locates `sherpa-onnx-offline-websocket-server` inside the shared voice runtime directory.
pub fn sherpa_ws_server_path() -> Option<(PathBuf, PathBuf)> {
    let base = voice::voice_data_dir().join("runtime");
    let exe = if cfg!(windows) {
        "sherpa-onnx-offline-websocket-server.exe"
    } else {
        "sherpa-onnx-offline-websocket-server"
    };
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

fn allocate_loopback_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

fn normalized_server_lang(cfg: &voice::VoiceConfig) -> String {
    match voice::normalize_language(&cfg.language).as_str() {
        "zh" | "zh-TW" => "zh".into(),
        "en" => "en".into(),
        "ja" => "ja".into(),
        "ko" => "ko".into(),
        "yue" => "yue".into(),
        other => other.to_owned(),
    }
}

#[cfg(target_os = "linux")]
fn spawn_daemon_child(mut cmd: Command) -> std::io::Result<Child> {
    use std::sync::mpsc;
    type Job = Box<dyn FnOnce() + Send + 'static>;

    fn owner() -> &'static Mutex<mpsc::Sender<Job>> {
        static OWNER: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
        OWNER.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("lyon-voice-daemon-spawn".into())
                .spawn(move || {
                    for job in rx {
                        job();
                    }
                })
                .expect("start voice daemon spawn owner");
            Mutex::new(tx)
        })
    }

    let (result_tx, result_rx) = mpsc::channel();
    let job: Job = Box::new(move || {
        let _ = result_tx.send(cmd.spawn());
    });
    owner()
        .lock()
        .map_err(|_| std::io::Error::other("voice daemon spawn owner poisoned"))?
        .send(job)
        .map_err(|_| std::io::Error::other("voice daemon spawn owner exited"))?;
    result_rx
        .recv()
        .map_err(|_| std::io::Error::other("voice daemon spawn owner returned no result"))?
}

#[cfg(not(target_os = "linux"))]
fn spawn_daemon_child(mut cmd: Command) -> std::io::Result<Child> {
    cmd.spawn()
}

fn spawn_ws_server(cfg: &voice::VoiceConfig) -> Result<ResidentServer> {
    let model_id = voice::preferred_native_model_id(cfg).to_owned();
    let spec = voice::find_native_spec(&model_id)
        .ok_or_else(|| format!("未知原生语音模型：{model_id}"))?;
    let (bin, lib) = sherpa_ws_server_path()
        .ok_or("未找到 sherpa-onnx-offline-websocket-server，将回退至单次进程模式")?;
    let model_dir = voice::native_model_dir(&model_id)
        .ok_or_else(|| format!("本地原生语音模型 {model_id} 尚未安装"))?;

    let port = allocate_loopback_port()?;
    let lang = normalized_server_lang(cfg);
    let log_file =
        std::env::temp_dir().join(format!("lyon-voice-daemon-{}.log", std::process::id()));

    let mut cmd = Command::new(&bin);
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
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2);
    cmd.arg(format!("--port={port}"))
        .arg(format!("--num-threads={threads}"))
        .arg("--num-work-threads=2")
        .arg("--max-batch-size=2")
        .arg(format!("--log-file={}", log_file.display()));

    if spec.kind == "sensevoice" {
        let model_file =
            voice::sense_voice_model_file(&model_dir).ok_or("未找到 SenseVoice 模型文件")?;
        let tokens_file =
            voice::sense_voice_tokens_file(&model_dir).ok_or("未找到 SenseVoice tokens.txt")?;
        let sv_lang = match lang.as_str() {
            "zh" | "en" | "ja" | "ko" | "yue" => lang.as_str(),
            _ => "auto",
        };
        cmd.arg(format!("--sense-voice-model={}", model_file.display()))
            .arg(format!("--tokens={}", tokens_file.display()))
            .arg(format!("--sense-voice-language={sv_lang}"))
            .arg("--sense-voice-use-itn=true");
    } else {
        let (enc, dec, tok) = voice::whisper_model_files(&model_dir)
            .ok_or("未找到 Whisper encoder.onnx / decoder.onnx / tokens.txt")?;
        cmd.arg(format!("--whisper-encoder={}", enc.display()))
            .arg(format!("--whisper-decoder={}", dec.display()))
            .arg(format!("--tokens={}", tok.display()));
        if lang != "auto" {
            cmd.arg(format!("--whisper-language={lang}"));
        }
        if cfg.translate_to.trim().eq_ignore_ascii_case("en") {
            cmd.arg("--whisper-task=translate");
        }
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: prctl and getppid are async-signal-safe; the hook runs between fork and exec.
        // The child is spawned by the long-lived owner thread in spawn_daemon_child, so
        // PDEATHSIG follows process exit instead of a short-lived caller thread's exit.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may have died before prctl took effect.
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }

    let child = spawn_daemon_child(cmd)
        .map_err(|e| format!("启动常驻语音服务失败：{e}"))?;
    Ok(ResidentServer {
        child,
        port,
        model_id,
        language: lang,
        started_at: Instant::now(),
        last_used: Instant::now(),
        requests_served: 0,
    })
}

enum ReadyState {
    Ready,
    Exited,
    Stopped,
    TimedOut,
}

async fn wait_ws_ready(port: u16, pid: u32, timeout: Duration) -> ReadyState {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        {
            let mut guard = daemon_slot().lock().unwrap();
            match guard.as_mut() {
                Some(srv) if srv.child.id() == pid => {
                    if !srv.is_alive() {
                        return ReadyState::Exited;
                    }
                }
                _ => return ReadyState::Stopped,
            }
        }
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return ReadyState::Ready;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ReadyState::TimedOut
}

/// Ensures the resident voice daemon is running for `cfg` and returns its localhost port.
pub async fn ensure_daemon_running(cfg: &voice::VoiceConfig) -> Result<(u16, String)> {
    let want_model = voice::preferred_native_model_id(cfg).to_owned();
    let want_lang = normalized_server_lang(cfg);
    let _serial = ensure_lock().lock().await;

    // Check if already alive with matching model & language.
    let existing = {
        let mut guard = daemon_slot().lock().unwrap();
        if let Some(ref mut srv) = *guard {
            if srv.is_alive() && srv.model_id == want_model && srv.language == want_lang {
                srv.last_used = Instant::now();
                Some((srv.port, srv.model_id.clone()))
            } else {
                srv.stop();
                *guard = None;
                None
            }
        } else {
            None
        }
    };
    if let Some(pair) = existing {
        if tokio::net::TcpStream::connect(("127.0.0.1", pair.0))
            .await
            .is_ok()
        {
            return Ok(pair);
        }
        let mut guard = daemon_slot().lock().unwrap();
        if let Some(mut srv) = guard.take() {
            srv.stop();
        }
    }

    // Spawn a fresh daemon (first time or after model/lang change). If it exits
    // before listening, another process may have taken the probed port, so retry
    // with a fresh port instead of leaving callers waiting on a dead child.
    const MAX_ATTEMPTS: usize = 3;
    let mut last_error = None;
    for _ in 0..MAX_ATTEMPTS {
        let srv = spawn_ws_server(cfg)?;
        let port = srv.port;
        let model_id = srv.model_id.clone();
        let pid = srv.child.id();
        {
            let mut guard = daemon_slot().lock().unwrap();
            if let Some(mut old) = guard.take() {
                old.stop();
            }
            *guard = Some(srv);
        }
        match wait_ws_ready(port, pid, Duration::from_secs(12)).await {
            ReadyState::Ready => return Ok((port, model_id)),
            ReadyState::Exited => {
                let mut guard = daemon_slot().lock().unwrap();
                if guard.as_ref().is_some_and(|srv| srv.child.id() == pid) {
                    if let Some(mut dead) = guard.take() {
                        dead.stop();
                    }
                }
                last_error = Some(format!("常驻语音引擎启动失败（端口 {port} 不可用）"));
            }
            ReadyState::Stopped => return Err("常驻语音引擎启动已取消".into()),
            ReadyState::TimedOut => {
                let mut guard = daemon_slot().lock().unwrap();
                if guard.as_ref().is_some_and(|srv| srv.child.id() == pid) {
                    if let Some(mut timed_out) = guard.take() {
                        timed_out.stop();
                    }
                }
                return Err("常驻语音引擎启动超时".into());
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| "常驻语音引擎启动失败".into())
        .into())
}

/// Returns the resident daemon port immediately ONLY if it is already warm and listening.
pub fn warm_daemon_port(cfg: &voice::VoiceConfig) -> Option<(u16, String)> {
    let want_model = voice::preferred_native_model_id(cfg);
    let want_lang = normalized_server_lang(cfg);
    let mut guard = daemon_slot().lock().ok()?;
    let srv = guard.as_mut()?;
    if srv.is_alive() && srv.model_id == want_model && srv.language == want_lang {
        Some((srv.port, srv.model_id.clone()))
    } else {
        None
    }
}

/// Pre-warms the resident voice daemon in the background (non-blocking) when recording starts.
pub fn prewarm_in_background(runtime: &tokio::runtime::Handle, cfg: voice::VoiceConfig) {
    if !cfg.source.eq_ignore_ascii_case("local")
        && !cfg.needs_initial_setup()
        && cfg.external_configured()
    {
        return;
    }
    if warm_daemon_port(&cfg).is_some() {
        return;
    }
    if sherpa_ws_server_path().is_none()
        || voice::native_model_dir(voice::preferred_native_model_id(&cfg)).is_none()
    {
        return;
    }
    if WARMING.swap(true, Ordering::SeqCst) {
        return;
    }
    runtime.spawn(async move {
        let _ = ensure_daemon_running(&cfg).await;
        WARMING.store(false, Ordering::SeqCst);
    });
}

/// Stops the resident voice daemon cleanly and frees its RAM.
pub fn stop_daemon() {
    if let Ok(mut guard) = daemon_slot().lock()
        && let Some(mut srv) = guard.take()
    {
        srv.stop();
    }
}

/// Human-readable resident daemon status line for `/voice daemon status` and `/doctor`.
pub fn daemon_status() -> String {
    if let Ok(mut guard) = daemon_slot().lock()
        && let Some(ref mut srv) = *guard
    {
        if srv.is_alive() {
            let up_s = srv.started_at.elapsed().as_secs();
            return format!(
                "运行中（常驻热内存 · 模型 {} · 语种 {} · 127.0.0.1:{} · 已处理 {} 次 · 运行 {}s）",
                srv.model_id, srv.language, srv.port, srv.requests_served, up_s
            );
        }
        *guard = None;
    }
    if WARMING.load(Ordering::Relaxed) {
        "正在后台预热加载模型…".into()
    } else if sherpa_ws_server_path().is_some() {
        "待机（首次录音自动常驻热启，0ms 二次加载）".into()
    } else {
        "未安装常驻运行时（将使用标准单次模式）".into()
    }
}

// ============================================================================
// 2. Pure-Rust Zero-Dependency RFC-6455 WebSocket Client (Loopback & Realtime)
// ============================================================================

/// Encodes a single masked RFC-6455 client frame (opcode 0x01=text, 0x02=binary, 0x08=close).
pub fn encode_ws_client_frame(opcode: u8, payload: &[u8], mask_key: [u8; 4]) -> Vec<u8> {
    let len = payload.len();
    let mut frame = Vec::with_capacity(len + 14);
    frame.push(0x80 | (opcode & 0x0F)); // FIN=1
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= 65535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask_key);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask_key[i & 3]);
    }
    frame
}

/// Reads one WebSocket frame (supports unmasked server frames, fragmentation, and ping/close).
async fn read_ws_message(stream: &mut tokio::net::TcpStream) -> Result<String> {
    let mut full = Vec::new();
    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await?;
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7F) as u64;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await?;
            len = u16::from_be_bytes(ext) as u64;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await?;
            len = u64::from_be_bytes(ext);
        }
        if len > 4 * 1024 * 1024 {
            return Err("WebSocket 响应帧过大".into());
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0u8; len as usize];
        if len > 0 {
            stream.read_exact(&mut payload).await?;
        }
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        match opcode {
            0x08 => break, // Close
            0x09 => {
                // Ping -> reply Pong
                let pong = encode_ws_client_frame(0x0A, &payload, [0x4c, 0x59, 0x4f, 0x4e]);
                let _ = stream.write_all(&pong).await;
                continue;
            }
            0x0A => continue, // Pong
            0x01 | 0x02 | 0x00 => {
                full.extend_from_slice(&payload);
                if fin {
                    break;
                }
            }
            _ => continue,
        }
    }
    Ok(String::from_utf8_lossy(&full).into_owned())
}

/// Sends raw PCM16 mono samples to the warm resident `sherpa-onnx-offline-websocket-server`
/// and returns `(text, detected_language, backend_label)` in ~80–350ms!
pub async fn transcribe_pcm_warm(
    samples: &[i16],
    sample_rate: u32,
    cfg: &voice::VoiceConfig,
) -> Result<(String, String, String)> {
    let (port, model_id) = ensure_daemon_running(cfg).await?;
    let mut stream = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| "连接常驻语音服务超时")??;
    let _ = stream.set_nodelay(true);

    // RFC-6455 HTTP/1.1 Upgrade handshake
    let req = format!(
        "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: bHlvbjAxMjM0NTY3ODkwMQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;

    let mut resp_buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(3), async {
        while !resp_buf.ends_with(b"\r\n\r\n") && resp_buf.len() < 4096 {
            stream.read_exact(&mut byte).await?;
            resp_buf.push(byte[0]);
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| "常驻语音服务握手超时")??;

    let hdr_str = String::from_utf8_lossy(&resp_buf);
    if !hdr_str.contains("101") {
        return Err(format!(
            "常驻语音服务握手失败: {}",
            hdr_str.lines().next().unwrap_or("")
        )
        .into());
    }

    // Sherpa-ONNX offline websocket protocol: <i32 sample_rate><i32 num_bytes><f32 samples...>
    let num_bytes = (samples.len() * 4) as i32;
    let mut payload = Vec::with_capacity(8 + samples.len() * 4);
    payload.extend_from_slice(&(sample_rate as i32).to_le_bytes());
    payload.extend_from_slice(&num_bytes.to_le_bytes());
    for &s in samples {
        let f = s as f32 / 32768.0;
        payload.extend_from_slice(&f.to_le_bytes());
    }

    let mask = [0x37, 0xFA, 0x21, 0x3D];
    let frame = encode_ws_client_frame(0x02, &payload, mask);
    stream.write_all(&frame).await?;

    let raw_reply = tokio::time::timeout(Duration::from_secs(15), read_ws_message(&mut stream))
        .await
        .map_err(|_| "常驻语音解码超时")??;

    // Gracefully signal completion to the server worker
    let done = encode_ws_client_frame(0x01, b"Done", mask);
    let _ = stream.write_all(&done).await;

    if let Ok(mut guard) = daemon_slot().lock()
        && let Some(ref mut srv) = *guard
    {
        srv.last_used = Instant::now();
        srv.requests_served = srv.requests_served.saturating_add(1);
    }

    parse_transcribe_reply(&raw_reply, &model_id)
}

/// Parses a raw daemon reply into `(text, detected_language, backend_label)`.
fn parse_transcribe_reply(raw: &str, model_id: &str) -> Result<(String, String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("常驻语音引擎返回空结果".into());
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(txt) = val["text"].as_str()
    {
        let lang = val["lang"]
            .as_str()
            .unwrap_or_default()
            .trim_matches(|c| matches!(c, '<' | '|' | '>'))
            .to_owned();
        let cleaned = voice::strip_sensevoice_tags(txt);
        if cleaned.is_empty() {
            return Err("常驻语音引擎未检测到有效人声".into());
        }
        return Ok((cleaned, lang, format!("daemon:{model_id}")));
    }
    let cleaned = voice::strip_sensevoice_tags(trimmed);
    if cleaned.is_empty() {
        return Err("常驻语音引擎未检测到有效人声".into());
    }
    Ok((cleaned, String::new(), format!("daemon:{model_id}")))
}

/// Fast non-blocking partial preview decode using ONLY an already-warm resident daemon.
/// Returns `None` immediately if the daemon is not yet warm or speech is too short.
pub async fn preview_partial_warm(
    samples: &[i16],
    sample_rate: u32,
    cfg: &voice::VoiceConfig,
) -> Option<String> {
    if samples.len() < (sample_rate as usize / 3) {
        return None;
    }
    warm_daemon_port(cfg)?;
    let (text, _, _) = transcribe_pcm_warm(samples, sample_rate, cfg).await.ok()?;
    voice::filter_hallucination(&text)
}

/// Parses 16-bit mono PCM samples out of a standard RIFF/WAVE buffer (for warm daemon reuse on WAV files).
pub fn extract_pcm16_wav(bytes: &[u8]) -> Option<(Vec<i16>, u32)> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let audio_fmt = u16::from_le_bytes([bytes[20], bytes[21]]);
    let channels = u16::from_le_bytes([bytes[22], bytes[23]]);
    let sample_rate = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
    let bits_per_sample = u16::from_le_bytes([bytes[34], bytes[35]]);
    if audio_fmt != 1 || channels != 1 || bits_per_sample != 16 || sample_rate == 0 {
        return None;
    }
    // Locate the `data` chunk (usually at offset 36, may follow metadata chunks)
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if id == b"data" {
            let end = (pos + sz).min(bytes.len());
            let slice = &bytes[pos..end];
            let mut out = Vec::with_capacity(slice.len() / 2);
            for pair in slice.chunks_exact(2) {
                out.push(i16::from_le_bytes([pair[0], pair[1]]));
            }
            return Some((out, sample_rate));
        }
        pos = pos.saturating_add(sz + (sz & 1));
    }
    None
}

// ============================================================================
// 3. Deterministic Zero-Latency Offline Workspace & Developer Term Restorer
// ============================================================================

/// High-precision, 0ms, 100% offline post-processor that restores developer terms,
/// custom glossary words, and workspace filenames without ever calling an external LLM.
pub fn restore_workspace_terms(raw: &str, workspace: Option<&Path>) -> String {
    let mut text = raw.trim().to_owned();
    if text.is_empty() {
        return text;
    }

    // 1. Common Chinese ASR homophones for core developer/Lyon terms (high-precision only)
    const PHONETIC_FIXES: &[(&str, &str)] = &[
        ("莱昂", "Lyon"),
        ("来昂", "Lyon"),
        ("吉特哈布", "GitHub"),
        ("吉特哈勃", "GitHub"),
        ("吉梯", "Gitee"),
        ("卡狗", "cargo"),
        ("派森", "Python"),
        ("多克尔", "Docker"),
        ("特米诺", "terminal"),
        ("麦克风设置", "麦克风设置"),
    ];
    for &(from, to) in PHONETIC_FIXES {
        if text.contains(from) {
            text = text.replace(from, to);
        }
    }

    // 2. Restore exact casing of user glossary terms & workspace top-level files
    let mut canon_terms: Vec<String> = voice::load_glossary();
    if let Some(root) = workspace
        && let Ok(rd) = std::fs::read_dir(root)
    {
        for e in rd.flatten().take(48) {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.')
                && name.len() >= 3
                && name.len() <= 40
                && !matches!(name.as_str(), "target" | "node_modules" | "dist" | "build")
            {
                canon_terms.push(name);
            }
        }
    }
    for core in [
        "Lyon",
        "GitHub",
        "Gitee",
        "Cargo.toml",
        "README.md",
        "MCP",
        "SSH",
        "API",
        "Rust",
        "macOS",
        "Linux",
        "Windows",
        "PowerShell",
        "Docker",
        "JSON",
        "YAML",
    ] {
        canon_terms.push(core.to_owned());
    }

    // Case-insensitive whole-ASCII-word replacement (never breaks substrings of larger identifiers)
    for term in &canon_terms {
        if !term.is_ascii() || term.len() < 3 {
            continue;
        }
        text = replace_ascii_token_ci(&text, term);
    }

    // 3. Clean stray spaces between consecutive CJK characters (common SenseVoice artifact)
    clean_cjk_spacing(&text)
}

fn replace_ascii_token_ci(input: &str, canonical: &str) -> String {
    let lower_in = input.to_ascii_lowercase();
    let lower_pat = canonical.to_ascii_lowercase();
    if !lower_in.contains(&lower_pat) {
        return input.to_owned();
    }
    let in_bytes = input.as_bytes();
    let pat_len = lower_pat.len();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower_in[cursor..].find(&lower_pat) {
        let start = cursor + rel;
        let end = start + pat_len;
        let prev_is_word = start > 0 && is_ident_byte(in_bytes[start - 1]);
        let next_is_word = end < in_bytes.len() && is_ident_byte(in_bytes[end]);
        out.push_str(&input[cursor..start]);
        if !prev_is_word && !next_is_word {
            out.push_str(canonical);
        } else {
            out.push_str(&input[start..end]);
        }
        cursor = end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn clean_cjk_spacing(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    for i in 0..chars.len() {
        let c = chars[i];
        if c == ' ' && i > 0 && i + 1 < chars.len() && is_cjk(chars[i - 1]) && is_cjk(chars[i + 1])
        {
            continue;
        }
        out.push(c);
    }
    out.trim().to_owned()
}

// ============================================================================
// 4. Zero-Dependency Cross-Platform Native TTS Speaker (Instant Barge-In Stop)
// ============================================================================

fn speaker_slot() -> &'static Mutex<Option<Child>> {
    static SLOT: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Strips markdown, code blocks, URLs, and ANSI sequences, returning a crisp 1–2 sentence
/// spoken summary (<=160 chars) so TTS sounds natural and never drones through logs.
pub fn summarize_for_speech(markdown: &str) -> String {
    let mut cleaned = String::new();
    let mut in_code = false;
    for raw_line in markdown.lines() {
        let t = raw_line.trim();
        if t.starts_with("```") || t.starts_with("───") {
            in_code = !in_code;
            continue;
        }
        if in_code || t.is_empty() {
            continue;
        }
        // Skip markdown tables, horizontal rules, and pure box-drawing lines
        if t.starts_with('|')
            || t.chars()
                .all(|c| matches!(c, '-' | '=' | '─' | '━' | '═' | '│' | ' '))
        {
            continue;
        }
        let line = t
            .trim_start_matches(['#', '*', '-', '•', '▸', '✓', '⚡', '>', ' '])
            .replace("**", "")
            .replace('`', "");
        // Strip markdown links [label](url) -> label
        let mut no_links = String::with_capacity(line.len());
        let mut rest = line.as_str();
        while let Some(open) = rest.find('[') {
            no_links.push_str(&rest[..open]);
            let after_open = &rest[open + 1..];
            if let Some(mid) = after_open.find("](")
                && let Some(close) = after_open[mid + 2..].find(')')
            {
                no_links.push_str(&after_open[..mid]);
                rest = &after_open[mid + 2 + close + 1..];
                continue;
            }
            no_links.push('[');
            rest = after_open;
        }
        no_links.push_str(rest);
        let piece = no_links.trim();
        if !piece.is_empty() {
            if !cleaned.is_empty() {
                cleaned.push(' ');
            }
            cleaned.push_str(piece);
            if cleaned.chars().count() >= 150 {
                break;
            }
        }
    }
    // Truncate cleanly at a sentence boundary near 140 chars
    let mut out = String::new();
    let mut sentences = 0usize;
    for ch in cleaned.chars() {
        out.push(ch);
        if matches!(ch, '。' | '！' | '？' | '.' | '!' | '?') {
            sentences += 1;
            if sentences >= 2 || out.chars().count() >= 90 {
                break;
            }
        }
        if out.chars().count() >= 160 {
            break;
        }
    }
    out.trim().to_owned()
}

/// Immediately interrupts any in-flight spoken reply (for Esc, keypress, or voice barge-in).
pub fn stop_speaking() {
    if let Ok(mut guard) = speaker_slot().lock()
        && let Some(mut child) = guard.take()
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub fn is_speaking() -> bool {
    if let Ok(mut guard) = speaker_slot().lock()
        && let Some(ref mut child) = *guard
    {
        if matches!(child.try_wait(), Ok(None)) {
            return true;
        }
        *guard = None;
    }
    false
}

/// Speaks a concise summary asynchronously using the OS native voice synthesizer.
/// Never blocks the terminal UI and can be interrupted in <5ms by `stop_speaking()`.
pub fn speak_async(text: &str) {
    let summary = summarize_for_speech(text);
    if summary.is_empty() {
        return;
    }
    stop_speaking();

    #[cfg(target_os = "macos")]
    let child = Command::new("say")
        .arg(&summary)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok();

    #[cfg(windows)]
    let child = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let escaped = summary.replace('\'', "''");
        let ps = format!(
            "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.Rate = 1; $s.Speak('{escaped}')"
        );
        Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let child = {
        let try_bin = |bin: &str, args: &[&str]| {
            Command::new(bin)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        };
        try_bin("spd-say", &[&summary])
            .or_else(|| try_bin("espeak-ng", &[&summary]))
            .or_else(|| try_bin("espeak", &[&summary]))
    };

    if let Some(c) = child
        && let Ok(mut guard) = speaker_slot().lock()
    {
        *guard = Some(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_frame_encoder_handles_small_and_medium_payloads() {
        let mask = [0x11, 0x22, 0x33, 0x44];
        let small = encode_ws_client_frame(0x01, b"Done", mask);
        assert_eq!(small[0], 0x81);
        assert_eq!(small[1], 0x80 | 4);
        assert_eq!(&small[2..6], &mask);
        let unmasked: Vec<u8> = small[6..]
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i & 3])
            .collect();
        assert_eq!(unmasked, b"Done");

        let med_payload = vec![0xABu8; 300];
        let med = encode_ws_client_frame(0x02, &med_payload, mask);
        assert_eq!(med[0], 0x82);
        assert_eq!(med[1], 0x80 | 126);
        assert_eq!(u16::from_be_bytes([med[2], med[3]]), 300);
        assert_eq!(med.len(), 2 + 2 + 4 + 300);
    }

    #[test]
    fn workspace_term_restorer_fixes_phonetics_casing_and_cjk_spacing() {
        let tmp = std::env::temp_dir().join(format!("lyon-ws-terms-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let _ = std::fs::write(tmp.join("Cargo.toml"), "");
        let _ = std::fs::write(tmp.join("voice_daemon.rs"), "");

        let out = restore_workspace_terms(
            "帮 我 看 一 下 莱昂 的 cargo.toml 和 github 同步",
            Some(&tmp),
        );
        assert!(out.contains("Lyon"), "got: {out}");
        assert!(out.contains("Cargo.toml"), "got: {out}");
        assert!(out.contains("GitHub"), "got: {out}");
        assert!(
            out.contains("帮我看一下"),
            "CJK spacing should collapse: {out}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn speech_summarizer_strips_markdown_tables_and_code_blocks() {
        let md = "## 检查结果\n\n磁盘剩余 **437 GB**，运行正常。\n```bash\ndf -h\n```\n| col | val |\n|---|---|\n| a | b |\n无需清理，[查看详情](https://example.com)。";
        let spoken = summarize_for_speech(md);
        assert!(!spoken.contains("```"));
        assert!(!spoken.contains("df -h"));
        assert!(!spoken.contains("https://"));
        assert!(spoken.contains("437 GB"), "got: {spoken}");
    }

    #[test]
    fn extract_pcm16_wav_roundtrips_encoded_samples() {
        let samples = vec![0i16, 1000, -1000, 12345, -23456];
        let wav = voice::encode_wav(&samples, 16_000);
        let (decoded, sr) = extract_pcm16_wav(&wav).expect("valid wav");
        assert_eq!(sr, 16_000);
        assert_eq!(decoded, samples);
    }

    #[test]
    fn tri44_parse_reply_rejects_empty_and_strips_tags() {
        assert!(parse_transcribe_reply("", "m").is_err(), "empty reply");
        // A parsed-but-empty `text` must error instead of falling back to plain JSON.
        assert!(parse_transcribe_reply(r#"{"text":"","lang":"zh"}"#, "m").is_err());
        // A pure-tag JSON `text` is likewise not a valid utterance.
        assert!(parse_transcribe_reply(r#"{"text":"<|zh|><|en|>","lang":"zh"}"#, "m").is_err());

        let (text, lang, label) =
            parse_transcribe_reply(r#"{"text":"<|zh|>你好 世界","lang":"zh"}"#, "m").expect("valid json");
        assert_eq!(text, "你好 世界");
        assert_eq!(lang, "zh");
        assert_eq!(label, "daemon:m");

        let (text, lang, label) = parse_transcribe_reply("  hello world  ", "m").expect("plain text");
        assert_eq!(text, "hello world");
        assert_eq!(lang, "");
        assert_eq!(label, "daemon:m");
    }

    #[cfg(target_os = "linux")]
    mod fs_p1_046 {
        use super::super::{ensure_daemon_running, stop_daemon};
        use crate::voice;
        use std::{
            ffi::{OsStr, OsString},
            fs::{self, OpenOptions},
            io::Write,
            os::unix::fs::PermissionsExt,
            path::{Path, PathBuf},
            sync::atomic::{AtomicU64, Ordering},
            time::{Duration, Instant},
        };

        const FAKE_DAEMON_TEST: &str =
            "voice_daemon::tests::fs_p1_046::fp1046_fake_daemon_entry";
        const ORPHAN_TEST: &str =
            "voice_daemon::tests::fs_p1_046::fp1046_orphan_daemon_dies_with_parent";
        const ENV_KEYS: &[&str] = &[
            "XDG_DATA_HOME",
            "LYON_TEST_FS_P1_046_SPAWN_LOG",
            "LYON_TEST_FS_P1_046_PID_FILE",
            "LYON_TEST_FS_P1_046_FAIL_ONCE",
            "LYON_TEST_FS_P1_046_DELAY_MS",
            "LYON_TEST_FS_P1_046_DAEMON",
            "LYON_TEST_FS_P1_046_ARGS",
            "LYON_TEST_FS_P1_046_DRIVER",
        ];
        static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

        struct Fixture {
            root: PathBuf,
            saved: Vec<(&'static str, Option<OsString>)>,
        }

        impl Fixture {
            fn new(tag: &str) -> Self {
                stop_daemon();
                let saved = ENV_KEYS
                    .iter()
                    .map(|key| (*key, std::env::var_os(key)))
                    .collect();
                let seq = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
                let root = std::env::temp_dir().join(format!(
                    "lyon-fp1046-{tag}-{}-{seq}",
                    std::process::id()
                ));
                let _ = fs::remove_dir_all(&root);
                let xdg = root.join("xdg");
                let voice_root = xdg.join("lyon").join("voice");
                let bin_dir = voice_root.join("runtime").join("bin");
                let model_dir = voice_root.join("models").join("sensevoice-small");
                fs::create_dir_all(&bin_dir).unwrap();
                fs::create_dir_all(&model_dir).unwrap();
                fs::write(model_dir.join("model.int8.onnx"), b"fake-model").unwrap();
                fs::write(model_dir.join("tokens.txt"), b"fake-tokens").unwrap();
                let exe = std::env::current_exe().unwrap();
                let exe = exe.to_string_lossy();
                let script = format!(
                    "#!/bin/sh\nLYON_TEST_FS_P1_046_ARGS=\"$*\"\nexport LYON_TEST_FS_P1_046_ARGS\nexport LYON_TEST_FS_P1_046_DAEMON=1\nexec {} --exact {}\n",
                    sh_quote(&exe),
                    sh_quote(FAKE_DAEMON_TEST)
                );
                let bin = bin_dir.join("sherpa-onnx-offline-websocket-server");
                fs::write(&bin, script).unwrap();
                fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
                let spawn_log = root.join("spawns.log");
                let pid_file = root.join("daemon.pid");
                // SAFETY: fs-p1-046 tests run one at a time and restore every variable on drop.
                unsafe {
                    std::env::set_var("XDG_DATA_HOME", &xdg);
                    std::env::set_var("LYON_TEST_FS_P1_046_SPAWN_LOG", &spawn_log);
                    std::env::set_var("LYON_TEST_FS_P1_046_PID_FILE", &pid_file);
                    for key in [
                        "LYON_TEST_FS_P1_046_FAIL_ONCE",
                        "LYON_TEST_FS_P1_046_DELAY_MS",
                        "LYON_TEST_FS_P1_046_DAEMON",
                        "LYON_TEST_FS_P1_046_ARGS",
                        "LYON_TEST_FS_P1_046_DRIVER",
                    ] {
                        std::env::remove_var(key);
                    }
                }
                Self { root, saved }
            }

            fn set_env(&self, key: &'static str, value: impl AsRef<OsStr>) {
                debug_assert!(ENV_KEYS.contains(&key));
                // SAFETY: see Fixture::new.
                unsafe { std::env::set_var(key, value); }
            }

            fn reap_spawned(&self) {
                let Some(exe) = std::env::current_exe().ok() else {
                    return;
                };
                let log = fs::read_to_string(self.root.join("spawns.log")).unwrap_or_default();
                for line in log.lines() {
                    let Some(pid) = line
                        .split_whitespace()
                        .next()
                        .and_then(|pid| pid.parse::<i32>().ok())
                    else {
                        continue;
                    };
                    if our_daemon_running(pid, &exe) {
                        // SAFETY: pid came from our isolated fake daemon's own spawn log.
                        unsafe { libc::kill(pid, libc::SIGKILL); }
                    }
                }
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                stop_daemon();
                self.reap_spawned();
                for (key, value) in self.saved.drain(..) {
                    // SAFETY: see Fixture::new.
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(key, value),
                            None => std::env::remove_var(key),
                        }
                    }
                }
                let _ = fs::remove_dir_all(&self.root);
            }
        }

        fn sh_quote(value: &str) -> String {
            format!("'{}'", value.replace('\'', "'\\''"))
        }

        fn spawned_pids(fx: &Fixture) -> Vec<i32> {
            fs::read_to_string(fx.root.join("spawns.log"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.split_whitespace().next()?.parse::<i32>().ok())
                .collect()
        }

        fn our_daemon_running(pid: i32, exe: &Path) -> bool {
            let Ok(actual) = fs::read_link(format!("/proc/{pid}/exe")) else {
                return false;
            };
            let expected = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
            if actual.as_path() != exe && actual.as_path() != expected.as_path() {
                return false;
            }
            let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            let Some((_, rest)) = stat.rsplit_once(')') else {
                return false;
            };
            !matches!(rest.trim_start().chars().next(), None | Some('Z' | 'X'))
        }

        fn run_fake_daemon() -> ! {
            let args = std::env::var("LYON_TEST_FS_P1_046_ARGS").unwrap_or_default();
            let port = args
                .split_whitespace()
                .find_map(|arg| arg.strip_prefix("--port="))
                .and_then(|value| value.parse::<u16>().ok())
                .expect("fake daemon --port argument");
            if let Ok(log) = std::env::var("LYON_TEST_FS_P1_046_SPAWN_LOG")
                && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log)
            {
                let line = format!("{} {port}\n", std::process::id());
                let _ = file.write_all(line.as_bytes());
            }
            if let Ok(marker) = std::env::var("LYON_TEST_FS_P1_046_FAIL_ONCE")
                && !Path::new(&marker).exists()
            {
                let _ = fs::write(marker, port.to_string());
                std::process::exit(23);
            }
            if let Ok(pid_file) = std::env::var("LYON_TEST_FS_P1_046_PID_FILE") {
                let _ = fs::write(pid_file, std::process::id().to_string());
            }
            if let Ok(ms) = std::env::var("LYON_TEST_FS_P1_046_DELAY_MS")
                && let Ok(ms) = ms.parse::<u64>()
            {
                std::thread::sleep(Duration::from_millis(ms));
            }
            let listener =
                std::net::TcpListener::bind(("127.0.0.1", port)).expect("bind fake daemon");
            for stream in listener.incoming() {
                if let Ok(stream) = stream {
                    drop(stream);
                }
            }
            unreachable!()
        }

        fn run_driver() -> ! {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("driver runtime");
            let cfg = voice::VoiceConfig::default();
            match runtime.block_on(ensure_daemon_running(&cfg)) {
                Ok(_) => unsafe { libc::_exit(0) },
                Err(error) => {
                    eprintln!("driver setup failed: {error}");
                    unsafe { libc::_exit(3) }
                }
            }
        }

        #[test]
        fn fp1046_fake_daemon_entry() {
            if std::env::var_os("LYON_TEST_FS_P1_046_DAEMON").is_none() {
                return;
            }
            run_fake_daemon();
        }

        #[test]
        fn fp1046_port_conflict_retries_fresh_port() {
            if crate::run_env_fixture_in_child() { return; }
            let fx = Fixture::new("retry");
            fx.set_env("LYON_TEST_FS_P1_046_FAIL_ONCE", fx.root.join("fail.once"));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
            let cfg = voice::VoiceConfig::default();
            let (port, _) = runtime
                .block_on(ensure_daemon_running(&cfg))
                .expect("second attempt starts the daemon");
            let pids = spawned_pids(&fx);
            assert!(
                pids.len() >= 2,
                "expected a fresh spawn after the early exit, got {pids:?}"
            );
            assert!(
                std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
                "daemon on port {port} is not listening"
            );
        }

        #[test]
        fn fp1046_concurrent_ensure_shares_one_daemon() {
            if crate::run_env_fixture_in_child() { return; }
            let fx = Fixture::new("concurrent");
            fx.set_env("LYON_TEST_FS_P1_046_DELAY_MS", "180");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
            let cfg = voice::VoiceConfig::default();
            let (first, second) = runtime.block_on(async {
                tokio::join!(
                    ensure_daemon_running(&cfg),
                    ensure_daemon_running(&cfg)
                )
            });
            let first = first.expect("first caller gets a daemon");
            let second = second.expect("second caller gets a daemon");
            assert_eq!(first.0, second.0, "both callers share the same daemon port");
            let pids = spawned_pids(&fx);
            assert_eq!(pids.len(), 1, "only one daemon should spawn, got {pids:?}");
            assert!(
                std::net::TcpStream::connect(("127.0.0.1", first.0)).is_ok(),
                "shared daemon on port {} is not listening",
                first.0
            );
        }

        #[test]
        fn fp1046_short_lived_caller_thread_keeps_daemon() {
            if crate::run_env_fixture_in_child() { return; }
            let fx = Fixture::new("caller-thread");
            let port = std::thread::spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("caller runtime");
                let cfg = voice::VoiceConfig::default();
                runtime
                    .block_on(ensure_daemon_running(&cfg))
                    .map(|(port, _)| port)
                    .expect("daemon ready in short-lived caller")
            })
            .join()
            .expect("caller thread finished");
            std::thread::sleep(Duration::from_millis(150));
            let exe = std::env::current_exe().unwrap();
            let pids = spawned_pids(&fx);
            assert_eq!(pids.len(), 1, "expected one daemon, got {pids:?}");
            assert!(
                our_daemon_running(pids[0], &exe),
                "daemon {} died when its short-lived caller thread exited",
                pids[0]
            );
            assert!(
                std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
                "daemon on port {port} should still listen after caller thread exit"
            );
        }

        #[test]
        fn fp1046_orphan_daemon_dies_with_parent() {
            if crate::run_env_fixture_in_child() { return; }
            if std::env::var_os("LYON_TEST_FS_P1_046_DRIVER").is_some() {
                run_driver();
            }
            let fx = Fixture::new("orphan");
            let exe = std::env::current_exe().unwrap();
            let status = std::process::Command::new(&exe)
                .args(["--exact", ORPHAN_TEST])
                .env("LYON_TEST_FS_P1_046_DRIVER", "1")
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(0), "driver process failed: {status}");
            let pid = fs::read_to_string(fx.root.join("daemon.pid"))
                .expect("fake daemon wrote its pid")
                .trim()
                .parse::<i32>()
                .expect("daemon pid");
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut running = our_daemon_running(pid, &exe);
            while running && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
                running = our_daemon_running(pid, &exe);
            }
            assert!(!running, "daemon {pid} survived its parent's abnormal exit");
        }
    }
}
