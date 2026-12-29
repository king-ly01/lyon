//! `lyon-server`: transport-agnostic ACP / JSON-RPC 2.0 dispatcher plus an NDJSON stdio loop.
//!
//! The dispatcher owns nothing but a [`SessionHandler`] and a monotonic [`StreamSequencer`]:
//! every inbound frame is contract-validated via [`lyon_protocol::validate_acp_frame`], every
//! outbound `Response` carries exactly one of `result`/`error`, and every emitted `Notification`
//! carries a contract-valid [`StreamEvent`] with `seq >= 1`.

use std::sync::Arc;

use lyon_contracts::validate;
use lyon_core::tool_router::ToolRouter;
use lyon_protocol::acp_jsonrpc::{
    AnswerCommand, ApproveCommand, CancelCommand, FollowUpCommand, Notification, Request, Response,
    RewindCommand, SteerCommand, SubmitCommand,
};
use lyon_protocol::tool_router::{ToolRouteRequest, ToolRouteResponse};
use lyon_protocol::{
    decode_ndjson_line, encode_ndjson_line, make_error_response, make_notification,
    make_result_response, validate_acp_frame, AcpFrame, ProtocolError, StreamSequencer, METHOD_STREAM,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub const METHOD_INITIALIZE: &str = "initialize";
pub const METHOD_PROMPT: &str = "session/prompt";
pub const METHOD_SUBMIT: &str = "session/submit";
pub const METHOD_STEER: &str = "session/steer";
pub const METHOD_FOLLOWUP: &str = "session/followup";
pub const METHOD_APPROVE: &str = "session/approve";
pub const METHOD_ANSWER: &str = "session/answer";
pub const METHOD_CANCEL: &str = "session/cancel";
pub const METHOD_REWIND: &str = "session/rewind";
pub const METHOD_TOOLS_ROUTE: &str = "tools/route";
pub const METHOD_PLUGINS_LIST: &str = "plugins/list";

pub const ERR_PARSE: i32 = -32700;
pub const ERR_INVALID_REQUEST: i32 = -32600;
pub const ERR_METHOD_NOT_FOUND: i32 = -32601;
pub const ERR_INVALID_PARAMS: i32 = -32602;
pub const ERR_INTERNAL: i32 = -32603;

/// JSON-RPC error returned by a [`SessionHandler`].
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(ERR_INVALID_PARAMS, message)
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(ERR_METHOD_NOT_FOUND, format!("method not found: {method}"))
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ERR_INTERNAL, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug)]
pub enum ServerError {
    Protocol(ProtocolError),
    Io(std::io::Error),
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for ServerError {}

impl From<ProtocolError> for ServerError {
    fn from(e: ProtocolError) -> Self {
        Self::Protocol(e)
    }
}

impl From<std::io::Error> for ServerError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Application logic behind the wire. Every command arrives already contract-validated.
pub trait SessionHandler: Send {
    fn initialize(&mut self, _params: Option<&Value>) -> Result<Value, RpcError> {
        Ok(json!({
            "protocol_version": 1,
            "server": {"name": "lyon", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {
                "prompt": true,
                "steer": true,
                "followup": true,
                "approve": true,
                "answer": true,
                "cancel": true,
                "rewind": true,
                "tools_route": true,
                "plugins": true
            }
        }))
    }

    fn submit(&mut self, _cmd: SubmitCommand) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(METHOD_PROMPT))
    }

    fn steer(&mut self, _cmd: SteerCommand) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(METHOD_STEER))
    }

    fn follow_up(&mut self, _cmd: FollowUpCommand) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(METHOD_FOLLOWUP))
    }

    fn approve(&mut self, _cmd: ApproveCommand) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(METHOD_APPROVE))
    }

    fn answer(&mut self, _cmd: AnswerCommand) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(METHOD_ANSWER))
    }

    fn cancel(&mut self, _cmd: CancelCommand) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(METHOD_CANCEL))
    }

    fn rewind(&mut self, _cmd: RewindCommand) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(METHOD_REWIND))
    }

    fn tools_route(&mut self, _req: ToolRouteRequest) -> Result<ToolRouteResponse, RpcError> {
        Err(RpcError::method_not_found(METHOD_TOOLS_ROUTE))
    }

    fn plugins_list(&mut self) -> Result<Value, RpcError> {
        Ok(json!({ "plugins": [] }))
    }

    /// Invoked when the transport closes (EOF) so handlers can cancel/reap in-flight turns.
    fn shutdown(&mut self) {}
}

/// What one inbound frame produced: at most one response (requests only) plus stream notifications.
#[derive(Debug, Default)]
pub struct DispatchOutcome {
    pub response: Option<Response>,
    pub notifications: Vec<Notification>,
}

impl DispatchOutcome {
    /// Encode into NDJSON lines, re-asserting the ACP contract on every outbound frame.
    pub fn to_lines(&self) -> Result<Vec<Vec<u8>>, ServerError> {
        let mut lines = Vec::with_capacity(self.notifications.len() + usize::from(self.response.is_some()));
        for notif in &self.notifications {
            let value = serde_json::to_value(notif).map_err(|e| ServerError::Protocol(ProtocolError::Decode(e.to_string())))?;
            validate_acp_frame(&value)?;
            lines.push(encode_ndjson_line(notif)?);
        }
        if let Some(resp) = &self.response {
            let value = serde_json::to_value(resp).map_err(|e| ServerError::Protocol(ProtocolError::Decode(e.to_string())))?;
            validate_acp_frame(&value)?;
            lines.push(encode_ndjson_line(resp)?);
        }
        Ok(lines)
    }
}

/// JSON-RPC 2.0 / ACP request dispatcher.
pub struct AcpServer<H: SessionHandler> {
    handler: H,
    sequencer: Arc<StreamSequencer>,
    handled: u64,
    event_rx: Option<tokio::sync::mpsc::UnboundedReceiver<(String, Value)>>,
}

impl<H: SessionHandler> AcpServer<H> {
    pub fn new(handler: H) -> Self {
        Self {
            handler,
            sequencer: Arc::new(StreamSequencer::new("str_main")),
            handled: 0,
            event_rx: None,
        }
    }

    pub fn with_stream_id(handler: H, stream_id: impl Into<String>) -> Self {
        Self {
            handler,
            sequencer: Arc::new(StreamSequencer::new(stream_id)),
            handled: 0,
            event_rx: None,
        }
    }

    /// Attach an async event stream emitted by in-flight turns (deltas, tool events, approvals,
    /// steering deliveries, completions) so `run_stdio_loop` forwards them as contract-valid
    /// `lyon/stream` notifications in real time.
    pub fn with_events(mut self, rx: tokio::sync::mpsc::UnboundedReceiver<(String, Value)>) -> Self {
        self.event_rx = Some(rx);
        self
    }

    pub fn sequencer(&self) -> &Arc<StreamSequencer> {
        &self.sequencer
    }

    pub fn handled(&self) -> u64 {
        self.handled
    }

    pub fn handler_mut(&mut self) -> &mut H {
        &mut self.handler
    }

    /// Dispatch one already-parsed JSON value.
    pub fn handle_value(&mut self, value: Value) -> DispatchOutcome {
        match validate_acp_frame(&value) {
            Ok(AcpFrame::Request(req)) => self.handle_request(req),
            // Notifications and stray responses need no reply.
            Ok(_) => DispatchOutcome::default(),
            Err(err) => {
                let id = value
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("-")
                    .to_owned();
                DispatchOutcome {
                    response: make_error_response(id, ERR_INVALID_REQUEST, err.to_string(), None).ok(),
                    notifications: Vec::new(),
                }
            }
        }
    }

    /// Dispatch one raw NDJSON line (invalid JSON is answered with a parse-error response).
    pub fn handle_line(&mut self, line: &[u8]) -> Vec<Vec<u8>> {
        let outcome = match decode_ndjson_line(line) {
            Ok(AcpFrame::Request(req)) => self.handle_request(req),
            Ok(_) => DispatchOutcome::default(),
            Err(err) => {
                let id = std::str::from_utf8(line)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
                    .unwrap_or_else(|| "-".into());
                let code = if matches!(err, ProtocolError::Decode(_)) { ERR_PARSE } else { ERR_INVALID_REQUEST };
                DispatchOutcome {
                    response: make_error_response(id, code, err.to_string(), None).ok(),
                    notifications: Vec::new(),
                }
            }
        };
        outcome.to_lines().unwrap_or_default()
    }

    fn handle_request(&mut self, req: Request) -> DispatchOutcome {
        self.handled += 1;
        let Request { id, method, params, .. } = req;
        let params_value = params.clone().unwrap_or(Value::Null);

        let (method_for_event, outcome): (&'static str, Result<Value, RpcError>) = match method.as_str() {
            METHOD_INITIALIZE => ("session_ready", self.handler.initialize(params.as_ref())),
            METHOD_PROMPT | METHOD_SUBMIT => (
                "turn_started",
                parse_validated::<SubmitCommand>("acp_jsonrpc", "SubmitCommand", &params_value)
                    .and_then(|cmd| self.handler.submit(cmd)),
            ),
            METHOD_STEER => (
                "steer_applied",
                parse_validated::<SteerCommand>("acp_jsonrpc", "SteerCommand", &params_value)
                    .and_then(|cmd| self.handler.steer(cmd)),
            ),
            METHOD_FOLLOWUP => (
                "followup_queued",
                parse_validated::<FollowUpCommand>("acp_jsonrpc", "FollowUpCommand", &params_value)
                    .and_then(|cmd| self.handler.follow_up(cmd)),
            ),
            METHOD_APPROVE => (
                "approval_resolved",
                parse_validated::<ApproveCommand>("acp_jsonrpc", "ApproveCommand", &params_value)
                    .and_then(|cmd| self.handler.approve(cmd)),
            ),
            METHOD_ANSWER => (
                "answer_recorded",
                parse_validated::<AnswerCommand>("acp_jsonrpc", "AnswerCommand", &params_value)
                    .and_then(|cmd| self.handler.answer(cmd)),
            ),
            METHOD_CANCEL => (
                "turn_cancelled",
                parse_validated::<CancelCommand>("acp_jsonrpc", "CancelCommand", &params_value)
                    .and_then(|cmd| self.handler.cancel(cmd)),
            ),
            METHOD_REWIND => (
                "rewind_applied",
                parse_validated::<RewindCommand>("acp_jsonrpc", "RewindCommand", &params_value)
                    .and_then(|cmd| self.handler.rewind(cmd)),
            ),
            METHOD_TOOLS_ROUTE => (
                "tools_routed",
                parse_validated::<ToolRouteRequest>("tool_router", "ToolRouteRequest", &params_value).and_then(|route_req| {
                    let resp = self.handler.tools_route(route_req)?;
                    let value = serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))?;
                    validate("tool_router", "ToolRouteResponse", &value)
                        .map_err(|v| RpcError::internal(format!("invalid ToolRouteResponse: {} ({})", v.detail, v.code)))?;
                    Ok(value)
                }),
            ),
            METHOD_PLUGINS_LIST => ("plugins_listed", self.handler.plugins_list()),
            other => ("unknown_method", Err(RpcError::method_not_found(other))),
        };

        match outcome {
            Ok(result) => {
                let response = match make_result_response(id, result.clone()) {
                    Ok(r) => r,
                    Err(e) => return DispatchOutcome { response: make_error_response("-", ERR_INTERNAL, e.to_string(), None).ok(), notifications: Vec::new() },
                };
                let notifications = self.emit(method_for_event, &method, result);
                DispatchOutcome { response: Some(response), notifications }
            }
            Err(err) => DispatchOutcome {
                response: make_error_response(id, err.code, err.message, err.data).ok(),
                notifications: Vec::new(),
            },
        }
    }

    fn emit(&self, event: &'static str, method: &str, result: Value) -> Vec<Notification> {
        let data = json!({ "method": method, "result": result });
        self.emit_dynamic(event, data).into_iter().collect()
    }

    fn emit_dynamic(&self, event: &str, data: Value) -> Option<Notification> {
        let ev = self.sequencer.next_event(event, Some(data)).ok()?;
        let params = serde_json::to_value(&ev).ok()?;
        let notif = make_notification(METHOD_STREAM, Some(params)).ok()?;
        let val = serde_json::to_value(&notif).ok()?;
        validate_acp_frame(&val).ok()?;
        Some(notif)
    }

    /// NDJSON loop over any async reader/writer pair (stdio in production, duplex pipes in tests).
    /// Maximum NDJSON frame size accepted by `run_stdio_loop` (4 MiB).
    pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

    pub async fn run_stdio_loop<R, W>(&mut self, mut reader: R, mut writer: W) -> Result<(), ServerError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut buf = Vec::new();
        let mut exceeded = false;
        loop {
            let mut eof = false;
            let mut line_ready = false;
            tokio::select! {
                biased;
                maybe_ev = async {
                    match self.event_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match maybe_ev {
                        Some((event_name, data)) => {
                            if let Some(notif) = self.emit_dynamic(&event_name, data) {
                                if let Ok(bytes) = encode_ndjson_line(&notif) {
                                    writer.write_all(&bytes).await?;
                                    writer.flush().await?;
                                }
                            }
                        }
                        None => {
                            self.event_rx = None;
                        }
                    }
                }
                res = reader.fill_buf() => {
                    let avail = res?;
                    if avail.is_empty() {
                        eof = true;
                    } else if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
                        let take = nl + 1;
                        if !exceeded && buf.len() + take <= Self::MAX_LINE_BYTES {
                            buf.extend_from_slice(&avail[..take]);
                        } else {
                            exceeded = true;
                        }
                        reader.consume(take);
                        line_ready = true;
                    } else {
                        let take = avail.len();
                        if !exceeded && buf.len() + take <= Self::MAX_LINE_BYTES {
                            buf.extend_from_slice(avail);
                        } else {
                            exceeded = true;
                        }
                        reader.consume(take);
                    }
                }
            }

            if line_ready || (eof && (!buf.is_empty() || exceeded)) {
                if exceeded {
                    let resp = make_error_response("0", ERR_INVALID_REQUEST, "frame exceeds 4 MiB limit", None)
                        .expect("static error response");
                    if let Ok(bytes) = encode_ndjson_line(&resp) {
                        writer.write_all(&bytes).await?;
                        writer.flush().await?;
                    }
                } else if !buf.is_empty() && !buf.iter().all(|b| b.is_ascii_whitespace()) {
                    for line in self.handle_line(&buf) {
                        writer.write_all(&line).await?;
                    }
                    writer.flush().await?;
                }
                buf.clear();
                exceeded = false;
            }

            if eof {
                self.handler.shutdown();
                if let Some(mut rx) = self.event_rx.take() {
                    while let Ok((event_name, data)) = rx.try_recv() {
                        if let Some(notif) = self.emit_dynamic(&event_name, data) {
                            if let Ok(bytes) = encode_ndjson_line(&notif) {
                                writer.write_all(&bytes).await?;
                            }
                        }
                    }
                    writer.flush().await?;
                }
                break;
            }
        }
        Ok(())
    }

    /// NDJSON loop bound to this process's stdin/stdout.
    pub async fn run_stdio(&mut self) -> Result<(), ServerError> {
        let reader = tokio::io::BufReader::new(tokio::io::stdin());
        let writer = tokio::io::stdout();
        self.run_stdio_loop(reader, writer).await
    }
}

fn parse_validated<T: serde::de::DeserializeOwned>(contract: &'static str, type_name: &str, params: &Value) -> Result<T, RpcError> {
    validate(contract, type_name, params).map_err(|v| RpcError::invalid_params(format!("{type_name}: {} ({})", v.detail, v.code)))?;
    serde_json::from_value(params.clone()).map_err(|e| RpcError::invalid_params(format!("{type_name}: {e}")))
}

/// Convenience bridge for handlers answering `tools/route` through the core router.
pub fn route_tools(router: &ToolRouter, req: &ToolRouteRequest, deny: &[String]) -> Result<ToolRouteResponse, RpcError> {
    router.route(req, deny).map_err(|e| RpcError::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyon_protocol::acp_jsonrpc::StreamEvent;
    use lyon_protocol::make_request;

    #[derive(Default)]
    struct EchoHandler {
        seen: Vec<String>,
    }

    impl SessionHandler for EchoHandler {
        fn submit(&mut self, cmd: SubmitCommand) -> Result<Value, RpcError> {
            self.seen.push(cmd.prompt.clone());
            Ok(json!({ "turn_id": "turn_1", "session_id": cmd.session_id }))
        }

        fn cancel(&mut self, cmd: CancelCommand) -> Result<Value, RpcError> {
            Ok(json!({ "cancelled": true, "session_id": cmd.session_id }))
        }

        fn tools_route(&mut self, req: ToolRouteRequest) -> Result<ToolRouteResponse, RpcError> {
            use lyon_protocol::desktop::RiskLevel;
            use lyon_protocol::tool_router::{ToolCluster, ToolDescriptor};
            let descriptors = vec![ToolDescriptor {
                name: "read_file".into(),
                cluster: ToolCluster::Codeintel,
                description: None,
                risk: RiskLevel::SafeRead,
                cost_ms: 1,
                input_schema: None,
                requires_approval: None,
                plugin: None,
            }];
            route_tools(&ToolRouter::new(descriptors), &req, &[])
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    #[test]
    fn unknown_method_returns_contract_valid_error() {
        let mut srv = AcpServer::new(EchoHandler::default());
        let req = make_request("req-9", "nope/missing", None).unwrap();
        let out = srv.handle_value(serde_json::to_value(&req).unwrap());
        let resp = out.response.expect("error response");
        assert_eq!(resp.error.as_ref().expect("error").code, ERR_METHOD_NOT_FOUND);
        let value = serde_json::to_value(&resp).unwrap();
        validate("acp_jsonrpc", "Response", &value).unwrap();
        assert!(out.notifications.is_empty());
    }

    #[test]
    fn invalid_submit_params_are_rejected_before_handler() {
        let mut srv = AcpServer::new(EchoHandler::default());
        let req = make_request("req-1", METHOD_PROMPT, Some(json!({"session_id": "s1", "prompt": ""}))).unwrap();
        let out = srv.handle_value(serde_json::to_value(&req).unwrap());
        let err = out.response.unwrap().error.unwrap();
        assert_eq!(err.code, ERR_INVALID_PARAMS);
        assert!(srv.handler_mut().seen.is_empty());
    }

    #[test]
    fn malformed_line_yields_parse_error_response() {
        let mut srv = AcpServer::new(EchoHandler::default());
        let lines = srv.handle_line(b"{not json");
        assert_eq!(lines.len(), 1);
        let frame = decode_ndjson_line(&lines[0]).unwrap();
        let AcpFrame::Response(resp) = frame else { panic!("expected response") };
        assert_eq!(resp.error.unwrap().code, ERR_PARSE);
    }

    #[test]
    fn stream_notifications_carry_monotonic_seq() {
        let mut srv = AcpServer::new(EchoHandler::default());
        let mut seqs = Vec::new();
        for i in 0..3 {
            let req = make_request(format!("req-{i}"), METHOD_CANCEL, Some(json!({"session_id": "ses_1"}))).unwrap();
            let out = srv.handle_value(serde_json::to_value(&req).unwrap());
            assert_eq!(out.notifications.len(), 1);
            let notif = &out.notifications[0];
            assert_eq!(notif.method, METHOD_STREAM);
            let ev: StreamEvent = serde_json::from_value(notif.params.clone().unwrap()).unwrap();
            validate("acp_jsonrpc", "StreamEvent", &serde_json::to_value(&ev).unwrap()).unwrap();
            seqs.push(ev.seq);
        }
        assert_eq!(seqs, vec![1, 2, 3]);
    }

    #[test]
    fn stdio_loop_answers_initialize_and_prompt_over_duplex() {
        rt().block_on(async {
            let (mut client_write, server_read) = tokio::io::duplex(16 * 1024);
            let (server_write, client_read) = tokio::io::duplex(16 * 1024);
            let mut srv = AcpServer::new(EchoHandler::default());
            let task = tokio::spawn(async move {
                srv.run_stdio_loop(tokio::io::BufReader::new(server_read), server_write).await
            });

            let init = make_request("req-1", METHOD_INITIALIZE, None).unwrap();
            let prompt = make_request("req-2", METHOD_PROMPT, Some(json!({"session_id": "ses_1", "prompt": "hi"}))).unwrap();
            for req in [&init, &prompt] {
                client_write.write_all(&encode_ndjson_line(req).unwrap()).await.unwrap();
            }
            client_write.flush().await.unwrap();
            drop(client_write);

            let mut reader = tokio::io::BufReader::new(client_read);
            let mut buf = Vec::new();
            let mut responses = Vec::new();
            loop {
                buf.clear();
                let n = reader.read_until(b'\n', &mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                if let AcpFrame::Response(r) = decode_ndjson_line(&buf).unwrap() {
                    responses.push(r);
                }
            }
            assert_eq!(responses.len(), 2);
            assert_eq!(responses[0].id, "req-1");
            assert_eq!(responses[1].id, "req-2");
            assert!(responses[1].result.as_ref().unwrap().get("turn_id").is_some());
            task.await.unwrap().unwrap();
        });
    }
}
