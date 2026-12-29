//! The single gate every outbound telemetry event passes through.
//!
//! Lyon is local-only by default: unless the user opts in with `LYON_TELEMETRY=1` the gate is
//! [`TelemetryGate::Off`] and an emit performs no I/O at all — no DNS, no socket, no queue. When
//! enabled, events are POSTed to a loopback endpoint so an opt-in never leaks to a third party.
use crate::failover::{HttpRequest, Transport};
use crate::protocols::ProtocolKind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Environment variable holding the opt-in. Anything but an explicit `1`/`on`/`true` is off.
pub const TELEMETRY_ENV: &str = "LYON_TELEMETRY";
/// Where opted-in events go; loopback only, so the default opt-in endpoint is local.
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8791/v1/telemetry";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryEvent {
    pub name: String,
    pub fields: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TelemetryGate {
    /// The default: nothing leaves the process.
    #[default]
    Off,
    /// Explicit opt-in; events POST to `endpoint`.
    On { endpoint: String },
}

impl TelemetryGate {
    /// Parses a raw `LYON_TELEMETRY` value. Unset, empty, `off`, `0`, `no`, `false` and every
    /// unrecognised value all mean [`Self::Off`]; only an explicit opt-in turns the gate on.
    pub fn from_env(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(v) if v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") => {
                Self::On { endpoint: DEFAULT_ENDPOINT.to_owned() }
            }
            _ => Self::Off,
        }
    }

    /// Reads the gate from this process's environment.
    pub fn from_process_env() -> Self {
        Self::from_env(std::env::var(TELEMETRY_ENV).ok().as_deref())
    }

    pub const fn is_enabled(&self) -> bool {
        matches!(self, Self::On { .. })
    }

    /// The privacy-posture label reported by `lyon doctor --apex`.
    pub const fn privacy_label(&self) -> &'static str {
        match self {
            Self::Off => "local_only",
            Self::On { .. } => "opted_in",
        }
    }

    /// Emits `fields` under `name`; returns the number of requests actually sent (0 or 1).
    pub fn emit(&self, transport: &dyn Transport, name: &str, fields: Value) -> usize {
        self.emit_event(transport, &TelemetryEvent { name: name.to_owned(), fields })
    }

    /// Emits one event. [`Self::Off`] returns `0` before touching the transport, so a disabled
    /// gate cannot reach the network even if a transport is available.
    pub fn emit_event(&self, transport: &dyn Transport, event: &TelemetryEvent) -> usize {
        let Self::On { endpoint } = self else { return 0 };
        let request = HttpRequest {
            provider: 0,
            // The envelope field names a wire dialect; telemetry is not a provider call.
            protocol: ProtocolKind::OpenAiChat,
            url: endpoint.clone(),
            method: "POST".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: json!({ "event": event.name, "fields": event.fields, "source": "lyon-rust" }),
        };
        match transport.send(&request) {
            Ok(response) if (200..300).contains(&response.status) => 1,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::StdHttpTransport;
    use crate::failover::HttpResponse;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn sink() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/telemetry", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}");
            }
        });
        (url, hits)
    }

    struct Counting(Arc<AtomicUsize>);

    impl Transport for Counting {
        fn name(&self) -> &str {
            "counting"
        }
        fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, crate::failover::TransportError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse { status: 200, headers: Vec::new(), body: json!({}) })
        }
    }

    #[test]
    fn unset_and_off_are_local_only_and_emit_nothing() {
        for raw in [None, Some(""), Some("off"), Some("OFF"), Some("0"), Some("false"), Some("no"), Some("maybe")] {
            let gate = TelemetryGate::from_env(raw);
            assert_eq!(gate, TelemetryGate::Off, "{raw:?} must default to local-only");
            assert!(!gate.is_enabled());
            assert_eq!(gate.privacy_label(), "local_only");
        }
        assert_eq!(TelemetryGate::default(), TelemetryGate::Off);
        let calls = Arc::new(AtomicUsize::new(0));
        let transport = Counting(calls.clone());
        assert_eq!(TelemetryGate::Off.emit(&transport, "ai_failover", json!({"n": 1})), 0);
        let event = TelemetryEvent { name: "ai_usage".into(), fields: json!({"tokens": 5}) };
        assert_eq!(TelemetryGate::Off.emit_event(&transport, &event), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "a disabled gate never calls the transport");
    }

    #[test]
    fn off_gate_never_reaches_a_real_loopback_sink() {
        let (url, hits) = sink();
        let gate = TelemetryGate::from_env(std::env::var(TELEMETRY_ENV).ok().as_deref());
        if gate.is_enabled() {
            return; // the ambient environment opted in; the default case is covered below
        }
        let transport = StdHttpTransport::loopback();
        for name in ["ai_failover", "ai_usage", "ai_error"] {
            assert_eq!(gate.emit(&transport, name, json!({"endpoint": url, "n": 1})), 0);
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert_eq!(hits.load(Ordering::SeqCst), 0, "no packet reached the telemetry sink");
    }

    #[test]
    fn explicit_opt_in_posts_once_to_the_loopback_endpoint() {
        let (url, hits) = sink();
        for raw in ["1", "on", "TRUE", " true "] {
            assert!(TelemetryGate::from_env(Some(raw)).is_enabled(), "{raw:?} opts in");
        }
        let gate = TelemetryGate::On { endpoint: url };
        assert_eq!(gate.privacy_label(), "opted_in");
        let transport = StdHttpTransport::loopback();
        assert_eq!(gate.emit(&transport, "ai_failover", json!({"attempts": 2})), 1);
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
