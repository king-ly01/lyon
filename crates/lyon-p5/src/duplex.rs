//! Personal M6 `desktop-duplex` Voice & Meeting Mode.
//!
//! - Zero modifications to M1–M5 or `/voice` V3!
//! - Hot-swappable provider codecs: GPT-4o Realtime (`OpenAiRealtime`), Gemini Live (`GeminiLive`),
//!   and Qwen-Omni (`QwenOmni`), strictly validated against `lyon-contracts/rust` `DuplexFrame`.
//! - `<15ms` deterministic System-1 reflex router + `<200ms` voice Barge-In emergency brake
//!   (wired directly to `ManagedDesktopClient::duplex_barge_in` when connected to `lyon-desktopd`).
//! - `0..=4` FPS adaptive visual stream (zero-frame / zero-token when screen is idle).
//! - Bounded-memory `PersonalMeetingSession` with speaker transcripts, action-item extraction,
//!   and workspace-confined `ConfinedDir` atomic Markdown export.

use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use lyon_codeintel::ConfinedDir;
use lyon_contracts::desktop::{DuplexChannel, DuplexFrame, Rect};
use lyon_contracts::validate;
use lyon_desktop_client::ManagedDesktopClient;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;

pub const MAX_VISUAL_FPS_BUDGET: u32 = 4;
pub const MAX_BARGE_IN_CANCEL_MS: u32 = 200;
pub const DEFAULT_MEETING_MAX_SEGMENTS: usize = 2048;
pub const DEFAULT_MEETING_MAX_SEGMENT_CHARS: usize = 4096;

static MEETING_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplexProvider {
    OpenAiRealtime,
    GeminiLive,
    QwenOmni,
}

impl DuplexProvider {
    pub fn parse(raw: &str) -> io::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" | "gpt-4o" | "gpt4o" | "openai_realtime" | "gpt-4o-realtime" => {
                Ok(Self::OpenAiRealtime)
            }
            "gemini" | "gemini_live" | "gemini-live" => Ok(Self::GeminiLive),
            "qwen" | "qwen_omni" | "qwen-omni" => Ok(Self::QwenOmni),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported M6 duplex provider `{other}` (expected openai_realtime | gemini_live | qwen_omni)"),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiRealtime => "openai_realtime",
            Self::GeminiLive => "gemini_live",
            Self::QwenOmni => "qwen_omni",
        }
    }
}

/// Validates a canonical `DuplexFrame` fail-closed against `lyon-contracts/rust` `desktop.DuplexFrame`.
pub fn validate_duplex_frame(frame: &DuplexFrame) -> io::Result<()> {
    let val = serde_json::to_value(frame)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    validate("desktop", "DuplexFrame", &val)
        .map_err(|v| io::Error::new(io::ErrorKind::InvalidInput, v.to_string()))?;
    Ok(())
}

/// Encodes a validated canonical `DuplexFrame` into the target realtime provider's wire JSON.
pub fn encode_provider_wire(provider: DuplexProvider, frame: &DuplexFrame) -> io::Result<Value> {
    validate_duplex_frame(frame)?;
    let channel_s = frame.channel.as_str();
    let wire = match provider {
        DuplexProvider::OpenAiRealtime => {
            let ev_type = match frame.channel {
                DuplexChannel::Audio => "input_audio_buffer.append",
                DuplexChannel::VisualDelta => "conversation.item.create",
                DuplexChannel::BargeIn => "response.cancel",
                DuplexChannel::FastToolCall => "response.function_call_arguments.delta",
                DuplexChannel::Reflex => "lyon.reflex.action",
            };
            json!({
                "provider": "openai_realtime",
                "type": ev_type,
                "session_id": frame.session_id,
                "seq": frame.seq,
                "channel": channel_s,
                "fps_budget": frame.fps_budget,
                "barge_in_cancel_ms": frame.barge_in_cancel_ms,
                "payload": frame.payload,
                "ts_ms": frame.ts_ms,
            })
        }
        DuplexProvider::GeminiLive => {
            let kind = match frame.channel {
                DuplexChannel::Audio => "realtimeInput.mediaChunks.audio",
                DuplexChannel::VisualDelta => "realtimeInput.mediaChunks.image",
                DuplexChannel::BargeIn => "clientContent.interrupted",
                DuplexChannel::FastToolCall => "toolCall.functionCalls",
                DuplexChannel::Reflex => "clientContent.reflex",
            };
            json!({
                "provider": "gemini_live",
                "bidi_kind": kind,
                "session_id": frame.session_id,
                "seq": frame.seq,
                "channel": channel_s,
                "fps_budget": frame.fps_budget,
                "barge_in_cancel_ms": frame.barge_in_cancel_ms,
                "payload": frame.payload,
                "ts_ms": frame.ts_ms,
            })
        }
        DuplexProvider::QwenOmni => {
            let event = match frame.channel {
                DuplexChannel::Audio => "input_audio_buffer.append",
                DuplexChannel::VisualDelta => "input_image_buffer.append",
                DuplexChannel::BargeIn => "response.cancel",
                DuplexChannel::FastToolCall => "tool.fast_call",
                DuplexChannel::Reflex => "system1.reflex",
            };
            json!({
                "provider": "qwen_omni",
                "event": event,
                "session_id": frame.session_id,
                "seq": frame.seq,
                "channel": channel_s,
                "fps_budget": frame.fps_budget,
                "barge_in_cancel_ms": frame.barge_in_cancel_ms,
                "payload": frame.payload,
                "ts_ms": frame.ts_ms,
            })
        }
    };
    Ok(wire)
}

/// Decodes a provider wire JSON back into a strictly contract-validated canonical `DuplexFrame`.
pub fn decode_provider_wire(wire: &Value) -> io::Result<DuplexFrame> {
    let channel_s = wire
        .get("channel")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing channel in wire"))?;
    let channel = match channel_s {
        "audio" => DuplexChannel::Audio,
        "visual_delta" => DuplexChannel::VisualDelta,
        "barge_in" => DuplexChannel::BargeIn,
        "fast_tool_call" => DuplexChannel::FastToolCall,
        "reflex" => DuplexChannel::Reflex,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown duplex channel `{other}`"),
            ));
        }
    };
    let frame = DuplexFrame {
        session_id: wire
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        channel,
        seq: wire.get("seq").and_then(Value::as_u64).unwrap_or(0),
        fps_budget: wire.get("fps_budget").and_then(Value::as_u64).unwrap_or(0) as u32,
        barge_in_cancel_ms: wire
            .get("barge_in_cancel_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        payload: wire.get("payload").cloned().filter(|v| !v.is_null()),
        ts_ms: wire.get("ts_ms").and_then(Value::as_u64),
    };
    validate_duplex_frame(&frame)?;
    Ok(frame)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReflexAction {
    BargeIn { matched: String },
    LocalDesktopCommand { command: String },
    ForwardToSystem2,
}

/// Deterministic `<15ms` System-1 reflex router for voice utterances (zero LLM calls).
pub struct System1ReflexRouter;

impl System1ReflexRouter {
    pub fn route(utterance: &str) -> (ReflexAction, u64) {
        let started = Instant::now();
        let trimmed = utterance.trim();
        let lower = trimmed.to_ascii_lowercase();

        for kw in [
            "停", "停止", "别动", "住手", "暂停", "取消", "stop", "cancel", "halt", "abort",
            "brake",
        ] {
            if trimmed == kw || lower == kw || lower.starts_with(&format!("{kw} ")) {
                return (
                    ReflexAction::BargeIn {
                        matched: kw.to_owned(),
                    },
                    started.elapsed().as_micros() as u64,
                );
            }
        }

        for (prefix, cmd) in [
            ("scroll down", "scroll_down"),
            ("scroll up", "scroll_up"),
            ("zoom in", "zoom_in"),
            ("zoom out", "zoom_out"),
            ("向下滚动", "scroll_down"),
            ("向上滚动", "scroll_up"),
            ("撤销", "undo"),
            ("undo", "undo"),
        ] {
            if lower == prefix || trimmed == prefix {
                return (
                    ReflexAction::LocalDesktopCommand {
                        command: cmd.to_owned(),
                    },
                    started.elapsed().as_micros() as u64,
                );
            }
        }

        (
            ReflexAction::ForwardToSystem2,
            started.elapsed().as_micros() as u64,
        )
    }
}

/// Adaptive `0..=4` FPS visual delta stream (zero frames / zero tokens when idle).
#[derive(Debug)]
pub struct AdaptiveVisualStream {
    fps_budget: u32,
    min_interval_ms: u64,
    last_emit_ms: Option<u64>,
    dropped_frames: u64,
}

impl AdaptiveVisualStream {
    pub fn new(fps_budget: u32) -> io::Result<Self> {
        if fps_budget > MAX_VISUAL_FPS_BUDGET {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("fps_budget {fps_budget} exceeds hard cap {MAX_VISUAL_FPS_BUDGET}"),
            ));
        }
        let min_interval_ms = if fps_budget == 0 {
            u64::MAX
        } else {
            1000 / u64::from(fps_budget)
        };
        Ok(Self {
            fps_budget,
            min_interval_ms,
            last_emit_ms: None,
            dropped_frames: 0,
        })
    }

    pub fn fps_budget(&self) -> u32 {
        self.fps_budget
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Evaluates dirty rectangles at `now_ms`. Returns `Ok(None)` (0 frames / 0 tokens) when
    /// screen is idle (`dirty_rects.is_empty()`), `fps_budget == 0`, or rate-limited.
    pub fn try_emit(
        &mut self,
        session_id: &str,
        seq: u64,
        dirty_rects: &[Rect],
        ts_ms: u64,
    ) -> io::Result<Option<DuplexFrame>> {
        if self.fps_budget == 0 || dirty_rects.is_empty() {
            return Ok(None);
        }
        if let Some(prev) = self.last_emit_ms {
            if ts_ms.saturating_sub(prev) < self.min_interval_ms {
                self.dropped_frames += 1;
                return Ok(None);
            }
        }
        self.last_emit_ms = Some(ts_ms);
        let frame = DuplexFrame {
            session_id: session_id.to_owned(),
            channel: DuplexChannel::VisualDelta,
            seq,
            fps_budget: self.fps_budget,
            barge_in_cancel_ms: 0,
            payload: Some(json!({ "dirty_rects": dirty_rects })),
            ts_ms: Some(ts_ms),
        };
        validate_duplex_frame(&frame)?;
        Ok(Some(frame))
    }
}

/// Shared synchronous `<200ms` voice Barge-In emergency brake.
#[derive(Debug, Clone)]
pub struct BargeInBrake {
    tripped: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    tx: Arc<watch::Sender<u64>>,
}

impl Default for BargeInBrake {
    fn default() -> Self {
        Self::new()
    }
}

impl BargeInBrake {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(0u64);
        Self {
            tripped: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            tx: Arc::new(tx),
        }
    }

    /// Trips the emergency brake synchronously in `<1ms`, waking all watchers immediately.
    pub fn trip(&self) -> (u64, u64) {
        let t0 = Instant::now();
        self.tripped.store(true, Ordering::SeqCst);
        let epoch = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.tx.send(epoch);
        (epoch, t0.elapsed().as_micros() as u64)
    }

    pub fn reset(&self) {
        self.tripped.store(false, Ordering::SeqCst);
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingSegment {
    pub seq: u64,
    pub speaker: String,
    pub text: String,
    pub ts_ms: u64,
    pub provider: DuplexProvider,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingStatus {
    pub session_id: String,
    pub provider: DuplexProvider,
    pub active: bool,
    pub segment_count: usize,
    pub action_items_count: usize,
    pub barge_in_count: u64,
    pub fps_budget: u32,
}

struct MeetingInner {
    provider: DuplexProvider,
    active: bool,
    seq: u64,
    barge_in_count: u64,
    segments: VecDeque<MeetingSegment>,
    action_items: Vec<String>,
    visual: AdaptiveVisualStream,
}

/// Personal M6 Meeting Mode session attached to the duplex stream (bounded RSS, zero `/voice` V3 edits).
pub struct PersonalMeetingSession {
    session_id: String,
    max_segments: usize,
    brake: BargeInBrake,
    inner: Mutex<MeetingInner>,
}

impl PersonalMeetingSession {
    pub fn start(
        session_id: impl Into<String>,
        provider: DuplexProvider,
        fps_budget: u32,
    ) -> io::Result<Self> {
        let sid = session_id.into();
        if sid.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "meeting session_id must be non-empty",
            ));
        }
        let visual = AdaptiveVisualStream::new(fps_budget)?;
        Ok(Self {
            session_id: sid,
            max_segments: DEFAULT_MEETING_MAX_SEGMENTS,
            brake: BargeInBrake::new(),
            inner: Mutex::new(MeetingInner {
                provider,
                active: true,
                seq: 0,
                barge_in_count: 0,
                segments: VecDeque::with_capacity(64),
                action_items: Vec::new(),
                visual,
            }),
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn brake(&self) -> BargeInBrake {
        self.brake.clone()
    }

    /// Hot-swaps the realtime duplex provider at runtime (zero restart, zero M1–M5 edits).
    pub fn swap_provider(&self, provider: DuplexProvider) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.active {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "meeting session is stopped",
            ));
        }
        g.provider = provider;
        Ok(())
    }

    /// Ingests a speaker utterance through System-1 reflex routing (`<15ms`), triggers the
    /// `<200ms` barge-in brake on stop keywords, extracts action items, and encodes a validated
    /// provider wire frame.
    pub fn ingest_utterance(
        &self,
        speaker: &str,
        text: &str,
    ) -> io::Result<(ReflexAction, DuplexFrame, Value)> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.active {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "meeting session is stopped",
            ));
        }
        let clipped: String = text
            .trim()
            .chars()
            .take(DEFAULT_MEETING_MAX_SEGMENT_CHARS)
            .collect();
        if clipped.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty utterance rejected",
            ));
        }
        g.seq += 1;
        let seq = g.seq;
        let ts = now_ms();
        let (action, reflex_us) = System1ReflexRouter::route(&clipped);

        let frame = match &action {
            ReflexAction::BargeIn { matched } => {
                let (_epoch, brake_us) = self.brake.trip();
                g.barge_in_count += 1;
                let cancel_ms = ((reflex_us + brake_us) / 1000).max(1).min(MAX_BARGE_IN_CANCEL_MS as u64) as u32;
                DuplexFrame {
                    session_id: self.session_id.clone(),
                    channel: DuplexChannel::BargeIn,
                    seq,
                    fps_budget: 0,
                    barge_in_cancel_ms: cancel_ms,
                    payload: Some(json!({ "matched": matched, "speaker": speaker })),
                    ts_ms: Some(ts),
                }
            }
            ReflexAction::LocalDesktopCommand { command } => DuplexFrame {
                session_id: self.session_id.clone(),
                channel: DuplexChannel::Reflex,
                seq,
                fps_budget: 0,
                barge_in_cancel_ms: 0,
                payload: Some(json!({ "command": command, "speaker": speaker })),
                ts_ms: Some(ts),
            },
            ReflexAction::ForwardToSystem2 => DuplexFrame {
                session_id: self.session_id.clone(),
                channel: DuplexChannel::Audio,
                seq,
                fps_budget: g.visual.fps_budget(),
                barge_in_cancel_ms: 0,
                payload: Some(json!({ "speaker": speaker, "text": clipped })),
                ts_ms: Some(ts),
            },
        };
        let wire = encode_provider_wire(g.provider, &frame)?;

        if g.segments.len() >= self.max_segments {
            g.segments.pop_front();
        }
        let sp = if speaker.trim().is_empty() {
            "user".to_owned()
        } else {
            speaker.trim().to_owned()
        };
        if is_action_item(&clipped) && g.action_items.len() < 256 {
            g.action_items.push(format!("[{sp}] {clipped}"));
        }
        let provider = g.provider;
        g.segments.push_back(MeetingSegment {
            seq,
            speaker: sp,
            text: clipped,
            ts_ms: ts,
            provider,
        });
        Ok((action, frame, wire))
    }

    /// Triggers `<200ms` voice Barge-In locally AND forwards the validated `BargeIn` frame to
    /// `lyon-desktopd` over local UDS / Windows Named Pipe under ONE hard absolute `<200ms`
    /// `tokio::time::timeout_at(deadline, ...)` covering connect + RPC!
    pub async fn trigger_barge_in(
        &self,
        reason: &str,
        desktop_client: Option<&ManagedDesktopClient>,
    ) -> io::Result<(DuplexFrame, u64, Option<Value>)> {
        let started = Instant::now();
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(u64::from(MAX_BARGE_IN_CANCEL_MS));
        let (_epoch, _) = self.brake.trip();
        let (seq, provider) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.active {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "meeting session is stopped",
                ));
            }
            g.seq += 1;
            g.barge_in_count += 1;
            (g.seq, g.provider)
        };

        let remote_resp = if let Some(client) = desktop_client {
            let resp = tokio::time::timeout_at(
                deadline,
                client.duplex_barge_in(&self.session_id, seq, MAX_BARGE_IN_CANCEL_MS, reason),
            )
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("barge-in IPC exceeded hard {MAX_BARGE_IN_CANCEL_MS}ms deadline"),
                )
            })?
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
            if resp.get("barge_in").and_then(Value::as_bool) != Some(true)
                || resp.get("cancel_active").and_then(Value::as_bool) != Some(true)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("lyon-desktopd did not confirm barge-in cancel brake: {resp}"),
                ));
            }
            Some(resp)
        } else {
            None
        };

        let elapsed = started.elapsed();
        if elapsed >= std::time::Duration::from_millis(u64::from(MAX_BARGE_IN_CANCEL_MS)) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "barge-in exceeded strict <{MAX_BARGE_IN_CANCEL_MS}ms budget ({:.3}ms)",
                    elapsed.as_secs_f64() * 1000.0
                ),
            ));
        }
        let elapsed_us = elapsed.as_micros() as u64;
        let elapsed_ms = (elapsed_us / 1000).max(1) as u32;
        let frame = DuplexFrame {
            session_id: self.session_id.clone(),
            channel: DuplexChannel::BargeIn,
            seq,
            fps_budget: 0,
            barge_in_cancel_ms: elapsed_ms,
            payload: Some(json!({ "reason": reason, "provider": provider.as_str() })),
            ts_ms: Some(now_ms()),
        };
        validate_duplex_frame(&frame)?;
        Ok((frame, elapsed_us, remote_resp))
    }

    /// Forwards a contract-validated `DuplexFrame` to `lyon-desktopd` under a hard absolute deadline.
    pub async fn forward_frame_to_desktopd(
        &self,
        frame: &DuplexFrame,
        desktop_client: &ManagedDesktopClient,
        timeout: std::time::Duration,
    ) -> io::Result<Value> {
        validate_duplex_frame(frame)?;
        let deadline = tokio::time::Instant::now() + timeout;
        tokio::time::timeout_at(deadline, desktop_client.duplex_event(frame))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("duplex_event IPC exceeded {}ms deadline", timeout.as_millis()),
                )
            })?
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))
    }

    /// Emits an adaptive visual delta frame (`0..=4` FPS; `None` when idle or rate-limited).
    pub fn push_visual_delta(&self, dirty_rects: &[Rect]) -> io::Result<Option<DuplexFrame>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.active {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "meeting session is stopped",
            ));
        }
        let next_seq = g.seq + 1;
        let out = g
            .visual
            .try_emit(&self.session_id, next_seq, dirty_rects, now_ms())?;
        if out.is_some() {
            g.seq = next_seq;
        }
        Ok(out)
    }

    pub fn status(&self) -> MeetingStatus {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        MeetingStatus {
            session_id: self.session_id.clone(),
            provider: g.provider,
            active: g.active,
            segment_count: g.segments.len(),
            action_items_count: g.action_items.len(),
            barge_in_count: g.barge_in_count,
            fps_budget: g.visual.fps_budget(),
        }
    }

    /// Renders a structured Markdown meeting summary (transcript + extracted action items).
    pub fn render_markdown(&self) -> String {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        out.push_str(&format!(
            "# Meeting Summary (`{}`)\n\n- Provider: `{}`\n- Segments: {}\n- Barge-Ins: {}\n\n## Action Items\n\n",
            self.session_id,
            g.provider.as_str(),
            g.segments.len(),
            g.barge_in_count
        ));
        if g.action_items.is_empty() {
            out.push_str("- (none)\n");
        } else {
            for item in &g.action_items {
                out.push_str(&format!("- [ ] {item}\n"));
            }
        }
        out.push_str("\n## Transcript\n\n");
        for seg in &g.segments {
            out.push_str(&format!("- **{}**: {}\n", seg.speaker, seg.text));
        }
        out
    }

    /// Atomically exports the Markdown meeting summary strictly inside `workspace_root` using
    /// handle-anchored `ConfinedDir` (rejects `..`, symlinks, `.git`, and absolute escapes!).
    pub fn export_markdown(&self, workspace_root: &Path, rel_path: &str) -> io::Result<usize> {
        let norm = rel_path.replace('\\', "/");
        if norm.is_empty()
            || norm.starts_with('/')
            || norm.contains('\0')
            || norm.split('/').any(|s| s.is_empty() || s == "." || s == ".." || s == ".git" || s.contains(':'))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("forbidden meeting export path: {rel_path:?}"),
            ));
        }
        let parts: Vec<String> = norm.split('/').map(str::to_owned).collect();
        let canon_root = std::fs::canonicalize(workspace_root)?;
        if parts.len() > 1 {
            ConfinedDir::ensure_confined_dirs(&canon_root, &parts[..parts.len() - 1])?;
        }
        let (dir, fname, _) = ConfinedDir::open_parent_for(&canon_root, &norm)?;
        let md = self.render_markdown();
        let bytes = md.as_bytes();
        let seq = MEETING_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = format!(".lyon_meeting_{}_{}.tmp", std::process::id(), seq);
        match dir.atomic_write_file(&fname, bytes, 0o644, &tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                dir.create_new_file(&fname, bytes, 0o644)?;
            }
            Err(e) => return Err(e),
        }
        Ok(bytes.len())
    }

    /// Cleanly stops the meeting session and trips the emergency brake.
    pub fn stop(&self) {
        self.brake.trip();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.active = false;
    }
}

fn is_action_item(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("todo:")
        || lower.contains("action:")
        || lower.contains("follow up")
        || text.contains("待办")
        || text.contains("跟进")
        || text.contains("需要安排")
}
