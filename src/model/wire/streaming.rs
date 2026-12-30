// Part streaming of `wire.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

/// Bounded SSE splitter: CR, LF and CRLF line ends (a split CR waits for the next
/// chunk), one leading BOM, comments, `event:` and several `data:` lines joined by LF
/// per blank-delimited event, and the final buffered event at EOF.
#[derive(Default)]
pub(super) struct Sse {
    lines: StreamLines,
    event: Option<String>,
    data: Vec<String>,
    size: usize,
}

impl Sse {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<(Option<String>, String)>> {
        let mut out = Vec::new();
        let mut lines = std::mem::take(&mut self.lines);
        let result = lines.feed(chunk, "model stream event too large", |line| {
            if let Some(event) = self.line(&line)? { out.push(event); }
            Ok(())
        });
        self.lines = lines;
        result?;
        Ok(out)
    }

    pub(super) fn finish(&mut self) -> Result<Option<(Option<String>, String)>> {
        if let Some(line) = self.lines.finish() { self.line(&line)?; }
        self.take_event()
    }

    fn line(&mut self, bytes: &[u8]) -> Result<Option<(Option<String>, String)>> {
        let text = stream_text(bytes)?;
        if text.is_empty() { return self.take_event(); }
        if text.starts_with(':') { return Ok(None); }
        let (field, value) = text.split_once(':').unwrap_or((text, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "data" => {
                self.size = self.size.saturating_add(value.len());
                if self.size > EVENT_LIMIT { return Err("model stream event too large".into()); }
                self.data.push(value.to_owned());
            }
            "event" => self.event = Some(value.to_owned()),
            _ => (),
        }
        Ok(None)
    }

    fn take_event(&mut self) -> Result<Option<(Option<String>, String)>> {
        self.size = 0;
        if self.data.is_empty() {
            self.event = None;
            return Ok(None);
        }
        let data = std::mem::take(&mut self.data).join("\n");
        Ok(Some((self.event.take(), data)))
    }
}

/// Newline-delimited JSON splitter: blank lines skipped, CRLF allowed, and the final
/// unterminated line returned at EOF.
#[derive(Default)]
pub(super) struct Ndjson(StreamLines);

impl Ndjson {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        self.0.feed(chunk, "model stream record too large", |line| {
            if !line.is_empty() { out.push(line); }
            Ok(())
        })?;
        Ok(out)
    }

    pub(super) fn finish(&mut self) -> Option<Vec<u8>> { self.0.finish() }
}

const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

#[derive(Default)]
struct StreamLines {
    line: Vec<u8>,
    /// Leading BOM bytes matched so far; 3 once the stream start is settled.
    bom: u8,
    pending_cr: bool,
}

impl StreamLines {
    fn feed(&mut self, chunk: &[u8], overflow: &'static str, mut emit: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
        let mut rest = chunk;
        while self.bom < 3 && !rest.is_empty() {
            if rest[0] == BOM[usize::from(self.bom)] {
                self.bom += 1;
                rest = &rest[1..];
            } else {
                self.line.extend_from_slice(&BOM[..usize::from(self.bom)]);
                self.bom = 3;
            }
        }
        if self.pending_cr && !rest.is_empty() {
            self.pending_cr = false;
            if let Some(after) = rest.strip_prefix(b"\n") { rest = after; }
        }
        while let Some(at) = rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            let (piece, tail) = rest.split_at(at);
            self.line.extend_from_slice(piece);
            let line = std::mem::take(&mut self.line);
            emit(line)?;
            rest = &tail[1..];
            if tail[0] == b'\r' {
                if let Some(after) = rest.strip_prefix(b"\n") {
                    rest = after;
                } else if rest.is_empty() { self.pending_cr = true; }
            }
        }
        self.line.extend_from_slice(rest);
        if self.line.len() > EVENT_LIMIT { return Err(overflow.into()); }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> Option<Vec<u8>> {
        if self.bom < 3 {
            self.line.extend_from_slice(&BOM[..usize::from(self.bom)]);
            self.bom = 3;
        }
        if self.line.is_empty() { return None; }
        Some(std::mem::take(&mut self.line))
    }
}

/// Partial usage reports replace only the counters they actually carry.
pub(super) struct Counters<const N: usize>([u64; N]);

impl<const N: usize> Default for Counters<N> { fn default() -> Self { Self([0; N]) } }

impl<const N: usize> Counters<N> {
    pub(super) fn merge(&mut self, usage: &Value, fields: [&str; N]) {
        for (slot, field) in self.0.iter_mut().zip(fields) {
            if let Some(n) = usage.get(field).and_then(Value::as_u64) { *slot = n; }
        }
    }

    pub(super) fn values(&self) -> [u64; N] { self.0 }
}

pub(super) fn block_index(value: &Value, limit: usize) -> Result<usize> {
    value.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|n| *n < limit)
        .ok_or_else(|| "invalid model stream index".into())
}

pub(super) fn require_started(started: bool) -> Result<()> {
    if !started { return Err("model stream data before message start".into()); }
    Ok(())
}

/// What an adapter may send while decoding: public text (held back far enough that
/// no secret can be completed by a later delta) and thinking progress, each once.
pub(super) struct Out<'a> {
    pub secrets: &'a Secrets,
    thought: Option<Thought>,
    display: crate::render::Escape,
    thought_pending: String,
    pending: String,
    pub content: String,
    pub emitted: bool,
}

impl<'a> Out<'a> {
    pub(super) fn new(secrets: &'a Secrets, visible: Option<bool>, requested: Instant) -> Self {
        Self {
            secrets,
            thought: visible.map(|visible| Thought::new(visible, requested)),
            display: Default::default(),
            thought_pending: String::new(),
            pending: String::new(),
            content: String::new(),
            emitted: false,
        }
    }

    /// Public text: kept whole on the message, released to the UI minus the tail
    /// that could be the start of a secret. The first public text ends thinking.
    pub(super) async fn text(&mut self, text: &str, tx: &Sender<Event>) -> Result<()> {
        if text.is_empty() { return Ok(()); }
        self.end_thought(tx).await?;
        self.content.push_str(text);
        self.emitted = true;
        self.pending.push_str(&self.display.filter(text));
        if self.secrets.reflected(&self.pending) { return Err("model returned a credential".into()); }
        let keep = self.secrets.safe_prefix(&self.pending);
        let (head, tail) = self.pending.split_at(keep);
        super::send_text(tx, head).await?;
        let tail = tail.to_owned();
        self.pending = tail;
        Ok(())
    }

    /// Thinking progress: display only, held to the literal check and to the same
    /// tail hold-back as public text, so no secret completes across two parts.
    pub(super) async fn thinking(&mut self, part: &str, tx: &Sender<Event>) -> Result<()> {
        if part.is_empty() { return Ok(()); }
        // Hidden thinking is still checked: a credential in it fails the reply.
        self.thought_pending.push_str(part);
        if self.secrets.reflected(&self.thought_pending) {
            return Err("model returned a credential".into());
        }
        let keep = self.secrets.safe_prefix(&self.thought_pending);
        let (head, tail) = self.thought_pending.split_at(keep);
        let head = head.to_owned();
        self.thought_pending = tail.to_owned();
        if let Some(thought) = &mut self.thought {
            self.emitted = true;
            let key = self.secrets.items.first().map(String::as_str);
            thought.push(&head, key, tx).await?;
        }
        Ok(())
    }

    /// Ends the thinking phase at the first public text or call; the held tail
    /// goes out only when the whole thought is known to carry no secret.
    pub(super) async fn end_thought(&mut self, tx: &Sender<Event>) -> Result<()> {
        if let Some(mut thought) = self.thought.take() {
            let tail = std::mem::take(&mut self.thought_pending);
            if self.secrets.reflected(&tail) { return Err("model returned a credential".into()); }
            let key = self.secrets.items.first().map(String::as_str);
            thought.push(&tail, key, tx).await?;
            thought.finish(tx).await?;
        }
        Ok(())
    }

    /// Releases the held tail once the stream is known to be complete.
    /// Messages and Converse share stop reasons and assistant history shape.
    pub(super) async fn finish_blocks(
        &mut self, tx: &Sender<Event>, stop: Option<&str>, (text, calls, parts): (String, Vec<Value>, Vec<Value>), usage: Usage,
    ) -> Result<Reply> {
        let cut = stop == Some("max_tokens") && !text.trim().is_empty();
        // A call still being streamed when the limit hit has cut arguments: dropped
        // with the rest of the unfinished turn, the text is what stays.
        let calls = if cut { Vec::new() } else { calls };
        match (stop, calls.is_empty()) {
            (Some("end_turn" | "stop_sequence"), true) | (Some("tool_use"), false) => (),
            _ if cut => (),
            _ => return Err("model response incomplete or rejected".into()),
        }
        if text.is_empty() && calls.is_empty() { return Err("empty model response".into()); }
        self.end_thought(tx).await?;
        self.flush(tx).await?;
        let mut message = json!({"role":"assistant", "content":text});
        if cut { message["lyon_truncated"] = Value::Bool(true); }
        if !calls.is_empty() { message["tool_calls"] = Value::Array(calls); }
        self.secrets.reject(&message)?;
        self.emitted = true;
        Ok(Reply { message, usage, parts })
    }

    pub(super) async fn flush(&mut self, tx: &Sender<Event>) -> Result<()> {
        if self.secrets.reflected(&self.content) { return Err("model returned a credential".into()); }
        let pending = std::mem::take(&mut self.pending);
        super::send_text(tx, &pending).await
    }
}

/// What a native decode produced: the OpenAI-shaped assistant message, the usage
/// the provider reported and the replay parts in provider order.
#[derive(Debug)]
pub(super) struct Reply {
    pub message: Value,
    pub usage: Usage,
    pub parts: Vec<Value>,
}

/// Reads a native stream to the end through the one retry loop's limits: 32 MiB of
/// decoded body, bounded events, a failure before any output reported as
/// [`FirstDelta`] so the caller may try again. An adapter that has seen its terminal
/// event returns the reply; the others read to a clean EOF.
pub(super) async fn read_native(
    response: Response,
    route: &Route,
    secrets: &Secrets,
    ids: super::history::Ids,
    progress: Option<bool>,
    requested: Instant,
    tx: &Sender<Event>,
) -> Result<Reply> {
    let media = media_type(&response);
    let mut state = Native::new(route.api, secrets, ids, progress, requested);
    // Anthropic and Gemini fall back to one JSON document only when they say so;
    // Ollama servers answer NDJSON under several types or none at all; Bedrock's
    // event stream has no fallback.
    let whole_json = !matches!(route.api, Api::Ollama | Api::Bedrock) && media == JSON;
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    let mut sse = Sse::default();
    let mut ndjson = Ndjson::default();
    let mut events = super::eventstream::EventStream::default();
    let mut total = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return interrupted(state.emitted(), state.usage(), error.is_timeout()),
        };
        total = total.checked_add(chunk.len()).ok_or("model response too large")?;
        if total > LIMIT { return Err("model response too large".into()); }
        if whole_json {
            body.extend_from_slice(&chunk);
            continue;
        }
        match route.framing {
            Framing::Sse => {
                let parsed = sse.push(&chunk).map_err(|e| precommit(state.emitted(), state.usage(), e))?;
                for (name, data) in parsed {
                    match state.event(name.as_deref(), &data, tx).await {
                        Ok(Some(reply)) => return Ok(reply),
                        Ok(None) => (),
                        Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
                    }
                }
            }
            Framing::Ndjson => {
                let lines = ndjson.push(&chunk).map_err(|e| precommit(state.emitted(), state.usage(), e))?;
                for line in lines {
                    match state.record(&line, tx).await {
                        Ok(Some(reply)) => return Ok(reply),
                        Ok(None) => (),
                        Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
                    }
                }
            }
            Framing::EventStream => {
                for frame in events.push(&chunk).map_err(|e| precommit(state.emitted(), state.usage(), e))? {
                    match state.frame(frame, tx).await {
                        Ok(reply) => {
                            if let Some(reply) = reply { return Ok(reply); }
                        }
                        // A retryable exception before any output is a first-delta
                        // fault, so the retry loop may try the same route again;
                        // output from an earlier frame in this chunk forbids that.
                        Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
                    }
                }
            }
        }
    }
    if whole_json {
        if body.is_empty() { return Err(truncated_before_output(Usage::default()).into()); }
        let value: Value = serde_json::from_slice(&body).map_err(|_| "invalid model JSON response")?;
        return state.whole(&value, tx).await;
    }
    match route.framing {
        Framing::Sse => match sse.finish() {
            Ok(Some((name, data))) => match state.event(name.as_deref(), &data, tx).await {
                Ok(Some(reply)) => return Ok(reply),
                Ok(None) => (),
                Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
            },
            Ok(None) => (),
            Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
        },
        Framing::Ndjson => {
            if let Some(line) = ndjson.finish() {
                match state.record(&line, tx).await {
                    Ok(Some(reply)) => return Ok(reply),
                    Ok(None) => (),
                    Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
                }
            }
        }
        Framing::EventStream => { events.finish().map_err(|e| precommit(state.emitted(), state.usage(), e))?; }
    }
    let emitted = state.emitted();
    let usage = state.usage();
    state.finish(tx).await.map_err(|error| precommit(emitted, usage, error))
}

fn truncated_before_output(usage: Usage) -> FirstDelta {
    FirstDelta { text: "truncated model stream".to_owned(), timeout: false, usage }
}

/// A native SSE event or NDJSON record that did not parse; `truncated` records
/// whether the JSON value itself ended mid-value at clean EOF.
#[derive(Debug)]
struct InvalidStreamJson {
    truncated: bool,
}

impl fmt::Display for InvalidStreamJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid model stream JSON")
    }
}

impl std::error::Error for InvalidStreamJson {}

fn parse_stream_json(text: &str) -> Result<Value> {
    serde_json::from_str(text)
        .map_err(|error| InvalidStreamJson { truncated: error.is_eof() }.into())
}

/// A native SSE line or NDJSON record that was not UTF-8; `truncated` records
/// whether a valid prefix ended in an incomplete codepoint at clean EOF.
#[derive(Debug)]
struct InvalidStreamUtf8 {
    truncated: bool,
}

impl fmt::Display for InvalidStreamUtf8 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid UTF-8 in model stream")
    }
}

impl std::error::Error for InvalidStreamUtf8 {}

fn stream_text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes)
        .map_err(|error| InvalidStreamUtf8 { truncated: error.error_len().is_none() }.into())
}

/// A retryable in-stream exception or a truncated stream that arrived before any
/// output is worth another attempt, so it becomes a [`FirstDelta`]; after output,
/// and for every malformed framing fault, the error stays final.
fn precommit(emitted: bool, usage: Usage, error: Failure) -> Failure {
    if emitted { return final_error(usage, error); }
    if let Some(fault) = error.downcast_ref::<super::eventstream::Fault>() {
        if fault.retryable || fault.text == "truncated model stream" {
            return FirstDelta { text: fault.text.clone(), timeout: false, usage }.into();
        }
        return final_error(usage, error);
    }
    let truncated = error.downcast_ref::<InvalidStreamJson>().is_some_and(|error| error.truncated)
        || error.downcast_ref::<InvalidStreamUtf8>().is_some_and(|error| error.truncated)
        || error.to_string() == "truncated model stream";
    if truncated {
        truncated_before_output(usage).into()
    } else {
        final_error(usage, error)
    }
}

/// A fault that cannot be retried - before output, such as an error event after a
/// `message_start` that already reported usage, as well as after it - stays final and
/// carries the usage the provider already reported so those tokens are settled, not
/// refunded. Only local faults (a closed receiver, the final failure marker) are left
/// unwrapped.
fn final_error(usage: Usage, error: Failure) -> Failure {
    if error.downcast_ref::<super::StreamFailure>().is_some()
        || error.downcast_ref::<super::FinalFailure>().is_some()
        || error.to_string() == "model output receiver closed"
    {
        return error;
    }
    super::StreamFailure { text: error.to_string(), usage, remote: true }.into()
}

fn interrupted(emitted: bool, usage: Usage, timeout: bool) -> crate::Result<Reply> {
    if emitted {
        return Err(super::StreamFailure {
            text: "model response interrupted".to_owned(),
            usage,
            remote: true,
        }
        .into());
    }
    // Never formatted: the transport error can include the request URL.
    Err(FirstDelta {
        text: if timeout { super::STREAM_TIMEOUT.to_owned() } else { "model response interrupted".to_owned() },
        timeout,
        usage,
    }
    .into())
}

/// One native decoder per protocol; an exhaustive match, no trait objects. `Some`
/// from an event means the terminal event arrived and the reply is complete.
enum Native<'a> {
    Anthropic(super::anthropic::State<'a>),
    Gemini(super::gemini::State<'a>),
    Ollama(super::ollama::State<'a>),
    Bedrock(super::bedrock::State<'a>),
}

impl<'a> Native<'a> {
    fn new(api: Api, secrets: &'a Secrets, ids: super::history::Ids, progress: Option<bool>, requested: Instant) -> Self {
        match api {
            Api::Anthropic => {
                Self::Anthropic(super::anthropic::State::new(secrets, progress, requested))
            }
            Api::Gemini => {
                Self::Gemini(super::gemini::State::new(secrets, ids, progress, requested))
            }
            Api::Ollama => {
                Self::Ollama(super::ollama::State::new(secrets, ids, progress, requested))
            }
            Api::Bedrock => { Self::Bedrock(super::bedrock::State::new(secrets, progress, requested)) }
            // The OpenAI codecs never reach this reader.
            Api::Chat | Api::Responses | Api::Azure | Api::AzureResponses => {
                unreachable!("native reader on an OpenAI codec")
            }
        }
    }

    fn emitted(&self) -> bool {
        match self {
            Self::Anthropic(state) => state.out.emitted,
            Self::Gemini(state) => state.out.emitted,
            Self::Ollama(state) => state.out.emitted,
            Self::Bedrock(state) => state.out.emitted,
        }
    }

    fn usage(&self) -> Usage {
        match self {
            Self::Anthropic(state) => state.usage(),
            Self::Gemini(state) => state.usage(),
            Self::Ollama(state) => state.usage(),
            Self::Bedrock(state) => state.usage(),
        }
    }

    async fn event(&mut self, name: Option<&str>, data: &str, tx: &Sender<Event>) -> Result<Option<Reply>> {
        let value: Value = parse_stream_json(data)?;
        match self {
            Self::Anthropic(state) => state.event(name, &value, tx).await,
            Self::Gemini(state) => state.event(&value, tx).await,
            Self::Ollama(_) | Self::Bedrock(_) => Err("invalid model stream framing".into()),
        }
    }

    async fn record(&mut self, line: &[u8], tx: &Sender<Event>) -> Result<Option<Reply>> {
        match self {
            Self::Ollama(state) => {
                let text = stream_text(line)?;
                let value: Value = parse_stream_json(text)?;
                state.record(&value, tx).await
            }
            Self::Anthropic(_) | Self::Gemini(_) | Self::Bedrock(_) => {
                Err("invalid model stream framing".into())
            }
        }
    }

    /// One verified event stream frame; the reply comes from `finish` at EOF.
    async fn frame(&mut self, frame: super::eventstream::Frame, tx: &Sender<Event>) -> Result<Option<Reply>> {
        match self {
            Self::Bedrock(state) => state.event(frame, tx).await,
            Self::Anthropic(_) | Self::Gemini(_) | Self::Ollama(_) => {
                Err("invalid model stream framing".into())
            }
        }
    }

    async fn whole(&mut self, value: &Value, tx: &Sender<Event>) -> Result<Reply> {
        match self {
            Self::Anthropic(state) => state.whole(value, tx).await,
            Self::Gemini(state) => state.whole(value, tx).await,
            Self::Ollama(state) => state
                .record(value, tx)
                .await?
                .ok_or_else(|| "model stream ended without a terminal record".into()),
            Self::Bedrock(_) => Err("invalid model stream framing".into()),
        }
    }

    async fn finish(mut self, tx: &Sender<Event>) -> Result<Reply> {
        match &mut self {
            Self::Anthropic(state) => state.finish(tx).await,
            Self::Gemini(state) => state.finish(tx).await,
            Self::Ollama(state) => state.finish(tx).await,
            Self::Bedrock(state) => state.finish(tx).await,
        }
    }
}

/// The media type of a response, parameters ignored, lowercase.
pub(super) fn media_type(response: &Response) -> String {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Pages a native listing may walk at most.
pub(crate) const LIST_PAGE_LIMIT: usize = LIST_PAGES;

/// A listing id: printable, bounded, and cleared of control and bidi characters.
pub(crate) fn safe_list_id(id: &str) -> bool { super::safe_id(id) }

/// The thinking token budget an effort level asks for, where a protocol takes one.
pub(crate) fn thinking_budget(effort: crate::Effort) -> u32 {
    match effort {
        crate::Effort::None => 0,
        crate::Effort::Minimal => 1024,
        crate::Effort::Low => 1024,
        crate::Effort::Medium => 4096,
        crate::Effort::High => 8192,
        crate::Effort::XHigh | crate::Effort::Max => 16384,
    }
}

/// Whether an effort level is a request for thinking at all.
pub(crate) fn thinking_on(effort: crate::Effort) -> bool { effort != crate::Effort::None }

const ENVELOPE_LIMIT: usize = 8 * 1024 * 1024;

/// The replay envelope of `parts`: version 1, this protocol, this source, the
/// parts in provider order. Bounded at 8 MiB; signed data is never truncated.
pub(crate) fn envelope(api: Api, source: &str, parts: &[Value]) -> Result<Value> {
    let envelope = json!({"v": 1, "api": api.label(), "source": source, "parts": parts});
    if serde_json::to_vec(&envelope).map_err(|_| "invalid native history")?.len() > ENVELOPE_LIMIT {
        return Err("native replay envelope too large".into());
    }
    Ok(envelope)
}

const ERROR_TEXT: usize = 200;
const ERROR_CODE: usize = 64;

/// A provider error's message: the first string the `pointers` find, redacted,
/// control-free, at most 200 characters, and dropped when it still looks like a
/// credential or a URL with userinfo. Never the raw body.
pub(super) fn error_message(secrets: &Secrets, value: &Value, pointers: &[&str]) -> Option<String> {
    let raw = pointers.iter().find_map(|pointer| value.pointer(pointer).and_then(Value::as_str))?;
    let clean = secrets.redact(raw);
    let mut clean: String = clean.chars().filter(|c| !c.is_control()).collect();
    clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    clean = redact_fields(&clean);
    // Native vendor keys (`AIza…`, `AKIA…`) have shapes the generic check does not know.
    if clean.is_empty()
        || credential_shape(&clean)
        || crate::progress::credential_bearing(&clean, None)
        || secrets.reflected(&clean)
    {
        return None;
    }
    let mut cut: String = clean.chars().take(ERROR_TEXT).collect();
    cut.truncate(secrets.safe_prefix(&cut));
    (!cut.trim().is_empty()).then_some(cut)
}

/// A provider error's code: an allowlisted `[A-Za-z0-9_.-]{1,64}` token, nothing else.
pub(super) fn error_code(value: &Value, pointers: &[&str]) -> Option<String> {
    pointers
        .iter()
        .find_map(|pointer| match value.pointer(pointer) {
            Some(Value::String(code)) => Some(code.clone()),
            Some(Value::Number(code)) => Some(code.to_string()),
            _ => None,
        })
        .filter(|code| {
            !code.is_empty()
                && code.len() <= ERROR_CODE
                && code.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        })
}

pub(super) fn stream_error(message: Option<String>, code: Option<String>) -> Failure {
    match (message, code) {
        (Some(message), Some(code)) => format!("model stream error ({code}): {message}"),
        (Some(message), None) => format!("model stream error: {message}"),
        (None, Some(code)) => format!("model stream error ({code})"),
        (None, None) => "model stream error".to_owned(),
    }.into()
}

/// The text with the value after a credential-carrying header or parameter name
/// replaced: `x-api-key: …`, `Authorization: Bearer …`, `Credential=…`, `Signature=…`.
pub(crate) fn redact_fields(text: &str) -> String {
    const NAMES: [&str; 8] = [
        "authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "x-amz-security-token",
        "credential=",
        "signature=",
        "bearer ",
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some((at, name)) =
            NAMES.iter().filter_map(|name| lower.find(name).map(|at| (at, *name))).min_by_key(|(at, _)| *at)
        else {
            break;
        };
        let after = at + name.len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let sep = tail.bytes().take_while(|b| matches!(b, b':' | b'=' | b' ')).count();
        out.push_str(&tail[..sep]);
        let value = &tail[sep..];
        let scheme = if value.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("bearer ")) { 7 } else { 0 };
        out.push_str(&value[..scheme]);
        let value = &value[scheme..];
        let end = value.find(char::is_whitespace).unwrap_or(value.len());
        if end > 0 { out.push_str("[redacted]"); }
        rest = &value[end..];
    }
    out.push_str(rest);
    out
}

/// Whether text carries a credential by shape specific to the native protocols: a
/// vendor key prefix with its full length, or a SigV4 authorization value.
pub(crate) fn credential_shape(text: &str) -> bool {
    const PREFIXES: [(&str, usize); 5] = [
        ("sk-ant-", 20),
        ("AIza", 30),
        ("AKIA", 16),
        ("ASIA", 16),
        ("ABSK", 20),
    ];
    let token = |t: &str| {
        t.len() >= 10
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
    };
    text.split(|c: char| c.is_whitespace() || matches!(c, ',' | '"' | '\'' | ':' | ';'))
        .any(|word| {
            PREFIXES.iter().any(|(prefix, least)| {
                word.len() >= *least && word.starts_with(prefix) && token(&word[prefix.len()..])
            })
        })
        || text.contains("AWS4-HMAC-SHA256 ")
        || text.to_ascii_lowercase().contains("x-amz-security-token")
}
