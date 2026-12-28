//! `lyon-protocol`: the wire layer every other Personal-core crate builds on.
//!
//! Re-exports the shared `lyon-contracts` domains and adds validated JSON-RPC 2.0
//! builders/codecs plus the monotonic [`StreamSequencer`]. Nothing here knows about
//! transports, models or sessions.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use lyon_contracts::acp_jsonrpc::{Error, Notification, Request, Response, StreamEvent};
use lyon_contracts::validate::{validate, validate_stream_sequence, Violation};
use serde_json::Value;

pub use lyon_contracts::{acp_jsonrpc, desktop, plugins, steering, tool_router};
pub use lyon_contracts::{ContractEnvelope, ACTIVE_TOOLS_MAX, ACTIVE_TOOLS_MIN, ACTIVE_TOOLS_TARGET_MIN};
/// Re-exported so downstream crates can build JSON-RPC params without adding a dependency.
pub use serde_json;

pub const JSONRPC_VERSION: &str = "2.0";
pub const METHOD_STREAM: &str = "session/stream";

// --------------------------------------------------------------------------- errors

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// Payload failed a `lyon_contracts::validate` rule.
    Invalid { contract: &'static str, violation: Violation },
    /// NDJSON line could not be decoded.
    Decode(String),
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid { contract, violation } => {
                write!(f, "{contract}: {} ({})", violation.detail, violation.code)
            }
            Self::Decode(msg) => write!(f, "decode: {msg}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

fn check(contract: &'static str, type_name: &str, value: &Value) -> Result<(), ProtocolError> {
    validate(contract, type_name, value).map_err(|violation| ProtocolError::Invalid { contract, violation })
}

// --------------------------------------------------------------------------- builders

/// JSON-RPC 2.0 request frame (`id` is always a non-empty string).
pub fn make_request(id: impl Into<String>, method: impl Into<String>, params: Option<Value>) -> Result<Request, ProtocolError> {
    let req = Request { jsonrpc: JSONRPC_VERSION.into(), id: id.into(), method: method.into(), params };
    check("acp_jsonrpc", "Request", &serde_json::to_value(&req).expect("request serializes"))?;
    Ok(req)
}

/// JSON-RPC 2.0 success response (carries `result`, never `error`).
pub fn make_result_response(id: impl Into<String>, result: Value) -> Result<Response, ProtocolError> {
    let rsp = Response { jsonrpc: JSONRPC_VERSION.into(), id: id.into(), result: Some(result), error: None };
    check("acp_jsonrpc", "Response", &serde_json::to_value(&rsp).expect("response serializes"))?;
    Ok(rsp)
}

/// JSON-RPC 2.0 error response (carries `error`, never `result`).
pub fn make_error_response(id: impl Into<String>, code: i32, message: impl Into<String>, data: Option<Value>) -> Result<Response, ProtocolError> {
    let rsp = Response {
        jsonrpc: JSONRPC_VERSION.into(),
        id: id.into(),
        result: None,
        error: Some(Error { code, message: message.into(), data }),
    };
    check("acp_jsonrpc", "Response", &serde_json::to_value(&rsp).expect("response serializes"))?;
    Ok(rsp)
}

/// JSON-RPC 2.0 notification: no `id` field is ever emitted.
pub fn make_notification(method: impl Into<String>, params: Option<Value>) -> Result<Notification, ProtocolError> {
    let n = Notification { jsonrpc: JSONRPC_VERSION.into(), method: method.into(), params };
    check("acp_jsonrpc", "Notification", &serde_json::to_value(&n).expect("notification serializes"))?;
    Ok(n)
}

// --------------------------------------------------------------------------- codecs

/// Serialize any frame as one NDJSON line (no embedded newlines, trailing `\n`).
pub fn encode_ndjson_line<T: serde::Serialize>(frame: &T) -> Result<Vec<u8>, ProtocolError> {
    let mut line = serde_json::to_vec(frame).map_err(|e| ProtocolError::Decode(e.to_string()))?;
    debug_assert!(line.iter().all(|&b| b != b'\n'), "serde_json never emits raw newlines");
    line.push(b'\n');
    Ok(line)
}

/// One decoded NDJSON line.
#[derive(Debug, Clone, PartialEq)]
pub enum AcpFrame {
    Request(Request),
    Response(Response),
    Notification(Notification),
}

impl AcpFrame {
    /// Stable type tag (`Request` / `Response` / `Notification`).
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Request(_) => "Request",
            Self::Response(_) => "Response",
            Self::Notification(_) => "Notification",
        }
    }
}

/// Decode and validate one NDJSON line (trailing `\n` and surrounding whitespace tolerated).
/// Frames with an `id` and a `method` are requests; with `id` only, responses; without `id`, notifications.
pub fn decode_ndjson_line(line: &[u8]) -> Result<AcpFrame, ProtocolError> {
    let text = std::str::from_utf8(line).map_err(|e| ProtocolError::Decode(e.to_string()))?;
    let text = text.trim_end_matches(['\n', '\r']);
    if text.trim().is_empty() {
        return Err(ProtocolError::Decode("empty line".into()));
    }
    let value: Value = serde_json::from_str(text).map_err(|e| ProtocolError::Decode(e.to_string()))?;
    validate_acp_frame(&value)
}

/// Validate a raw frame object against `lyon_contracts::validate("acp_jsonrpc", ..)` and tag it.
pub fn validate_acp_frame(value: &Value) -> Result<AcpFrame, ProtocolError> {
    // JSON-RPC 2.0 shape rules: `method` + `id` => Request, `method` only => Notification, else Response.
    let type_name = match (value.get("method").is_some(), value.get("id").is_some()) {
        (true, true) => "Request",
        (true, false) => "Notification",
        (false, _) => "Response",
    };
    check("acp_jsonrpc", type_name, value)?;
    let frame = match type_name {
        "Request" => AcpFrame::Request(serde_json::from_value(value.clone()).map_err(|e| ProtocolError::Decode(e.to_string()))?),
        "Response" => AcpFrame::Response(serde_json::from_value(value.clone()).map_err(|e| ProtocolError::Decode(e.to_string()))?),
        _ => AcpFrame::Notification(serde_json::from_value(value.clone()).map_err(|e| ProtocolError::Decode(e.to_string()))?),
    };
    Ok(frame)
}

// --------------------------------------------------------------------------- sequencer

/// Atomic monotonic `seq >= 1` generator for one stream; shared across tasks via [`Arc`].
#[derive(Debug)]
pub struct StreamSequencer {
    stream_id: Arc<str>,
    next: AtomicU64,
}

impl StreamSequencer {
    pub fn new(stream_id: impl Into<String>) -> Self {
        Self { stream_id: Arc::from(stream_id.into().as_str()), next: AtomicU64::new(1) }
    }

    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    fn ts_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Allocate the next `seq` and build a contract-valid [`StreamEvent`].
    pub fn next_event(&self, event: impl Into<String>, data: Option<Value>) -> Result<StreamEvent, ProtocolError> {
        let seq = self.next.fetch_add(1, Ordering::SeqCst);
        let ev = StreamEvent { stream_id: self.stream_id.to_string(), seq, event: event.into(), data, ts_ms: Some(Self::ts_ms()) };
        check("acp_jsonrpc", "StreamEvent", &serde_json::to_value(&ev).expect("event serializes"))?;
        Ok(ev)
    }

    /// Allocate the next event and wrap it in a `session/stream` notification without `id`.
    pub fn next_notification(&self, event: impl Into<String>, data: Option<Value>) -> Result<Notification, ProtocolError> {
        let ev = self.next_event(event, data)?;
        make_notification(METHOD_STREAM, Some(serde_json::to_value(&ev).expect("event serializes")))
    }

    /// Strictly monotonic sequence check for a batch (same stream, `seq` increasing).
    pub fn validate_sequence(events: &[StreamEvent]) -> Result<(), ProtocolError> {
        validate_stream_sequence(events)
            .map_err(|violation| ProtocolError::Invalid { contract: "acp_jsonrpc", violation })
    }
}

impl PartialEq for StreamSequencer {
    fn eq(&self, other: &Self) -> bool {
        self.stream_id == other.stream_id && self.current() == other.current()
    }
}

impl StreamSequencer {
    /// Highest `seq` handed out so far (`0` before the first event).
    pub fn current(&self) -> u64 {
        self.next.load(Ordering::SeqCst) - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned>(v: &T) -> Value {
        serde_json::to_value(v).unwrap()
    }

    fn assert_valid(type_name: &str, v: &Value) {
        validate("acp_jsonrpc", type_name, v).unwrap_or_else(|e| panic!("{type_name} invalid: {e:?}"));
    }

    #[test]
    fn request_builder_is_contract_valid_and_round_trips() {
        let req = make_request("req-1", "session/prompt", Some(serde_json::json!({"prompt": "hi"}))).unwrap();
        let v = round_trip(&req);
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["id"], "req-1");
        assert_valid("Request", &v);
        let line = encode_ndjson_line(&req).unwrap();
        assert_eq!(line.last(), Some(&b'\n'));
        assert!(!line[..line.len() - 1].contains(&b'\n'));
        match decode_ndjson_line(&line).unwrap() {
            AcpFrame::Request(r) => assert_eq!(r, req),
            other => panic!("expected request, got {other:?}"),
        }
    }

    #[test]
    fn result_response_has_exactly_result() {
        let rsp = make_result_response("req-1", serde_json::json!({"ok": true})).unwrap();
        let v = round_trip(&rsp);
        assert!(v.get("result").is_some());
        assert!(v.get("error").is_none());
        assert_valid("Response", &v);
        assert!(matches!(decode_ndjson_line(&encode_ndjson_line(&rsp).unwrap()).unwrap(), AcpFrame::Response(r) if r == rsp));
    }

    #[test]
    fn error_response_has_exactly_error() {
        let rsp = make_error_response("req-2", -32602, "invalid params", Some(serde_json::json!({"field": "prompt"}))).unwrap();
        let v = round_trip(&rsp);
        assert!(v.get("result").is_none());
        assert_eq!(v["error"]["code"], -32602);
        assert_valid("Response", &v);
        assert_valid("Error", &v["error"]);
    }

    #[test]
    fn builders_reject_invalid_frames() {
        assert!(make_request("", "session/prompt", None).is_err());
        assert!(make_request("r", "", None).is_err());
        assert!(make_error_response("r", -1, "", None).is_err());
        assert!(make_notification("", None).is_err());
    }

    #[test]
    fn notification_never_carries_id() {
        let n = make_notification(METHOD_STREAM, Some(serde_json::json!({"seq": 12}))).unwrap();
        let v = round_trip(&n);
        assert!(v.get("id").is_none());
        assert_valid("Notification", &v);
        match decode_ndjson_line(&encode_ndjson_line(&n).unwrap()).unwrap() {
            AcpFrame::Notification(got) => assert_eq!(got, n),
            other => panic!("expected notification, got {other:?}"),
        }
        let mut bad = v.clone();
        bad["id"] = Value::from("x");
        // Per JSON-RPC 2.0 a `method` + `id` frame is a Request, so it is tagged and validated as one.
        assert!(matches!(validate_acp_frame(&bad).unwrap(), AcpFrame::Request(_)));
        bad.as_object_mut().unwrap().remove("method");
        assert!(matches!(validate_acp_frame(&bad), Err(ProtocolError::Invalid { contract: "acp_jsonrpc", .. })));
        let missing_id_type = serde_json::json!({"jsonrpc": "2.0", "method": "session/stream", "params": {"seq": 1}});
        assert!(lyon_contracts::validate("acp_jsonrpc", "Notification", &missing_id_type).is_ok());
        let mut with_id = missing_id_type;
        with_id["id"] = Value::from("x");
        assert!(lyon_contracts::validate("acp_jsonrpc", "Notification", &with_id).is_err(), "contract rejects notification carrying id");
    }

    #[test]
    fn decode_rejects_garbage_and_invalid_frames() {
        assert!(decode_ndjson_line(b"").is_err());
        assert!(decode_ndjson_line(b"not json\n").is_err());
        assert!(decode_ndjson_line(b"[1,2]\n").is_err());
        let both = serde_json::json!({"jsonrpc": "2.0", "id": "a", "result": {}, "error": {"code": 1, "message": "m"}});
        assert!(decode_ndjson_line(&format!("{both}\n").into_bytes()).is_err());
        let wrong_version = serde_json::json!({"jsonrpc": "1.0", "id": "a", "method": "x"});
        assert!(matches!(decode_ndjson_line(&format!("{wrong_version}\n").into_bytes()), Err(ProtocolError::Invalid { .. })));
    }

    #[test]
    fn decode_accepts_crlf_and_bare_lines() {
        let req = make_request("r", "initialize", None).unwrap();
        let mut line = encode_ndjson_line(&req).unwrap();
        *line.last_mut().unwrap() = b'\r';
        line.push(b'\n');
        assert!(decode_ndjson_line(&line).is_ok());
        assert!(decode_ndjson_line(&serde_json::to_vec(&req).unwrap()).is_ok());
    }

    #[test]
    fn sequencer_emits_monotonic_valid_events_and_notifications() {
        let seq = StreamSequencer::new("str_77");
        assert_eq!(seq.current(), 0);
        let events: Vec<StreamEvent> = (0..50).map(|i| seq.next_event(format!("ev{i}"), Some(serde_json::json!({"i": i}))).unwrap()).collect();
        assert_eq!(seq.current(), 50);
        let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=50).collect::<Vec<_>>());
        assert!(events.iter().all(|e| e.stream_id == "str_77" && e.ts_ms.is_some()));
        for e in &events {
            assert_valid("StreamEvent", &round_trip(e));
        }
        StreamSequencer::validate_sequence(&events).unwrap();
        assert!(StreamSequencer::validate_sequence(&events[..5]).is_ok());
        let mut reversed = events.clone();
        reversed[1].seq = 1;
        assert!(StreamSequencer::validate_sequence(&reversed).is_err());
        let n = seq.next_notification("turn_delta", Some(serde_json::json!({"delta": "x"}))).unwrap();
        assert_eq!(n.method, METHOD_STREAM);
        let v = round_trip(&n);
        assert!(v.get("id").is_none());
        assert_valid("Notification", &v);
        assert_valid("StreamEvent", &v["params"]);
        assert_eq!(v["params"]["seq"], 51);
        assert!(matches!(decode_ndjson_line(&encode_ndjson_line(&n).unwrap()).unwrap(), AcpFrame::Notification(_)));
    }

    #[test]
    fn sequencer_is_atomic_across_threads() {
        let seq = Arc::new(StreamSequencer::new("s"));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let seq = Arc::clone(&seq);
                std::thread::spawn(move || (0..250).map(|_| seq.next_event("e", None).unwrap().seq).collect::<Vec<_>>())
            })
            .collect();
        let mut all: Vec<u64> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        all.sort_unstable();
        assert_eq!(all, (1..=2000).collect::<Vec<_>>());
    }
}
