//! Wire-compatible RPC envelope, fail-closed `SafetyContext`, and length-prefixed framing
//! matching `lyon-desktopd`'s approved M1–M5 local IPC protocol.

use std::io;

use lyon_contracts::desktop::{IntentProvenance, RiskLevel};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum local IPC frame payload (4 MiB), matching `lyon-desktopd`.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Methods exposed by `lyon-desktopd` over local UDS / Windows Named Pipe IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopMethod {
    Snapshot,
    Delta,
    Act,
    Macro,
    WatchAndAct,
    OverlaySet,
    UiaStatus,
    Health,
    DuplexEvent,
}

impl DesktopMethod {
    pub const ALL: [DesktopMethod; 9] = [
        DesktopMethod::Snapshot,
        DesktopMethod::Delta,
        DesktopMethod::Act,
        DesktopMethod::Macro,
        DesktopMethod::WatchAndAct,
        DesktopMethod::OverlaySet,
        DesktopMethod::UiaStatus,
        DesktopMethod::Health,
        DesktopMethod::DuplexEvent,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            DesktopMethod::Snapshot => "snapshot",
            DesktopMethod::Delta => "delta",
            DesktopMethod::Act => "act",
            DesktopMethod::Macro => "macro",
            DesktopMethod::WatchAndAct => "watch_and_act",
            DesktopMethod::OverlaySet => "overlay_set",
            DesktopMethod::UiaStatus => "uia_status",
            DesktopMethod::Health => "health",
            DesktopMethod::DuplexEvent => "duplex_event",
        }
    }

    pub fn is_mutating(self) -> bool {
        matches!(self, Self::Act | Self::Macro | Self::WatchAndAct)
    }
}

/// Action intent provenance & confirmation grant context evaluated fail-closed by BOTH
/// `lyon-desktop-client` and `lyon-desktopd`'s M4 firewall.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SafetyContext {
    #[serde(default)]
    pub intent_provenance: Option<IntentProvenance>,
    #[serde(default)]
    pub risk: Option<RiskLevel>,
    #[serde(default)]
    pub untrusted_envelope: bool,
    #[serde(default)]
    pub user_confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_grant_id: Option<String>,
}

impl SafetyContext {
    /// Explicit local human-operator direct intent (never fabricated for untrusted inputs).
    pub fn user_direct(risk: RiskLevel) -> Self {
        Self {
            intent_provenance: Some(IntentProvenance::UserDirect),
            risk: Some(risk),
            untrusted_envelope: false,
            user_confirmed: false,
            source_text: None,
            confirmation_grant_id: None,
        }
    }

    /// Intent derived from untrusted screen content.
    pub fn screen_untrusted(source: impl Into<String>, risk: RiskLevel) -> Self {
        Self {
            intent_provenance: Some(IntentProvenance::ScreenUntrusted),
            risk: Some(risk),
            untrusted_envelope: true,
            user_confirmed: false,
            source_text: Some(source.into()),
            confirmation_grant_id: None,
        }
    }

    /// Intent derived from an untrusted document.
    pub fn doc_untrusted(source: impl Into<String>, risk: RiskLevel) -> Self {
        Self {
            intent_provenance: Some(IntentProvenance::DocUntrusted),
            risk: Some(risk),
            untrusted_envelope: true,
            user_confirmed: false,
            source_text: Some(source.into()),
            confirmation_grant_id: None,
        }
    }

    pub fn with_grant(mut self, grant_id: impl Into<String>) -> Self {
        self.confirmation_grant_id = Some(grant_id.into());
        self
    }

    /// Fail-closed effective provenance: missing provenance defaults to `ScreenUntrusted`,
    /// and `untrusted_envelope: true` can NEVER escalate to `UserDirect`.
    pub fn effective_provenance(&self) -> IntentProvenance {
        if self.untrusted_envelope {
            return match self.intent_provenance {
                Some(IntentProvenance::DocUntrusted) => IntentProvenance::DocUntrusted,
                _ => IntentProvenance::ScreenUntrusted,
            };
        }
        self.intent_provenance
            .unwrap_or(IntentProvenance::ScreenUntrusted)
    }

    /// Fail-closed effective risk: mutating methods default missing risk to `ReversibleUi`,
    /// read-only methods default to `SafeRead`.
    pub fn effective_risk(&self, mutating: bool) -> RiskLevel {
        match self.risk {
            Some(r) => r,
            None if mutating => RiskLevel::ReversibleUi,
            None => RiskLevel::SafeRead,
        }
    }

    /// Returns a fail-closed normalized copy (never forging `UserDirect` or `user_confirmed`)
    /// or rejects unsafe mutating / ungranted irreversible actions before IPC dispatch.
    pub fn validate_for_dispatch(&self, method: DesktopMethod) -> Result<Self, String> {
        let mutating = method.is_mutating();
        let prov = self.effective_provenance();
        if mutating && self.risk.is_none() {
            return Err(format!(
                "BLOCKED_BY_SAFETY: mutating desktop method '{}' requires explicit risk classification",
                method.as_str()
            ));
        }
        let risk = self.effective_risk(mutating);
        let grant_ok = self
            .confirmation_grant_id
            .as_deref()
            .is_some_and(|g| !g.trim().is_empty());

        if mutating && prov != IntentProvenance::UserDirect {
            return Err(format!(
                "BLOCKED_BY_SAFETY: mutating desktop method '{}' rejected for untrusted provenance '{:?}'",
                method.as_str(),
                prov
            ));
        }
        if risk == RiskLevel::IrreversibleCommit && !grant_ok {
            return Err(format!(
                "CONFIRMATION_REQUIRED: irreversible desktop method '{}' requires an independent non-empty confirmation_grant_id",
                method.as_str()
            ));
        }

        Ok(Self {
            intent_provenance: Some(prov),
            risk: Some(risk),
            untrusted_envelope: self.untrusted_envelope || prov != IntentProvenance::UserDirect,
            // Never forge `user_confirmed: true`; daemon validates the single-use grant independently.
            user_confirmed: false,
            source_text: self.source_text.clone(),
            confirmation_grant_id: self
                .confirmation_grant_id
                .as_deref()
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .map(str::to_owned),
        })
    }
}

/// Single RPC request sent to `lyon-desktopd`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopRpcRequest {
    pub id: u64,
    pub method: DesktopMethod,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub safety_context: SafetyContext,
}

impl DesktopRpcRequest {
    pub fn new(id: u64, method: DesktopMethod, params: Value, safety_context: SafetyContext) -> Self {
        Self {
            id,
            method,
            params,
            safety_context,
        }
    }
}

/// Structured RPC error returned by `lyon-desktopd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MethodError {
    pub code: String,
    pub message: String,
}

/// Single RPC response returned by `lyon-desktopd`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopRpcResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<MethodError>,
    pub rtt_us: u64,
}

/// Measured local IPC round-trip latency summary in microseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RttStats {
    pub samples: usize,
    pub min_us: u64,
    pub median_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
}

/// Encode a frame as `[u32 big-endian len][JSON payload]`.
pub fn encode_frame<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let payload =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if payload.is_empty() || payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid frame length {} (max {MAX_FRAME_BYTES})", payload.len()),
        ));
    }
    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(&payload);
    Ok(buf)
}

/// Write one length-prefixed JSON frame.
pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    value: &T,
) -> io::Result<usize> {
    let buf = encode_frame(value)?;
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(buf.len())
}

/// Read one length-prefixed JSON frame (`Ok(None)` on clean EOF at frame boundary).
pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
    r: &mut R,
) -> io::Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {len} (max {MAX_FRAME_BYTES})"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await.map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            io::Error::new(io::ErrorKind::UnexpectedEof, "truncated IPC frame")
        } else {
            e
        }
    })?;
    let val =
        serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}
