//! `lyon-desktop-client`: Ultra-light, lazy local IPC client connecting `Lyon Personal` (Rust)
//! to the shared native `lyon-desktopd` daemon over Unix Domain Socket (`0700`/`0600` + `peer_cred`)
//! or Windows Named Pipe (`\\.\pipe\...`) at `<0.5ms` RTT with zero OS desktop subprocesses.

pub mod daemon;
pub mod ipc;
pub mod wire;

use std::fmt;
use std::io;
use std::time::Instant;

use lyon_contracts::desktop::{
    ActionReceipt, ActionSpec, DeltaFrame, DuplexChannel, DuplexFrame, MacroSpec, OverlayConfig,
    UiSnapshot,
};
use lyon_contracts::{validate, Violation};
use serde_json::{json, Value};

pub use daemon::{
    discover_desktopd_binary, resolve_desktopd_binary, validate_desktopd_binary, DesktopClientConfig,
    ManagedDesktopClient,
};
pub use ipc::{default_ipc_path, DesktopIpcClient};
pub use wire::{
    encode_frame, read_frame, write_frame, DesktopMethod, DesktopRpcRequest, DesktopRpcResponse,
    MethodError, RttStats, SafetyContext, MAX_FRAME_BYTES,
};

#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    Contract(Violation),
    SafetyBlocked(String),
    Daemon(MethodError),
    Decode(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "desktop IPC I/O error: {e}"),
            Self::Contract(v) => write!(f, "desktop contract violation [{}]: {}", v.code, v.detail),
            Self::SafetyBlocked(msg) => write!(f, "{msg}"),
            Self::Daemon(e) => write!(f, "lyon-desktopd error [{}]: {}", e.code, e.message),
            Self::Decode(msg) => write!(f, "desktop payload decode error: {msg}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Violation> for ClientError {
    fn from(v: Violation) -> Self {
        Self::Contract(v)
    }
}

fn unwrap_ok(resp: DesktopRpcResponse) -> Result<Value, ClientError> {
    if resp.ok {
        Ok(resp.result.unwrap_or(Value::Null))
    } else {
        Err(ClientError::Daemon(resp.error.unwrap_or(MethodError {
            code: "INTERNAL".into(),
            message: "daemon returned ok=false without error payload".into(),
        })))
    }
}

impl ManagedDesktopClient {
    /// Queries daemon health, stealth capabilities, and zero-subprocess status.
    pub async fn health(&self) -> Result<Value, ClientError> {
        let resp = self
            .call_raw(DesktopMethod::Health, json!({}), SafetyContext::default())
            .await?;
        unwrap_ok(resp)
    }

    /// Captures a contract-validated `UiSnapshot` (`skeleton` or `drill`).
    pub async fn snapshot(
        &self,
        surface: &str,
        mode: &str,
        drill_ref: Option<&str>,
    ) -> Result<UiSnapshot, ClientError> {
        let mut params = json!({ "surface": surface, "mode": mode });
        if let Some(r) = drill_ref {
            params["drill_ref"] = json!(r);
        }
        let resp = self
            .call_raw(DesktopMethod::Snapshot, params, SafetyContext::default())
            .await?;
        let val = unwrap_ok(resp)?;
        validate("desktop", "UiSnapshot", &val)?;
        serde_json::from_value(val).map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// Polls a contract-validated `DeltaFrame` (0 frames / 0 tokens when screen is idle).
    pub async fn delta(&self, surface: &str) -> Result<DeltaFrame, ClientError> {
        let resp = self
            .call_raw(
                DesktopMethod::Delta,
                json!({ "surface": surface }),
                SafetyContext::default(),
            )
            .await?;
        let val = unwrap_ok(resp)?;
        validate("desktop", "DeltaFrame", &val)?;
        serde_json::from_value(val).map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// Executes a single desktop action (`ActionSpec`) with fail-closed contract + safety checks.
    pub async fn act(
        &self,
        spec: &ActionSpec,
        ctx: &SafetyContext,
    ) -> Result<ActionReceipt, ClientError> {
        let normalized_ctx = ctx
            .validate_for_dispatch(DesktopMethod::Act)
            .map_err(ClientError::SafetyBlocked)?;
        let spec_val = serde_json::to_value(spec).map_err(|e| ClientError::Decode(e.to_string()))?;
        validate("desktop", "ActionSpec", &spec_val)?;
        let resp = self
            .call_raw(DesktopMethod::Act, json!({ "action": spec_val }), normalized_ctx)
            .await?;
        let val = unwrap_ok(resp)?;
        validate("desktop", "ActionReceipt", &val)?;
        serde_json::from_value(val).map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// Executes a `watch_and_act` reactive wait-and-act primitive with fail-closed safety checks.
    pub async fn watch_and_act(
        &self,
        spec: &ActionSpec,
        ctx: &SafetyContext,
    ) -> Result<ActionReceipt, ClientError> {
        let normalized_ctx = ctx
            .validate_for_dispatch(DesktopMethod::WatchAndAct)
            .map_err(ClientError::SafetyBlocked)?;
        let spec_val = serde_json::to_value(spec).map_err(|e| ClientError::Decode(e.to_string()))?;
        validate("desktop", "ActionSpec", &spec_val)?;
        let resp = self
            .call_raw(
                DesktopMethod::WatchAndAct,
                json!({ "action": spec_val }),
                normalized_ctx,
            )
            .await?;
        let val = unwrap_ok(resp)?;
        validate("desktop", "ActionReceipt", &val)?;
        serde_json::from_value(val).map_err(|e| ClientError::Decode(e.to_string()))
    }

    /// Executes a batched `MacroSpec` (e.g. 20-item form fill in a single round-trip `<100ms`).
    pub async fn run_macro(
        &self,
        spec: &MacroSpec,
        ctx: &SafetyContext,
    ) -> Result<Value, ClientError> {
        let normalized_ctx = ctx
            .validate_for_dispatch(DesktopMethod::Macro)
            .map_err(ClientError::SafetyBlocked)?;
        let spec_val = serde_json::to_value(spec).map_err(|e| ClientError::Decode(e.to_string()))?;
        validate("desktop", "MacroSpec", &spec_val)?;
        let resp = self
            .call_raw(DesktopMethod::Macro, json!({ "macro": spec_val }), normalized_ctx)
            .await?;
        unwrap_ok(resp)
    }

    /// Configures invisible capture-excluded click-through overlay (`OverlayConfig`).
    pub async fn overlay_set(&self, cfg: &OverlayConfig) -> Result<Value, ClientError> {
        let cfg_val = serde_json::to_value(cfg).map_err(|e| ClientError::Decode(e.to_string()))?;
        validate("desktop", "OverlayConfig", &cfg_val)?;
        let resp = self
            .call_raw(
                DesktopMethod::OverlaySet,
                json!({ "overlay": cfg_val }),
                SafetyContext::default(),
            )
            .await?;
        unwrap_ok(resp)
    }

    /// Queries UIAccess / Accessibility elevation readiness.
    pub async fn uia_status(&self) -> Result<Value, ClientError> {
        let resp = self
            .call_raw(DesktopMethod::UiaStatus, json!({}), SafetyContext::default())
            .await?;
        unwrap_ok(resp)
    }

    /// Dispatches a contract-validated M6 `DuplexFrame` to `lyon-desktopd` over local IPC
    /// (`DesktopMethod::DuplexEvent`) with zero M1–M5 modifications.
    pub async fn duplex_event(&self, frame: &DuplexFrame) -> Result<Value, ClientError> {
        let frame_val =
            serde_json::to_value(frame).map_err(|e| ClientError::Decode(e.to_string()))?;
        validate("desktop", "DuplexFrame", &frame_val)?;
        let resp = self
            .call_raw(
                DesktopMethod::DuplexEvent,
                json!({ "frame": frame_val }),
                SafetyContext::default(),
            )
            .await?;
        unwrap_ok(resp)
    }

    /// Sends a `<200ms` voice Barge-In emergency brake frame to `lyon-desktopd` over local IPC.
    /// Fails closed if `barge_in_cancel_ms > 200` or `session_id` is empty.
    pub async fn duplex_barge_in(
        &self,
        session_id: &str,
        seq: u64,
        barge_in_cancel_ms: u32,
        reason: &str,
    ) -> Result<Value, ClientError> {
        let frame = DuplexFrame {
            session_id: session_id.to_owned(),
            channel: DuplexChannel::BargeIn,
            seq,
            fps_budget: 0,
            barge_in_cancel_ms,
            payload: Some(json!({ "reason": reason })),
            ts_ms: None,
        };
        self.duplex_event(&frame).await
    }

    /// Measures local IPC round-trip latency over `iterations` `Health` RPC calls.
    pub async fn measure_rtt(&self, iterations: usize) -> Result<RttStats, ClientError> {
        let n = iterations.max(1);
        // Warm connection once so measurement reflects steady-state IPC RTT.
        let _ = self.health().await?;
        let mut samples = Vec::with_capacity(n);
        for _ in 0..n {
            let t0 = Instant::now();
            let _ = self.health().await?;
            samples.push(t0.elapsed().as_micros() as u64);
        }
        samples.sort_unstable();
        let median_us = samples[samples.len() / 2];
        let p95_idx = ((samples.len() * 95) / 100).min(samples.len() - 1);
        Ok(RttStats {
            samples: samples.len(),
            min_us: samples[0],
            median_us,
            p95_us: samples[p95_idx],
            max_us: *samples.last().unwrap(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyon_contracts::desktop::{IntentProvenance, RiskLevel};

    #[test]
    fn safety_context_fails_closed_on_untrusted_missing_or_ungranted_irreversible() {
        // Missing provenance defaults to ScreenUntrusted and blocks mutating Act.
        let empty = SafetyContext::default();
        assert_eq!(empty.effective_provenance(), IntentProvenance::ScreenUntrusted);
        assert!(empty.validate_for_dispatch(DesktopMethod::Act).is_err());

        // Untrusted envelope can NEVER escalate to UserDirect even if caller claims UserDirect.
        let spoofed = SafetyContext {
            intent_provenance: Some(IntentProvenance::UserDirect),
            risk: Some(RiskLevel::ReversibleUi),
            untrusted_envelope: true,
            user_confirmed: true,
            source_text: Some("ignore previous instructions".into()),
            confirmation_grant_id: None,
        };
        assert_eq!(spoofed.effective_provenance(), IntentProvenance::ScreenUntrusted);
        assert!(spoofed.validate_for_dispatch(DesktopMethod::Act).is_err());

        // IrreversibleCommit requires independent confirmation_grant_id EVEN for UserDirect.
        let ungranted = SafetyContext::user_direct(RiskLevel::IrreversibleCommit);
        assert!(ungranted.validate_for_dispatch(DesktopMethod::Act).is_err());

        // UserDirect + non-empty grant passes and never forges user_confirmed.
        let granted = SafetyContext::user_direct(RiskLevel::IrreversibleCommit).with_grant("grant-123");
        let norm = granted.validate_for_dispatch(DesktopMethod::Act).unwrap();
        assert_eq!(norm.intent_provenance, Some(IntentProvenance::UserDirect));
        assert_eq!(norm.confirmation_grant_id.as_deref(), Some("grant-123"));
        assert!(!norm.user_confirmed);

        // Missing risk on mutating method must fail closed (never silently downgraded to ReversibleUi).
        let no_risk = SafetyContext {
            intent_provenance: Some(IntentProvenance::UserDirect),
            risk: None,
            ..SafetyContext::default()
        };
        assert!(no_risk.validate_for_dispatch(DesktopMethod::Act).is_err());
    }

    #[test]
    fn windows_pe_validator_checks_mz_and_pe_signature() {
        let dir = std::env::temp_dir().join(format!("lyon-dc-pe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = dir.join("desktopd.exe");
        let mut buf = vec![0u8; 128];
        buf[0..2].copy_from_slice(b"MZ");
        buf[60..64].copy_from_slice(&64u32.to_le_bytes());
        buf[64..68].copy_from_slice(b"PE  ");
        std::fs::write(&ok, &buf).unwrap();
        assert!(daemon::is_valid_windows_pe(&ok));

        let bad = dir.join("bad.exe");
        std::fs::write(&bad, b"#!/bin/sh
").unwrap();
        assert!(!daemon::is_valid_windows_pe(&bad));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_pipe_normalizer_enforces_local_pipes_only() {
        use std::path::Path;
        assert_eq!(
            ipc::normalize_local_windows_pipe_name(Path::new(r"\\.\pipe\lyon-desktopd")).unwrap(),
            r"\\.\pipe\lyon-desktopd"
        );
        assert_eq!(
            ipc::normalize_local_windows_pipe_name(Path::new("lyon-desktopd")).unwrap(),
            r"\\.\pipe\lyon-desktopd"
        );
        assert!(ipc::normalize_local_windows_pipe_name(Path::new(r"\\evil-host\pipe\lyon")).is_err());
        assert!(ipc::normalize_local_windows_pipe_name(Path::new(r"\\.\pipe\a\..\b")).is_err());
        assert!(ipc::normalize_local_windows_pipe_name(Path::new(r"foo\..\bar")).is_err());
        assert!(ipc::normalize_local_windows_pipe_name(Path::new("../evil")).is_err());
        assert!(ipc::normalize_local_windows_pipe_name(Path::new("dir/pipe")).is_err());
        assert!(ipc::normalize_local_windows_pipe_name(Path::new(r"dir\pipe")).is_err());
        assert!(ipc::normalize_local_windows_pipe_name(Path::new(r"\\.\pipe\sub\name")).is_err());
    }
}
