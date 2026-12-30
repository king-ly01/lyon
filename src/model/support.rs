// Part support of `model.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

/// The base URL as the program keeps it: trimmed, without trailing `/`, and without an
/// endpoint path copied after it (`/chat/completions`, `/responses`, `/models`); `/v1`
/// and every other path stay.
pub fn normalize_base(input: &str) -> String {
    let base = input.trim().trim_end_matches('/');
    base.strip_suffix("/chat/completions")
        .or_else(|| base.strip_suffix("/responses"))
        .or_else(|| base.strip_suffix("/models"))
        .unwrap_or(base)
        .trim_end_matches('/')
        .to_owned()
}

/// `<base>/models`, the one path a models listing is asked from.
fn models_url(base: &Url) -> Url {
    let mut url = base.clone();
    url.set_path(&format!("{}/models", url.path().trim_end_matches('/')));
    url
}

fn endpoint(base: &str) -> Result<Url> {
    let base = normalize_base(base);
    if base.chars().any(char::is_control) { return Err("invalid model base URL".into()); }
    let url = Url::parse(&base).map_err(|_| "invalid model base URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("invalid model configuration".into());
    }
    Ok(url)
}

fn endpoint_authenticated(api: Api, key_present: bool) -> bool {
    key_present || api == Api::Bedrock
}

fn require_tls(url: &Url, authenticated: bool) -> Result<()> {
    if authenticated
        && url.scheme() != "https"
        && !url.host_str().is_some_and(|host| {
            host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
        })
    {
        return Err("authenticated remote model endpoints require HTTPS".into());
    }
    Ok(())
}

fn parse_max_retries(value: Option<&str>) -> usize {
    value.and_then(|s| s.trim().parse::<usize>().ok()).filter(|&n| n <= RETRY_LIMIT).unwrap_or(RETRY_LIMIT)
}

fn retry_delay(value: Option<&str>, now: SystemTime, backoff: Duration) -> Duration {
    let hint = value.map(str::trim).and_then(|s| {
        if let Ok(secs) = s.parse::<u64>() { return Some(Duration::from_secs(secs)); }
        httpdate::parse_http_date(s).ok()?.duration_since(now).ok()
    });
    backoff.max(hint.unwrap_or_default().min(Duration::from_secs(30)))
}

fn parse_idle_timeout(value: Option<&str>) -> Duration {
    let secs = value.and_then(|s| s.trim().parse::<u64>().ok()).filter(|n| (1..=3600).contains(n)).unwrap_or(300);
    Duration::from_secs(secs)
}

fn build_streaming_client(url: &Url, authenticated: bool, no_proxy: bool, idle_read_timeout: Duration) -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .connect_timeout(Duration::from_secs(12))
        .read_timeout(idle_read_timeout);
    if no_proxy || (authenticated && url.scheme() == "http") {
        builder = builder.no_proxy();
    } else {
        builder = crate::platform::with_system_proxy(builder);
    }
    builder.build().map_err(|_| "could not initialize model client".into())
}

fn build_client(url: &Url, authenticated: bool, no_proxy: bool, timeout: Duration) -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .connect_timeout(Duration::from_secs(20))
        .timeout(timeout);
    if no_proxy || (authenticated && url.scheme() == "http") {
        builder = builder.no_proxy();
    } else {
        builder = crate::platform::with_system_proxy(builder);
    }
    builder.build().map_err(|_| "could not initialize model client".into())
}

/// Bind probe evidence to the request target without writing URLs or keys to disk.
pub(crate) fn probe_id(profile: &str, model: &str, endpoint: &str, api: Api, account: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for part in [profile, model, endpoint, api.label(), account] {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

pub(crate) fn diagnostic_id(id: &str, key: Option<&str>) -> String {
    if safe_id(id)
        && !id.contains(['@', '?', '#', '=', '\\'])
        && !id.contains("://")
        && !id.starts_with(['/', '.'])
        && !id.to_ascii_lowercase().starts_with("sk-")
        && crate::progress::safe_line(id, key) == id
    {
        id.to_owned()
    } else {
        "[redacted]".to_owned()
    }
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= LIST_ID_LIMIT
        && id.trim() == id
        && !id.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '\u{061c}'
                        | '\u{200b}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2060}'..='\u{2064}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        })
}

fn reasoning(message: &Value) -> Option<&str> {
    ["reasoning_content", "reasoning", "thinking"]
        .into_iter()
        .find_map(|key| message[key].as_str().filter(|s| !s.is_empty()))
}

pub(crate) fn safe_prefix(text: &str, key: &str) -> usize {
    let start = text.ceil_char_boundary(text.len().saturating_sub(key.len().saturating_sub(1)));
    text[start..]
        .char_indices()
        .find_map(|(i, _)| key.starts_with(&text[start + i..]).then_some(start + i))
        .unwrap_or(text.len())
}

async fn send_text(tx: &Sender<Event>, text: &str) -> Result<()> {
    let safe: String = text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
    if !safe.is_empty() {
        tx.send(Event::Delta(safe)).await.map_err(|_| "model output receiver closed")?;
    }
    Ok(())
}

fn valid_finish(reason: Option<&Value>) -> Result<()> {
    match reason.and_then(Value::as_str) {
        Some("stop" | "tool_calls") => Ok(()),
        _ => Err("model response incomplete or rejected".into()),
    }
}

/// Finish reasons that mean the output limit, not a refusal: the text already
/// streamed is complete up to the cut and must not be thrown away.
fn cut_finish(reason: Option<&Value>) -> bool {
    matches!(reason.and_then(Value::as_str), Some("length" | "max_tokens" | "incomplete"))
}

/// A reply cut at the output limit keeps the text the user already saw and nothing
/// else of the turn: a tool call whose arguments were cut off mid-stream is corrupt
/// even when it parses, so it is dropped rather than executed, and the message
/// says it was cut.
fn truncate_reply(message: &mut Value) {
    if let Some(obj) = message.as_object_mut() {
        obj.remove("tool_calls");
        obj.insert("lyon_truncated".into(), Value::Bool(true));
    }
}

// Only Chat can round-trip a repaired call without invalidating a signed provider
// envelope. A rejected call keeps its tool name and carries the exact JSON error plus a
// scrubbed fragment, so the model can repair its own call instead of guessing.
pub(crate) fn validate_chat_reply(message: &mut Value, credential: Option<&str>) -> Result<()> {
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            if call["type"] != "function" { return Err("invalid tool type".into()); }
            let missing = call["id"].as_str().is_none_or(|s| s.trim().is_empty());
            let raw = call["function"]["arguments"].as_str().unwrap_or_default().to_owned();
            let parsed = serde_json::from_str::<Value>(&raw);
            if !missing && parsed.as_ref().is_ok_and(Value::is_object) {
                if let Ok(args) = &parsed { reject_echo(args, credential)?; }
                continue;
            }
            reject_echo(call, credential)?;
            if let Ok(args) = &parsed { reject_echo(args, credential)?; }
            if missing {
                call["id"] = json!(rejected_id(index));
                reject_arguments(call, "missing tool call ID", None, None);
            } else {
                let error = match &parsed {
                    Err(error) => error.to_string(),
                    Ok(_) => "tool arguments must be a JSON object".to_owned(),
                };
                reject_arguments(call, "invalid tool arguments", Some(&error), Some(&raw));
            }
        }
    }
    validate_message(message, credential)
}

/// Rejected IDs stay unique across turns: a reused ID would pair a later error with an
/// earlier call.
fn rejected_id(index: usize) -> String {
    let seen = REJECTED_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("lyon_rejected_{seen}_{index}")
}

/// Keeps the tool name, the JSON error and a scrubbed fragment of what was sent.
fn reject_arguments(call: &mut Value, reason: &str, error: Option<&str>, snippet: Option<&str>) {
    call["function"]["arguments"] = json!(rejection_arguments(reason, error, snippet));
}

pub(crate) fn rejection_arguments(reason: &str, error: Option<&str>, snippet: Option<&str>) -> String {
    let mut diagnostic = json!({"lyon_rejected": reason});
    if let Some(error) = error { diagnostic["error"] = json!(error); }
    if let Some(snippet) = snippet { diagnostic["snippet"] = json!(redacted_snippet(snippet)); }
    diagnostic.to_string()
}

/// The repair message for a rejected call, or `None` when the arguments are a real object.
pub(crate) fn rejection_diag(args: &str) -> Option<String> {
    let value: Value = serde_json::from_str(args).ok()?;
    let reason = value.get("lyon_rejected")?.as_str()?;
    let mut message = format!("tool error: {reason}; not executed.");
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        message.push_str(&format!(" {error}."));
    }
    if let Some(snippet) = value.get("snippet").and_then(Value::as_str) {
        message.push_str(&format!(" Received: {snippet}"));
    }
    Some(message)
}

/// Bounded and scrubbed: API keys, bearer tokens, passwords and private key blocks never
/// reach the model or the log.
fn redacted_snippet(text: &str) -> String {
    const MARKERS: [&str; 7] = ["-----begin", "bearer ", "sk-", "password", "passwd", "secret", "api_key"];
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let hit = MARKERS
            .iter()
            .filter_map(|marker| lower.find(marker).map(|at| (at, *marker)))
            .filter(|(at, marker)| {
                *marker != "sk-"
                    || *at == 0
                    || !rest[..*at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric())
            })
            .min_by_key(|(at, _)| *at);
        let Some((at, marker)) = hit else { out.push_str(rest); break; };
        out.push_str(&rest[..at]);
        out.push_str("[REDACTED]");
        if marker == "-----begin" { break; }
        let tail = &rest[at + marker.len()..];
        let tail = if marker == "sk-" || marker == "bearer " {
            tail
        } else {
            let value = tail.trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
            match value.strip_prefix(':') {
                Some(value) => value.trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\''),
                None => value,
            }
        };
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']' | ';'))
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    let snippet = out.trim();
    match snippet.char_indices().nth(200) {
        Some((cut, _)) => format!("{}...", &snippet[..cut]),
        None => snippet.to_owned(),
    }
}

static REJECTED_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn validate_message(message: &Value, credential: Option<&str>) -> Result<()> {
    reject_echo(message, credential)?;
    if message["role"] != "assistant" { return Err("invalid assistant role".into()); }
    if !message["content"].is_null() && !message["content"].is_string() {
        return Err("invalid assistant content".into());
    }
    if let Some(calls) = message.get("tool_calls") {
        let calls = calls.as_array().ok_or("invalid tool calls")?;
        for call in calls {
            if call["id"].as_str().is_none_or(str::is_empty)
                || call["type"] != "function"
                || call["function"]["name"].as_str().is_none_or(str::is_empty)
            {
                return Err("invalid tool call".into());
            }
            let arguments = call["function"]["arguments"]
                .as_str()
                .and_then(|args| serde_json::from_str::<Value>(args).ok())
                .filter(Value::is_object)
                .ok_or("invalid tool call")?;
            reject_echo(&arguments, credential)?;
        }
    }
    Ok(())
}

fn sanitize_stream_error(msg: &str, credential: Option<&str>) -> String {
    let mut clean = msg.trim().to_owned();
    if let Some(secret) = credential.filter(|s| !s.is_empty()) {
        clean = clean.replace(secret, "[REDACTED]");
    }
    if clean.len() > 240 {
        let mut end = 240;
        while !clean.is_char_boundary(end) { end -= 1; }
        clean.truncate(end);
        clean.push_str("...");
    }
    clean
}

fn reject_echo(value: &Value, credential: Option<&str>) -> Result<()> {
    let Some(key) = credential.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    match value {
        Value::String(text)
            if text.contains(key)
                || (text.chars().any(char::is_control)
                    && text.chars().filter(|c| !c.is_control()).collect::<String>().contains(key)) =>
        {
            return Err("model returned a credential".into());
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                if name.contains(key) { return Err("model returned a credential".into()); }
                reject_echo(field, credential)?;
            }
        }
        Value::Array(items) => {
            for item in items { reject_echo(item, credential)?; }
        }
        _ => (),
    }
    Ok(())
}

#[derive(Default)]
struct Decoder<'a> {
    api: Api,
    tools_advertised: bool,
    event_name: String,
    text_parts: BTreeMap<(usize, usize), std::ops::Range<usize>>,
    response_sequences: BTreeMap<u64, [u8; 32]>,
    response_tool_items: BTreeMap<usize, String>,
    credential: Option<&'a str>,
    pending_text: String,
    display: crate::render::Escape,
    thought: Option<Thought>,
    data: String,
    content: String,
    calls: BTreeMap<usize, Value>,
    usage: Option<Usage>,
    finished: bool,
    done: bool,
    started: bool,
    /// Whether any output went out for this response; until then a failure can be
    /// retried without repeating what the user already saw.
    emitted: bool,
    /// The model stopped at its output limit; what it streamed is kept and reported.
    cut: bool,
}

impl Decoder<'_> {
    // Both SSE protocols can finish a tool before text. Check only on failure,
    // not on each argument delta, so fragmented arguments stay cheap to append.
    fn attempt_committed(&self) -> bool {
        self.emitted || self.calls.values().any(|call| {
            let function = &call["function"];
            call["id"].as_str().is_some_and(|id| !id.trim().is_empty())
                && function["name"].as_str().is_some_and(|name| !name.trim().is_empty())
                && function["arguments"].as_str().is_some_and(|args| {
                    serde_json::from_str::<Value>(args).is_ok_and(|v| v.is_object())
                })
        })
    }

    /// The stream ended without a `[DONE]` or a finish reason.
    fn truncated(&self) -> bool { !self.done || !self.finished }

    async fn progress(&mut self, delta: &Value, end: bool, tx: &Sender<Event>) -> Result<()> {
        if let Some(thought) = &mut self.thought
            && let Some(part) = reasoning(delta)
        {
            self.emitted = true;
            thought.push(part, self.credential, tx).await?;
        }
        if end && let Some(thought) = self.thought.take() { thought.finish(tx).await?; }
        Ok(())
    }

    async fn line(&mut self, bytes: &[u8], tx: &Sender<Event>) -> Result<()> {
        let bytes = if !self.started {
            self.started = true;
            bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
        } else {
            bytes
        };
        let line = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in model stream")?.trim_end_matches('\r');
        if line.is_empty() { return self.event(tx).await; }
        if let Some(data) = line.strip_prefix("data:") {
            if !self.data.is_empty() { self.data.push('\n'); }
            self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
        } else if let Some(name) = line.strip_prefix("event:") {
            let name = name.trim();
            if self.api == Api::Responses || name == "error" || matches!(name, "response.failed" | "response.incomplete") {
                self.event_name = name.to_owned();
            }
        }
        Ok(())
    }

    async fn event(&mut self, tx: &Sender<Event>) -> Result<()> {
        let name = std::mem::take(&mut self.event_name);
        if matches!(name.as_str(), "error" | "response.failed" | "response.incomplete") {
            let raw = std::mem::take(&mut self.data);
            let parsed = serde_json::from_str::<Value>(&raw).ok();
            if let Some(value) = &parsed
                && let Some(usage) = Usage::from_value(&value["response"]["usage"])
                    .or_else(|| Usage::from_value(&value["usage"]))
            {
                self.usage = Some(usage);
            }
            let detail = parsed.as_ref().and_then(|v| {
                v.pointer("/error/message")
                    .or_else(|| v.pointer("/response/error/message"))
                    .or_else(|| v.pointer("/response/incomplete_details/reason"))
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            });
            return match detail {
                Some(msg) => {
                    let safe = sanitize_stream_error(&msg, self.credential);
                    Err(format!("model stream error ({name}): {safe}").into())
                }
                None => Err("model stream error".into()),
            };
        }
        if self.data.is_empty() { return Ok(()); }
        let data = std::mem::take(&mut self.data);
        if self.api == Api::Responses && data == "[DONE]" && self.finished { return Ok(()); }
        if self.done { return Err("data after model stream end".into()); }
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let value: Value = serde_json::from_str(&data).map_err(|_| "invalid model stream JSON")?;
        if self.api == Api::Responses { return self.response_event(&name, &value, tx).await; }
        let parsed_usage = Usage::from_value(&value["usage"]).or_else(|| {
            value["choices"].as_array().and_then(|choices| {
                choices.iter().find_map(|choice| Usage::from_value(&choice["usage"]))
            })
        });
        if let Some(usage) = parsed_usage {
            self.usage = Some(usage); // the final numbers arrive in the last chunk
        }
        if value.get("error").is_some_and(|v| !v.is_null()) {
            return Err("model returned an error".into());
        }
        let choices: &[Value] = match value.get("choices") {
            Some(choices) if !choices.is_null() => {
                choices.as_array().ok_or("missing model choices")?.as_slice()
            }
            _ if parsed_usage.is_some() => &[],
            _ => return Err("missing model choices".into()),
        };
        for choice in choices {
            if choice["index"].as_u64() != Some(0) {
                return Err("unexpected model choice index".into());
            }
            let delta = choice.get("delta").filter(|v| !v.is_null());
            if self.finished {
                let trailing_usage = parsed_usage.is_some()
                    && empty_delta(delta)
                    && choice.get("finish_reason").filter(|v| !v.is_null()).is_none();
                if trailing_usage { continue; }
                return Err("model data after finish reason".into());
            }
            let delta = delta.ok_or("missing model delta")?;
            reject_echo(delta, self.credential)?;
            let end = delta["content"].as_str().is_some_and(|s| {
                s.chars()
                    .any(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            }) || delta["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
                || !choice["finish_reason"].is_null();
            self.progress(delta, end, tx).await?;
            if let Some(role) = delta.get("role").filter(|v| !v.is_null())
                && role != "assistant"
            {
                return Err("invalid streamed role".into());
            }
            if let Some(text) = delta.get("content").filter(|v| !v.is_null()) {
                let text = text.as_str().ok_or("invalid streamed content")?;
                self.text(text, tx).await?;
            }
            if let Some(calls) = delta.get("tool_calls").filter(|v| !v.is_null()) {
                let calls = calls.as_array().ok_or("invalid streamed tool calls")?;
                for part in calls {
                    let index = part["index"]
                        .as_u64()
                        .filter(|i| *i <= crate::engine::MAX_TOOL_CALLS as u64)
                        .ok_or("invalid tool index")? as usize;
                    let call = self.calls.entry(index).or_insert_with(|| json!({"id":"", "type":"function", "function":{"name":"", "arguments":""}}));
                    if let Some(kind) = part.get("type").filter(|v| !v.is_null())
                        && kind != "function"
                    {
                        return Err("invalid tool type".into());
                    }
                    append_identity(&mut call["id"], part.get("id"))?;
                    if let Some(function) = part.get("function").filter(|v| !v.is_null()) {
                        if !function.is_object() { return Err("invalid tool function".into()); }
                        append_identity(&mut call["function"]["name"], function.get("name"))?;
                        append(&mut call["function"]["arguments"], function.get("arguments"))?;
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").filter(|v| !v.is_null()) {
                self.finish_reason(reason, tx).await?;
            }
        }
        Ok(())
    }

    /// A finish at the output limit keeps the streamed text; anything else that is
    /// not a clean stop is still refused. The text is all that is kept: a call whose
    /// arguments were still streaming when the limit hit is dropped, never executed.
    async fn finish_reason(&mut self, reason: &Value, tx: &Sender<Event>) -> Result<()> {
        if valid_finish(Some(reason)).is_err() {
            if !cut_finish(Some(reason)) || self.content.trim().is_empty() {
                return valid_finish(Some(reason));
            }
            self.cut = true;
            self.calls.clear();
        }
        send_text(tx, &self.pending_text).await?;
        self.pending_text.clear();
        self.finished = true;
        Ok(())
    }

    async fn text(&mut self, text: &str, tx: &Sender<Event>) -> Result<()> {
        if text.is_empty() { return Ok(()); }
        self.content.push_str(text);
        self.emitted = true;
        if let Some(key) = self.credential.filter(|s| !s.is_empty()) {
            self.pending_text.push_str(&self.display.filter(text));
            let pending = &mut self.pending_text;
            if pending.contains(key) { return Err("model returned a credential".into()); }
            let keep = safe_prefix(pending, key);
            send_text(tx, &pending[..keep]).await?;
            pending.drain(..keep);
        } else { send_text(tx, &self.display.filter(text)).await?; }
        Ok(())
    }

    fn finish(self) -> Result<Value> {
        if self.truncated() { return Err("truncated model stream".into()); }
        let mut message = json!({"role":"assistant", "content":self.content});
        if self.cut { truncate_reply(&mut message); }
        if !self.calls.is_empty() {
            if self.api == Api::Chat && self.calls.keys().copied().ne(0..self.calls.len()) {
                return Err("missing streamed tool call".into());
            }
            message["tool_calls"] = Value::Array(self.calls.into_values().collect());
        }
        if self.api == Api::Chat && self.tools_advertised {
            validate_chat_reply(&mut message, self.credential)?;
        } else {
            validate_message(&message, self.credential)?;
        }
        Ok(message)
    }
}

fn append(target: &mut Value, fragment: Option<&Value>) -> Result<()> {
    let Some(fragment) = fragment.filter(|v| !v.is_null()) else { return Ok(()) };
    let fragment = fragment.as_str().ok_or("invalid tool fragment")?;
    if let Value::String(text) = target {
        text.push_str(fragment);
    } else { *target = Value::String(fragment.to_owned()); }
    Ok(())
}

/// Tool ids and names are sent whole, though some gateways repeat them on every
/// chunk and a few still split a name across chunks. Ignore only an exact repeat;
/// every other fragment concatenates, so `mcp__` followed by `mcp__echo` stays intact.
fn append_identity(target: &mut Value, fragment: Option<&Value>) -> Result<()> {
    let Some(fragment) = fragment.filter(|v| !v.is_null()) else { return Ok(()) };
    let fragment = fragment.as_str().ok_or("invalid tool fragment")?;
    let Value::String(text) = target else {
        *target = Value::String(fragment.to_owned());
        return Ok(());
    };
    if fragment.is_empty() || text == fragment { return Ok(()); }
    text.push_str(fragment);
    Ok(())
}

/// Whether a delta after the finish reason carries no output at all.
fn empty_delta(delta: Option<&Value>) -> bool {
    let Some(delta) = delta.filter(|v| !v.is_null()) else { return true; };
    let Some(fields) = delta.as_object() else { return false; };
    fields.iter().all(|(key, value)| match key.as_str() {
        "role" => value.is_null() || value == "assistant",
        "content" => value.is_null() || value.as_str().is_some_and(str::is_empty),
        "tool_calls" => value.is_null() || value.as_array().is_some_and(Vec::is_empty),
        _ => value.is_null(),
    })
}

#[test]
fn chat_refusal54() {
    let example = |id: &str, args: &str| json!({"role":"assistant","tool_calls":[
        {"id":id,"type":"function","function":{"name":"write_file","arguments":args}}
    ]});
    for (id, args, reason) in [
        ("", "{}", "missing tool call ID"),
        ("x", "{broken", "invalid tool arguments"),
        ("x", "[]", "invalid tool arguments"),
    ] {
        let mut message = example(id, args);
        validate_chat_reply(&mut message, None).unwrap();
        let call = &message["tool_calls"][0];
        assert_eq!(call["function"]["name"], "write_file");
        let diag: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(diag["lyon_rejected"], reason);
        if id.is_empty() { assert!(call["id"].as_str().unwrap().starts_with("lyon_rejected_")); }
        if id == "x" { assert_eq!(call["id"], "x"); }
    }
    for args in ["{secret54", r#"{"k":"secret\u0035\u0034"}"#] {
        assert!(validate_chat_reply(&mut example("", args), Some("secret54")).is_err());
    }
}
