// Part client of `broker.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

impl SessionClient {
    pub fn try_attach(session_id: &str, runtime: &tokio::runtime::Handle) -> Option<Self> {
        let descriptor = descriptor_path(session_id).ok()?;
        Self::try_attach_at(session_id, &descriptor, runtime)
    }

    fn try_attach_at(
        session_id: &str,
        descriptor: &Path,
        runtime: &tokio::runtime::Handle,
    ) -> Option<Self> {
        let (addr, token) = read_descriptor(descriptor, session_id)?;
        let base_url = format!("http://{addr}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(HEALTH_TIMEOUT)
            .build()
            .ok()?;

        let healthy = runtime.block_on(async {
            let resp = client
                .get(format!("{base_url}/health"))
                .bearer_auth(&token)
                .timeout(HEALTH_TIMEOUT)
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let body: Value = resp.json().await.ok()?;
            if body.get("session_id").and_then(Value::as_str) != Some(session_id) {
                return None;
            }
            let pid = body
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let version = body
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((pid, version))
        });
        let (health_pid, health_version) = healthy?;
        let (desc_pid, desc_version) = read_descriptor_meta(descriptor, session_id);
        let host_pid = health_pid.or(desc_pid);
        let host_version = health_version.or(desc_version);

        let (tx, rx) = mpsc::channel(BROADCAST_CAP);
        let closed = Arc::new(AtomicBool::new(false));
        let reader_closed = closed.clone();
        let reader_client = client.clone();
        let reader_url = format!("{base_url}/events");
        let reader_token = token.clone();
        let reader = runtime.spawn(async move {
            let ok = stream_events(reader_client, reader_url, reader_token, tx).await;
            let _ = ok;
            reader_closed.store(true, Ordering::Release);
        });

        Some(Self {
            session_id: session_id.to_owned(),
            host_pid,
            host_version,
            base_url,
            token,
            client,
            runtime: runtime.clone(),
            rx,
            closed,
            reader,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn host_pid(&self) -> Option<u32> {
        self.host_pid
    }

    pub fn host_version(&self) -> Option<&str> {
        self.host_version.as_deref()
    }

    pub fn try_recv(&mut self) -> Option<WireEvent> {
        self.rx.try_recv().ok()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Authenticated per-task replay for an attached terminal: the journal of
    /// `task_id` after global seq `after`, with `truncated` reporting evicted rows.
    /// Returns `None` when the host is unreachable or refuses the token.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn replay_task(&self, task_id: &str, after: u64) -> Option<Value> {
        let client = self.client.clone();
        let url = format!("{}/replay?task_id={}&after={after}", self.base_url, urlencode(task_id));
        let token = self.token.clone();
        self.runtime.block_on(async move {
            let resp = client.get(url).bearer_auth(token).timeout(CMD_TIMEOUT).send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            resp.json::<Value>().await.ok()
        })
    }

    pub fn submit(&self, prompt: String) -> bool {
        let client = self.client.clone();
        let url = format!("{}/prompt", self.base_url);
        let token = self.token.clone();
        let closed = self.closed.clone();
        self.runtime.block_on(async move {
            match client
                .post(url)
                .bearer_auth(token)
                .timeout(CMD_TIMEOUT)
                .json(&json!({ "text": prompt }))
                .send()
                .await
            {
                Ok(resp) => resp.status().is_success(),
                Err(_) => {
                    closed.store(true, Ordering::Release);
                    false
                }
            }
        })
    }

    /// Sends a canonical `lyon-contracts` `SteerHttpRequest` to `POST /steer` and returns a
    /// contract-valid, HTTP-status-consistent `SteerHttpResponse`.
    /// Legacy 404/405 responses degrade cleanly without closing the client; malformed or
    /// status-inconsistent payloads are rejected as `Err(SteerClientError::Malformed(_))`
    /// and NEVER synthesized into `accepted: true`.
    pub fn steer_contract(
        &self,
        req: &lyon_contracts::steering::SteerHttpRequest,
    ) -> std::result::Result<lyon_contracts::steering::SteerHttpResponse, SteerClientError> {
        let client = self.client.clone();
        let url = format!("{}/steer", self.base_url);
        let token = self.token.clone();
        let closed = self.closed.clone();
        let payload = req.clone();
        self.runtime.block_on(async move {
            match client
                .post(url)
                .bearer_auth(token)
                .timeout(CMD_TIMEOUT)
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    if matches!(code, 404 | 405) {
                        return Ok(lyon_contracts::steering::SteerHttpResponse {
                            status: 404,
                            accepted: false,
                            item_id: None,
                            queue_depth: None,
                            fallback: Some("queue_next_turn".to_owned()),
                            error: Some("legacy host does not support POST /steer".to_owned()),
                        });
                    }
                    let bytes = resp.bytes().await.map_err(|e| {
                        SteerClientError::Malformed(format!("failed reading HTTP {code} body: {e}"))
                    })?;
                    let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
                        SteerClientError::Malformed(format!("invalid JSON on HTTP {code}: {e}"))
                    })?;
                    lyon_contracts::validate("steering", "SteerHttpResponse", &value).map_err(
                        |e| {
                            SteerClientError::Malformed(format!(
                                "contract violation on HTTP {code}: {e}"
                            ))
                        },
                    )?;
                    let parsed: lyon_contracts::steering::SteerHttpResponse =
                        serde_json::from_value(value).map_err(|e| {
                            SteerClientError::Malformed(format!(
                                "decode failed on HTTP {code}: {e}"
                            ))
                        })?;
                    if parsed.status as u16 != code {
                        return Err(SteerClientError::Malformed(format!(
                            "HTTP status {code} disagrees with body status {}",
                            parsed.status
                        )));
                    }
                    if code == 200 && !parsed.accepted {
                        return Err(SteerClientError::Malformed(
                            "HTTP 200 response must have accepted=true".to_owned(),
                        ));
                    }
                    Ok(parsed)
                }
                Err(_) => {
                    closed.store(true, Ordering::Release);
                    Err(SteerClientError::Transport)
                }
            }
        })
    }

    pub fn steer(&self, prompt: String) -> SteerPostResult {
        let req = lyon_contracts::steering::SteerHttpRequest {
            turn_id: "active".to_owned(),
            text: prompt,
            source: Some(lyon_contracts::steering::SteeringSource::Broker),
            priority: Some(lyon_contracts::steering::SteeringPriority::UserSteer),
            mode: Some(lyon_contracts::steering::DeliveryMode::OneAtATime),
        };
        match self.steer_contract(&req) {
            Ok(resp) if resp.accepted && resp.status == 200 => SteerPostResult::Accepted,
            Ok(resp) if resp.status == 404 => SteerPostResult::Unsupported,
            Ok(resp) if resp.status == 410 => SteerPostResult::Closed,
            Ok(_) | Err(SteerClientError::Malformed(_)) => SteerPostResult::Rejected,
            Err(SteerClientError::Transport) => SteerPostResult::Disconnected,
        }
    }

    pub fn approve(&self, id: u64, decision: Decision) {
        let label = match decision {
            Decision::UnsandboxedOnce | Decision::UnsandboxedSession => return,
            Decision::Once => "once",
            Decision::Session => "session",
            Decision::Always => "always",
            Decision::Deny => "deny",
        };
        self.post_json("/approve", json!({ "id": id, "decision": label }));
    }

    /// Answers a question the host is waiting on; `None` cancels it.
    pub fn answer_question(&self, id: u64, answer: Option<String>) {
        self.post_json("/question", json!({ "id": id, "answer": answer }));
    }

    pub fn set_effort(&self, effort: crate::Effort) {
        self.post_json("/effort", json!({ "effort": crate::label(effort) }));
    }

    pub fn cancel(&self) {
        self.post_json("/cancel", json!({}));
    }

    fn post_json(&self, path: &str, body: Value) {
        let client = self.client.clone();
        let url = format!("{}{}", self.base_url, path);
        let token = self.token.clone();
        let closed = self.closed.clone();
        self.runtime.spawn(async move {
            let res = client
                .post(url)
                .bearer_auth(token)
                .timeout(CMD_TIMEOUT)
                .json(&body)
                .send()
                .await;
            if !res.is_ok_and(|response| response.status().is_success()) {
                closed.store(true, Ordering::Release);
            }
        });
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn stream_events(
    client: reqwest::Client,
    url: String,
    token: String,
    tx: mpsc::Sender<WireEvent>,
) -> Option<()> {
    let resp = client.get(url).bearer_auth(token).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    let mut data_lines = Vec::new();
    let mut last_seq: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let mut line = buf.drain(..=pos).collect::<Vec<_>>();
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            let text = String::from_utf8_lossy(&line);
            if text.is_empty() {
                if !data_lines.is_empty() {
                    let joined = data_lines.join("\n");
                    data_lines.clear();
                    if let Ok(val) = serde_json::from_str::<Value>(&joined) {
                        let seq = val.get("seq").and_then(Value::as_u64).unwrap_or(0);
                        if seq > 0 && seq <= last_seq {
                            continue;
                        }
                        if seq > 0 {
                            last_seq = seq;
                        }
                        let payload = val.get("event").unwrap_or(&val);
                        if let Some(ev) = WireEvent::from_json(payload) {
                            let closing = matches!(ev, WireEvent::HostClosing);
                            if tx.try_send(ev).is_err() || closing {
                                return Some(());
                            }
                        }
                    }
                }
            } else if let Some(rest) = text.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_owned());
            }
        }
    }
    Some(())
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    token.as_bytes().ct_eq(expected.as_bytes()).into()
}

async fn health_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let (busy, queued) = state
        .snapshot
        .lock()
        .map(|s| (s.busy, s.queued))
        .unwrap_or((false, 0));
    Ok(Json(json!({
        "session_id": state.session_id,
        "pid": std::process::id(),
        "version": env!("CARGO_PKG_VERSION"),
        "busy": busy,
        "queued": queued,
    })))
}

async fn events_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let rx = state.tx.subscribe();
    let (replay, high_water) = if let Ok(snap) = state.snapshot.lock() {
        let mut list = Vec::with_capacity(snap.turn_events.len() + 5);
        list.push((
            0,
            WireEvent::State {
                status: snap.status.clone(),
                queued: snap.queued,
                busy: snap.busy,
            },
        ));
        list.extend(snap.turn_events.iter().cloned());
        // Snapshot semantics are replayed with sequence 0: the server already filters live
        // broadcasts against `high_water`, so the client's monotonic dedupe must not drop a
        // retained snapshot that was published earlier than the ring's newest frame.
        if let Some((_, event)) = &snap.latest_subagents {
            list.push((0, event.clone()));
        }
        if let Some((_, event)) = &snap.latest_tasks {
            list.push((0, event.clone()));
        }
        if let Some((_, event)) = &snap.pending_approval {
            list.push((0, event.clone()));
        }
        if let Some((id, question, options, multi, _)) = &snap.pending_question {
            list.push((
                0,
                WireEvent::QuestionRequested {
                    id: *id,
                    question: question.clone(),
                    options: options.clone(),
                    multi: *multi,
                },
            ));
        }
        (list, snap.high_water)
    } else {
        (Vec::new(), 0)
    };

    let stream = async_stream_events(replay, high_water, rx);
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

/// Authenticated per-task replay: `GET /replay?task_id=<id>&after=<seq>` returns the
/// journal of one task after the client's cursor, plus explicit truncation metadata.
/// A client that reconnects mid-turn or after `TurnDone` compares this trace with
/// what it already rendered instead of guessing from live state.
async fn replay_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let Some(task_id) = query.get("task_id") else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let after = query.get("after").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let (events, truncated, newest, done) = state.replay_task(task_id, after);
    Ok(Json(json!({
        "session_id": state.session_id,
        "task_id": task_id,
        "after": after,
        "newest_seq": newest,
        "truncated": truncated,
        "done": done,
        "events": events.iter().map(JournalEntry::replay_json).collect::<Vec<_>>(),
    })))
}

fn async_stream_events(
    replay: Vec<(u64, WireEvent)>,
    high_water: u64,
    mut rx: broadcast::Receiver<(u64, WireEvent)>,
) -> impl futures_util::Stream<Item = Result<SseEvent, Infallible>> + use<> {
    let (tx, out_rx) = mpsc::channel::<Result<SseEvent, Infallible>>(BROADCAST_CAP);
    tokio::spawn(async move {
        let last_replayed = high_water;
        for (seq, ev) in replay {
            let frame = json!({ "seq": seq, "event": ev.to_json() });
            let item = SseEvent::default().data(frame.to_string());
            if tx.try_send(Ok(item)).is_err() {
                return;
            }
        }
        loop {
            match rx.recv().await {
                Ok((seq, ev)) => {
                    if seq > 0 && seq <= last_replayed {
                        continue;
                    }
                    let closing = matches!(ev, WireEvent::HostClosing);
                    let frame = json!({ "seq": seq, "event": ev.to_json(), "semantic": ev.semantic(), "category": SessionHost::category_of(&ev) });
                    let item = SseEvent::default().data(frame.to_string());
                    if tx.try_send(Ok(item)).is_err() || closing {
                        return;
                    }
                }
                // Never continue a stream with a hole: the missing frame may be
                // TurnDone. Closing forces the peer out of the stale busy state.
                Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    futures_util::stream::unfold(out_rx, |mut r| async move {
        r.recv().await.map(|item| (item, r))
    })
}

/// The JSON body of a POST to the host. The bearer token is checked before anything else,
/// so a request without one is refused whatever it carries, rather than answered about its
/// content type or its JSON first as the `Json` extractor would. With the token, the
/// statuses are the ones that extractor gives: 415 without a JSON content type, 400 for a
/// body that is not JSON, 413 over the body limit.
async fn json_body(state: &BrokerState, request: Request) -> Result<Value, StatusCode> {
    if !authorized(request.headers(), &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let json = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let essence = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            essence == "application/json"
                || (essence.starts_with("application/") && essence.ends_with("+json"))
        });
    if !json {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    // The limit is the router's own, applied as the `Json` extractor would apply it.
    let body = request.into_limited_body();
    let body = to_bytes(body, usize::MAX).await.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)
}

async fn prompt_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    let body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(status) => return status,
    };
    let Some(text) = body.get("text").and_then(Value::as_str) else {
        return StatusCode::BAD_REQUEST;
    };
    if text.trim().is_empty() {
        return StatusCode::BAD_REQUEST;
    }
    if state.snapshot.lock().is_ok_and(|snap| snap.queued >= 8) {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    let _ = state.cmd_tx.send(RemoteCommand::Submit {
        prompt: text.to_owned(),
    });
    StatusCode::ACCEPTED
}

fn steer_json_response(
    resp: lyon_contracts::steering::SteerHttpResponse,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let status = StatusCode::from_u16(resp.status as u16).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
    (status, axum::Json(resp)).into_response()
}

async fn steer_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> axum::response::Response {
    steer_handler_with_timeout(state, request, STEER_ADMIT_TIMEOUT).await
}

async fn steer_handler_with_timeout(
    state: Arc<BrokerState>,
    request: Request,
    timeout: Duration,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(StatusCode::UNAUTHORIZED) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(StatusCode::PAYLOAD_TOO_LARGE) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => {
            return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
                status: 422,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: None,
                error: Some("invalid JSON steering request".to_owned()),
            });
        }
    };
    // Legacy callers omitting `turn_id` target `"active"`; explicit blank `turn_id` fails with 422.
    if let Some(obj) = body.as_object_mut()
        && !obj.contains_key("turn_id")
    {
        obj.insert("turn_id".to_owned(), json!("active"));
    }
    if let Err(err) = lyon_contracts::validate("steering", "SteerHttpRequest", &body) {
        return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
            status: 422,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: None,
            error: Some(err.to_string()),
        });
    }
    let parsed: lyon_contracts::steering::SteerHttpRequest = match serde_json::from_value(body) {
        Ok(req) => req,
        Err(err) => {
            return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
                status: 422,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: None,
                error: Some(err.to_string()),
            });
        }
    };
    if parsed.text.trim().is_empty() || parsed.turn_id.trim().is_empty() {
        return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
            status: 422,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: None,
            error: Some("steering text and turn_id must not be blank".to_owned()),
        });
    }
    let (responder, mut reply_rx) = SteerResponder::new_pair(timeout);
    let _drop_guard = SteerCancelGuard(responder.clone());
    let cmd = RemoteCommand::Steer {
        turn_id: parsed.turn_id,
        prompt: parsed.text,
        source: parsed.source,
        priority: parsed.priority,
        mode: parsed.mode,
        reply: responder.clone(),
    };
    if state.cmd_tx.send(cmd).is_err() {
        let _ = responder.cancel_on_timeout();
        return steer_json_response(lyon_contracts::steering::SteerHttpResponse {
            status: 410,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: Some("queue_next_turn".to_owned()),
            error: Some("session host command channel closed".to_owned()),
        });
    }
    match tokio::time::timeout(timeout, &mut reply_rx).await {
        Ok(Ok(resp)) => steer_json_response(resp),
        Ok(Err(_)) => steer_json_response(lyon_contracts::steering::SteerHttpResponse {
            status: 410,
            accepted: false,
            item_id: None,
            queue_depth: None,
            fallback: Some("queue_next_turn".to_owned()),
            error: Some("session host did not acknowledge steering request".to_owned()),
        }),
        Err(_) => {
            // Atomically cancel admission so the host can NEVER enqueue late after we return 410.
            // If the host had already transitioned to Responded right at the deadline, return its
            // exact response instead of causing split-brain.
            if !responder.cancel_on_timeout()
                && let Ok(resp) = reply_rx.try_recv()
            {
                return steer_json_response(resp);
            }
            steer_json_response(lyon_contracts::steering::SteerHttpResponse {
                status: 410,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: Some("queue_next_turn".to_owned()),
                error: Some("session host steering acknowledgment timed out".to_owned()),
            })
        }
    }
}

async fn approve_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    let body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(status) => return status,
    };
    let Some(id) = body.get("id").and_then(Value::as_u64) else {
        return StatusCode::BAD_REQUEST;
    };
    let decision = match body.get("decision").and_then(Value::as_str) {
        Some("unsandboxed_once" | "unsandboxed_session") => return StatusCode::FORBIDDEN,
        Some("once") => Decision::Once,
        Some("session") => Decision::Session,
        Some("always") => Decision::Always,
        Some("deny") => Decision::Deny,
        _ => return StatusCode::BAD_REQUEST,
    };
    let claimed = match state.snapshot.lock() {
        Ok(mut snap) => {
            let matches = snap
                .pending_approval
                .as_ref()
                .is_some_and(|(_, ev)| matches!(ev, WireEvent::ApprovalRequested { id: cur, .. } if *cur == id));
            if matches {
                snap.pending_approval = None;
            }
            matches
        }
        Err(_) => false,
    };
    if !claimed {
        return StatusCode::CONFLICT;
    }
    if state.cmd_tx.send(RemoteCommand::Approve { id, decision }).is_err() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    StatusCode::ACCEPTED
}

/// Receives an attached terminal's answer: the chosen option or free text, or `null`
/// for a cancelled question.
async fn question_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    let body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(status) => return status,
    };
    let Some(id) = body.get("id").and_then(Value::as_u64) else {
        return StatusCode::BAD_REQUEST;
    };
    let answer = match body.get("answer") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return StatusCode::BAD_REQUEST,
    };
    let _ = state.cmd_tx.send(RemoteCommand::AnswerQuestion { id, answer });
    StatusCode::ACCEPTED
}

async fn effort_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> StatusCode {
    let body = match json_body(&state, request).await {
        Ok(body) => body,
        Err(status) => return status,
    };
    let Some(effort) = body.get("effort").and_then(Value::as_str).and_then(crate::Effort::parse_flexible) else {
        return StatusCode::BAD_REQUEST;
    };
    let _ = state.cmd_tx.send(RemoteCommand::SetEffort { effort });
    StatusCode::ACCEPTED
}

async fn cancel_handler(State(state): State<Arc<BrokerState>>, headers: HeaderMap) -> StatusCode {
    if !authorized(&headers, &state.token) {
        return StatusCode::UNAUTHORIZED;
    }
    let _ = state.cmd_tx.send(RemoteCommand::Cancel);
    StatusCode::ACCEPTED
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn descriptor_path(session_id: &str) -> crate::Result<PathBuf> {
    if !valid_session_id(session_id) {
        return Err("invalid session id".into());
    }
    Ok(platform::data_root()?
        .join("runtime")
        .join(format!("{session_id}.json")))
}

fn write_descriptor(path: &Path, payload: &Value) -> crate::Result<()> {
    let bytes = serde_json::to_vec(payload)?;
    platform::atomic_config(path, &bytes)
}

fn read_descriptor(path: &Path, expected_session: &str) -> Option<(String, String)> {
    let file = platform::open_config(path).ok()??;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, 16 * 1024), &mut bytes).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    if value.get("session_id").and_then(Value::as_str) != Some(expected_session) {
        return None;
    }
    let addr = value.get("addr").and_then(Value::as_str)?.to_owned();
    let token = value.get("token").and_then(Value::as_str)?.to_owned();
    let socket = addr.parse::<std::net::SocketAddr>().ok()?;
    if !socket.ip().is_loopback() || socket.port() == 0 || socket.to_string() != addr || token.is_empty() {
        return None;
    }
    Some((addr, token))
}

fn read_descriptor_meta(path: &Path, expected_session: &str) -> (Option<u32>, Option<String>) {
    let Ok(Some(file)) = platform::open_config(path) else {
        return (None, None);
    };
    let mut bytes = Vec::new();
    if std::io::Read::read_to_end(&mut std::io::Read::take(file, 16 * 1024), &mut bytes).is_err() {
        return (None, None);
    }
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None);
    };
    if value.get("session_id").and_then(Value::as_str) != Some(expected_session) {
        return (None, None);
    }
    let pid = value
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let version = value
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (pid, version)
}

#[cfg_attr(not(test), allow(dead_code))]
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

struct HostLock {
    dir: platform::Dir,
    name: String,
    file: std::fs::File,
}

impl Drop for HostLock {
    fn drop(&mut self) {
        // Unlink before releasing ownership. An opener holding the old inode
        // must verify the name again after acquiring its lock.
        if platform::same_private_file(&self.dir, &self.name, &self.file).is_ok() {
            let _ = self.dir.remove(&self.name);
        }
    }
}

fn try_lock_host(descriptor: &Path) -> Option<HostLock> {
    let parent = descriptor.parent()?;
    std::fs::create_dir_all(parent).ok()?;
    let dir = platform::open_absolute_dir(parent).ok()?;
    let name = descriptor.with_extension("lock").file_name()?.to_str()?.to_owned();
    let file = match dir.open_file(&name).ok()? {
        Some((file, _)) => file,
        None => dir.create_exclusive(&name).ok()?,
    };
    file.try_lock().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Older releases used the process umask. Repair a stale private lock
        // only after opening without following links and acquiring ownership.
        file.set_permissions(std::fs::Permissions::from_mode(0o600)).ok()?;
    }
    platform::same_private_file(&dir, &name, &file).ok()?;
    Some(HostLock { dir, name, file })
}

fn random_token(fill: impl FnOnce(&mut [u8]) -> bool) -> Option<String> {
    let mut bytes = [0u8; 32];
    fill(&mut bytes).then(|| bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(unix)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, buf))
        .is_ok()
}

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(alg: *mut std::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    status == 0
}

#[cfg(not(any(unix, windows)))]
fn fill_os_random(_buf: &mut [u8]) -> bool {
    false
}

fn bridge_workspace() -> String {
    std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .unwrap_or_else(|| ".".to_owned())
}

fn bridge_model_from_env() -> String {
    std::env::var("LYON_RUST_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// `true` once a v1 handshake was accepted; every other `/v1/*` route requires it.
fn bridge_ready(state: &BrokerState) -> bool {
    state
        .bridge
        .lock()
        .is_ok_and(|session| session.as_ref().is_some_and(|s| s.negotiated_v >= BRIDGE_VERSION_MIN))
}

fn bridge_gate(state: &BrokerState) -> Result<(), StatusCode> {
    if bridge_ready(state) {
        Ok(())
    } else {
        Err(StatusCode::PRECONDITION_FAILED)
    }
}

/// `POST /v1/handshake`: negotiates the bridge version and the capability set.
///
/// Invalid shapes are rejected with 400; a well-formed window that shares no version
/// or no capability with this host answers 200 with `accepted: false` so the client
/// can report the mismatch instead of guessing.
async fn v1_handshake_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::live_session::BridgeHandshakeResponse;
    let body = json_body(&state, request).await?;
    let window = |key: &str| body.get(key).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
    let (Some(min_v), Some(max_v)) = (window("min_bridge_v"), window("max_bridge_v")) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    if min_v < BRIDGE_VERSION_MIN || max_v < min_v {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Some(Value::Array(items)) = body.get("capabilities") else {
        return Err(StatusCode::BAD_REQUEST);
    };
    if items.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut requested = Vec::with_capacity(items.len());
    for item in items {
        let name = item.as_str().filter(|name| !name.trim().is_empty()).ok_or(StatusCode::BAD_REQUEST)?;
        requested.push(name.to_owned());
    }
    let overlaps = max_v.min(BRIDGE_VERSION_MAX) >= min_v.max(BRIDGE_VERSION_MIN);
    let capabilities: Vec<String> = BRIDGE_CAPABILITIES
        .iter()
        .filter(|cap| requested.iter().any(|name| name == **cap))
        .map(|cap| (*cap).to_owned())
        .collect();
    let accepted = overlaps && !capabilities.is_empty();
    let negotiated_v = if accepted { max_v.min(BRIDGE_VERSION_MAX) } else { BRIDGE_VERSION_MAX };
    let response = BridgeHandshakeResponse {
        negotiated_v,
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
        capabilities,
        accepted,
    };
    let json = serde_json::to_value(&response).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if accepted {
        let Ok(mut guard) = state.bridge.lock() else {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        };
        let session = guard.get_or_insert_with(BridgeSession::default);
        session.negotiated_v = response.negotiated_v;
        session.capabilities = response.capabilities.clone();
        if session.workspace.is_empty() {
            session.workspace = bridge_workspace();
        }
        if session.model.is_empty() {
            session.model = bridge_model_from_env();
        }
        drop(guard);
    }
    Ok(Json(json))
}

/// `GET /v1/session/context`: what the desktop shell needs to mirror the live session.
async fn v1_session_context_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::desktop::ExecutionMode;
    use lyon_contracts::live_session::SessionContextResponse;
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let Ok(guard) = state.bridge.lock() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Some(session) = guard.as_ref().filter(|s| s.negotiated_v >= BRIDGE_VERSION_MIN) else {
        return Err(StatusCode::PRECONDITION_FAILED);
    };
    let (workspace, active_model) = (session.workspace.clone(), session.model.clone());
    drop(guard);
    let turn_active = state.snapshot.lock().map(|snap| snap.busy).unwrap_or(false);
    let response = SessionContextResponse {
        session_id: state.session_id.clone(),
        workspace,
        active_model,
        execution_mode: ExecutionMode::AutoAct,
        turn_active,
    };
    Ok(Json(serde_json::to_value(&response).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?))
}

/// `GET /v1/events`: the ring of live-session envelopes as contract-shaped JSON, or a
/// real `text/event-stream` when the caller asks for SSE (`Accept: text/event-stream`
/// or `?stream=1`). The stream replays the ring first and then forwards every live
/// broadcast until the client disconnects; legacy JSON callers are unaffected.
async fn v1_events_handler(
    State(state): State<Arc<BrokerState>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !authorized(&headers, &state.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Err(status) = bridge_gate(&state) {
        return status.into_response();
    }
    if !wants_event_stream(&headers, &query) {
        return match v1_events_json(&state) {
            Ok(body) => Json(body).into_response(),
            Err(status) => status.into_response(),
        };
    }
    // Subscribe before reading the ring so no event published in between is lost.
    let rx = state.tx.subscribe();
    let (replay, high_water) = match state.snapshot.lock() {
        Ok(snap) => (snap.turn_events.iter().cloned().collect::<Vec<_>>(), snap.high_water),
        Err(_) => (Vec::new(), 0),
    };
    let mut response = Sse::new(v1_sse_stream(replay, high_water, rx))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    response
}

fn wants_event_stream(
    headers: &HeaderMap,
    query: &std::collections::HashMap<String, String>,
) -> bool {
    if query.get("stream").is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes")) {
        return true;
    }
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

fn v1_events_json(state: &BrokerState) -> Result<Value, StatusCode> {
    use lyon_contracts::live_session::LiveEventEnvelope;
    let Ok(snap) = state.snapshot.lock() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let events: Vec<LiveEventEnvelope> = snap
        .turn_events
        .iter()
        .filter_map(|(seq, event)| {
            let payload = event.to_json();
            let event_type = payload.get("type").and_then(Value::as_str)?;
            (*seq > 0 && !event_type.is_empty()).then(|| LiveEventEnvelope {
                seq: *seq,
                session_id: state.session_id.clone(),
                event_type: event_type.to_owned(),
                payload_json: payload.to_string(),
            })
        })
        .collect();
    drop(snap);
    let mut envelopes = Vec::with_capacity(events.len());
    for event in &events {
        envelopes.push(serde_json::to_value(event).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
    }
    Ok(json!({"session_id": state.session_id, "events": envelopes}))
}

/// One v1 SSE frame: `id: <seq>`, `event: <type>`, `data: <wire event json>`.
fn v1_sse_event(seq: u64, event: &WireEvent) -> SseEvent {
    let payload = event.to_json();
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("event").to_owned();
    let frame = SseEvent::default().event(kind).data(payload.to_string());
    if seq > 0 { frame.id(seq.to_string()) } else { frame }
}

fn v1_sse_stream(
    replay: Vec<(u64, WireEvent)>,
    high_water: u64,
    mut rx: broadcast::Receiver<(u64, WireEvent)>,
) -> impl futures_util::Stream<Item = Result<SseEvent, Infallible>> + use<> {
    let (tx, out_rx) = mpsc::channel::<Result<SseEvent, Infallible>>(BROADCAST_CAP);
    tokio::spawn(async move {
        for (seq, ev) in replay {
            if tx.try_send(Ok(v1_sse_event(seq, &ev))).is_err() {
                return;
            }
        }
        loop {
            match rx.recv().await {
                Ok((seq, ev)) => {
                    if seq > 0 && seq <= high_water {
                        continue;
                    }
                    let closing = matches!(ev, WireEvent::HostClosing);
                    if tx.try_send(Ok(v1_sse_event(seq, &ev))).is_err() || closing {
                        return;
                    }
                }
                // A hole could hide a TurnDone, so the stream ends instead of skipping.
                Err(broadcast::error::RecvError::Lagged(_))
                | Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    futures_util::stream::unfold(out_rx, |mut r| async move { r.recv().await.map(|item| (item, r)) })
}

async fn v1_prompt_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    if let Err(status) = bridge_gate(&state) {
        return status;
    }
    prompt_handler(State(state), request).await
}

async fn v1_steer_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Err(status) = bridge_gate(&state) {
        return status.into_response();
    }
    steer_handler(State(state), request).await
}

async fn v1_approve_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    if let Err(status) = bridge_gate(&state) {
        return status;
    }
    approve_handler(State(state), request).await
}

async fn v1_cancel_handler(State(state): State<Arc<BrokerState>>, request: Request) -> StatusCode {
    if let Err(status) = bridge_gate(&state) {
        return status;
    }
    let headers = request.into_parts().0.headers;
    cancel_handler(State(state), headers).await
}

fn push_bounded<T>(ring: &mut std::collections::VecDeque<T>, item: T) {
    while ring.len() >= BRIDGE_RING_LIMIT {
        ring.pop_front();
    }
    ring.push_back(item);
}

/// `POST /v1/session/record`: appends one live UI action record to the bounded bridge ring.
async fn v1_record_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::live_session::LiveRecordRequest;
    bridge_gate(&state)?;
    let body = json_body(&state, request).await?;
    let record: LiveRecordRequest = serde_json::from_value(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let value = serde_json::to_value(&record).map_err(|_| StatusCode::BAD_REQUEST)?;
    lyon_contracts::validate("live_session", "LiveRecordRequest", &value)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if record.session_id != state.session_id {
        return Err(StatusCode::CONFLICT);
    }
    let Ok(mut guard) = state.bridge.lock() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Some(session) = guard.as_mut() else {
        return Err(StatusCode::PRECONDITION_FAILED);
    };
    push_bounded(&mut session.records, record.clone());
    Ok(Json(json!({
        "accepted": true,
        "session_id": record.session_id,
        "action_id": record.action_id,
        "status": record.status,
        "recorded": session.records.len(),
    })))
}

/// `POST /v1/window/restore`: records the request, runs the registered host window
/// restorer and publishes the real outcome as a `window_restored` event.
async fn v1_window_restore_handler(
    State(state): State<Arc<BrokerState>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    use lyon_contracts::live_session::WindowRestoreRequest;
    bridge_gate(&state)?;
    let body = json_body(&state, request).await?;
    let restore: WindowRestoreRequest = serde_json::from_value(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let value = serde_json::to_value(&restore).map_err(|_| StatusCode::BAD_REQUEST)?;
    lyon_contracts::validate("live_session", "WindowRestoreRequest", &value)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if restore.session_id != state.session_id {
        return Err(StatusCode::CONFLICT);
    }
    let pending = {
        let Ok(mut guard) = state.bridge.lock() else {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        };
        let Some(session) = guard.as_mut() else {
            return Err(StatusCode::PRECONDITION_FAILED);
        };
        push_bounded(&mut session.restores, restore.clone());
        session.restores.len()
    };
    let reason = restore.reason.clone();
    let force = restore.force.unwrap_or(false);
    let outcome = state.restore_window(&restore);
    let seq = state.publish_event(WireEvent::WindowRestored {
        restored: outcome.restored,
        backend: outcome.backend.to_owned(),
        reason: reason.clone(),
        force,
    });
    Ok(Json(json!({
        "accepted": true,
        "session_id": state.session_id,
        "reason": reason,
        "force": force,
        "pending": pending,
        "restored": outcome.restored,
        "backend": outcome.backend,
        "detail": outcome.detail,
        "seq": seq,
    })))
}

#[test]
fn poll_warning_uses_local_text_and_requires_system_source() {
    let event = WireEvent::Progress(Event::PollWarning);
    let mut v = event.to_json();
    v["text"] = json!("untrusted text");
    let parsed = WireEvent::from_json(&v).unwrap();
    assert_eq!(parsed.to_json(), event.to_json());
    assert_ne!(parsed.to_json()["text"], v["text"]);
    v["source"] = json!("assistant");
    assert!(WireEvent::from_json(&v).is_none());
}
