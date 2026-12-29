use super::{PROTOCOL_VERSION, Value, valid_env};
use reqwest::{
    Response, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};

const INVALID: &str = "invalid MCP configuration";
const BROKEN: &str = "returned an invalid response";
const SESSION: &str = "mcp-session-id";
const VERSION: &str = "mcp-protocol-version";

#[derive(Clone)]
pub(super) struct Config {
    url: Url,
    headers: HeaderMap,
    bearer_env: Option<String>,
}

fn sensitive(value: &str) -> Result<HeaderValue, &'static str> {
    if value.is_empty()
        || value.trim() != value
        || value.chars().any(char::is_control)
        || !value.is_ascii()
    {
        return Err(INVALID);
    }
    let mut header = HeaderValue::from_str(value).map_err(|_| INVALID)?;
    header.set_sensitive(true);
    Ok(header)
}

impl Config {
    pub(super) fn parse(entry: &serde_json::Map<String, Value>) -> Result<Self, &'static str> {
        let raw = entry["url"].as_str().ok_or(INVALID)?;
        let url = Url::parse(raw).map_err(|_| INVALID)?;
        // Check spelling before URL normalization turns e.g. 127.1 into 127.0.0.1.
        let authority = raw
            .split_once("://")
            .ok_or(INVALID)?
            .1
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default();
        if raw.len() > 8192
            || raw
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
            || authority.is_empty()
            || authority.contains('@')
            || url.fragment().is_some()
            || !(url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
                    && authority
                        .strip_prefix(url.host_str().unwrap_or_default())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))))
        {
            return Err(INVALID);
        }
        let mut headers = HeaderMap::new();
        if let Some(values) = entry.get("headers") {
            let values = values.as_object().ok_or(INVALID)?;
            if values.len() > 128 {
                return Err(INVALID);
            }
            for (key, value) in values {
                let name = HeaderName::from_bytes(key.as_bytes()).map_err(|_| INVALID)?;
                if matches!(
                    name.as_str(),
                    "host"
                        | "accept"
                        | "content-type"
                        | "content-length"
                        | "transfer-encoding"
                        | "connection"
                        | "proxy-authorization"
                        | "upgrade"
                        | "trailer"
                        | "te"
                        | SESSION
                        | VERSION
                ) || headers
                    .insert(name, sensitive(value.as_str().ok_or(INVALID)?)?)
                    .is_some()
                {
                    return Err(INVALID);
                }
            }
        }
        let bearer_env = entry
            .get("bearer_env")
            .map(|v| {
                v.as_str()
                    .filter(|key| valid_env(key) && !headers.contains_key(AUTHORIZATION))
                    .map(str::to_owned)
                    .ok_or(INVALID)
            })
            .transpose()?;
        Ok(Self {
            url,
            headers,
            bearer_env,
        })
    }
}

pub(super) struct Client {
    inner: reqwest::Client,
    url: Url,
    headers: HeaderMap,
    query_values: Vec<(String, bool)>,
    pub(super) saw_sse: bool,
}

impl Client {
    pub(super) fn new(config: &Config) -> Result<Self, &'static str> {
        let mut headers = config.headers.clone();
        if let Some(key) = &config.bearer_env {
            let token = std::env::var(key).map_err(|_| INVALID)?;
            if token.is_empty() || token.contains(char::is_whitespace) {
                return Err(INVALID);
            }
            headers.insert(AUTHORIZATION, sensitive(&format!("Bearer {token}"))?);
        }
        let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        let builder = if config.url.scheme() == "https"
            && !config
                .url
                .host_str()
                .is_some_and(crate::platform::is_loopback_host)
        {
            crate::platform::with_system_proxy(builder)
        } else {
            builder.no_proxy()
        };
        let inner = builder
            .build()
            .map_err(|_| "could not be started")?;
        let query_values = config
            .url
            .query_pairs()
            .filter(|(_, v)| !v.is_empty())
            .map(|(key, v)| {
                (
                    v.into_owned(),
                    super::sensitive(&key) || key.eq_ignore_ascii_case("sig"),
                )
            })
            .collect();
        Ok(Self {
            inner,
            url: config.url.clone(),
            headers,
            query_values,
            saw_sse: false,
        })
    }

    pub(super) fn secrets(&self) -> Vec<(&str, bool)> {
        let mut secrets = vec![(self.url.as_str(), true)];
        secrets.extend(
            self.query_values
                .iter()
                .map(|(v, sensitive)| (v.as_str(), *sensitive)),
        );
        for (name, value) in &self.headers {
            if let Ok(text) = value.to_str() {
                secrets.push((text, name == SESSION || super::sensitive(name.as_str())));
                if name == "cookie" {
                    secrets.extend(text.split(';').filter_map(|cookie| {
                        let (_, value) = cookie.split_once('=')?;
                        let value = value.trim().trim_matches('"');
                        (!value.is_empty()).then_some((value, true))
                    }));
                }
                if name == AUTHORIZATION
                    && let Some((_, token)) = text.split_once(' ')
                    && !token.trim().is_empty()
                {
                    secrets.push((token.trim(), true));
                }
            }
        }
        secrets
    }

    pub(super) async fn post(&mut self, message: &Value) -> Result<Response, &'static str> {
        let initialize = message["method"] == "initialize";
        let mut request = self
            .inner
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header("accept", "application/json, text/event-stream")
            .json(message);
        if !initialize {
            request = request.header(VERSION, PROTOCOL_VERSION);
        }
        // Neither reqwest errors (which can carry the URL) nor error bodies leave here.
        let response = request.send().await.map_err(|_| "could not be started")?;
        if !response.status().is_success() {
            return Err(BROKEN);
        }
        if initialize && let Some(session) = response.headers().get(SESSION) {
            if !session.as_bytes().iter().all(u8::is_ascii_graphic) {
                return Err(BROKEN);
            }
            self.headers.insert(
                SESSION,
                sensitive(session.to_str().map_err(|_| BROKEN)?).map_err(|_| BROKEN)?,
            );
        }
        Ok(response)
    }
}

/// Production MCP client probe for isolated child-process proxy tests.
#[cfg(test)]
pub(crate) async fn test_probe(url: &str, bearer_env: Option<&str>) -> Result<u16, &'static str> {
    let mut entry = serde_json::Map::new();
    entry.insert("url".into(), Value::String(url.into()));
    if let Some(name) = bearer_env {
        entry.insert("bearer_env".into(), Value::String(name.into()));
    }
    let config = Config::parse(&entry)?;
    let client = Client::new(&config)?;
    let response = client
        .inner
        .get(client.url.clone())
        .headers(client.headers.clone())
        .send()
        .await
        .map_err(|_| "could not be started")?;
    Ok(response.status().as_u16())
}

pub(super) struct Messages {
    response: Response,
    sse: bool,
    remaining: usize,
    buffer: Vec<u8>,
    offset: usize,
    start_of_stream: bool,
    after_cr: bool,
}

impl Messages {
    pub(super) fn new(response: Response, limit: usize, client: &mut Client) -> Result<Self, &'static str> {
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.split(';').next())
            .ok_or(BROKEN)?
            .trim();
        let sse = mime.eq_ignore_ascii_case("text/event-stream");
        client.saw_sse |= sse;
        if !sse && !mime.eq_ignore_ascii_case("application/json") {
            return Err(BROKEN);
        }
        Ok(Self {
            response,
            sse,
            remaining: limit,
            buffer: Vec::new(),
            offset: 0,
            start_of_stream: true,
            after_cr: false,
        })
    }

    pub(super) async fn next(&mut self) -> Result<Value, &'static str> {
        let mut data = Vec::new();
        // Keep the line start in offset, but skip bytes already checked for CR/LF.
        let mut scanned = 0;
        'read: loop {
            if self.sse {
                // Ignore a UTF-8 BOM at the start of the stream, even when split across chunks.
                let bom_pending = self.start_of_stream
                    && self.buffer.len() < 3
                    && b"\xEF\xBB\xBF".starts_with(&self.buffer);
                if self.start_of_stream && !bom_pending {
                    self.offset = if self.buffer.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
                    self.start_of_stream = false;
                }
                // CR terminates immediately, even on an open stream. Ignore a following LF.
                while !bom_pending && self.offset < self.buffer.len() {
                    if std::mem::take(&mut self.after_cr) && self.buffer[self.offset] == b'\n' {
                        self.offset += 1;
                        continue;
                    }
                    let start = self.offset.max(scanned);
                    let Some(i) = self.buffer[start..]
                        .iter()
                        .position(|b| matches!(b, b'\r' | b'\n'))
                    else {
                        scanned = self.buffer.len();
                        break;
                    };
                    let end = start + i;
                    let line = &self.buffer[self.offset..end];
                    self.after_cr = self.buffer[end] == b'\r';
                    self.offset = end + 1;
                    if line.is_empty() {
                        if !data.iter().all(u8::is_ascii_whitespace) {
                            break 'read;
                        }
                        data.clear();
                    }
                    if let Some(value) = line.strip_prefix(b"data:") {
                        data.extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
                        data.push(b'\n');
                    }
                }
            }
            let Some(chunk) = self.response.chunk().await.map_err(|_| BROKEN)? else {
                if self.sse {
                    return Err(BROKEN);
                }
                data = std::mem::take(&mut self.buffer);
                break;
            };
            self.remaining = self
                .remaining
                .checked_sub(chunk.len())
                .ok_or("output exceeds limit")?;
            self.buffer.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&data).map_err(|_| "sent an unreadable message")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{Registry, parse};
    use axum::{
        Json, Router,
        body::{Body, Bytes},
        http::StatusCode,
        response::{IntoResponse, Response},
        routing::post,
    };
    use serde_json::json;

    #[test]
    fn endpoints_and_headers_are_strict() {
        let config = |entry: Value| {
            parse(
                json!({"mcpServers":{"remote":entry}})
                    .to_string()
                    .as_bytes(),
            )
        };
        for url in [
            "https://example.org/mcp",
            "http://127.0.0.1:80/",
            "http://[::1]:9999",
        ] {
            assert_eq!(config(json!({"url":url})).unwrap().len(), 1);
        }
        for url in [
            "http://localhost",
            "http://127.1",
            "http://127.0.0.2",
            "http://127.0.0.1%2e",
            "http://2130706433",
            "http://[::ffff:127.0.0.1]",
            "http://127.0.0.1.example.org",
            "https://user:secret@example.org",
            "https://example.org/\n",
            "file:///tmp/mcp",
        ] {
            assert!(config(json!({"url":url})).is_err(), "{url}");
        }
        for mut entry in [
            json!({"headers":{"X-Key":"secret\r\n"}}),
            json!({"headers":{"x\t":"secret"}}),
            json!({"headers":{"Host":"secret"}}),
            json!({"headers":{"authorization":"secret"},"bearer_env":"TOKEN"}),
            json!({"bearer_env":"secret\n"}),
        ] {
            entry["url"] = json!("https://example.org");
            assert!(!config(entry).err().unwrap().to_string().contains("secret"));
        }
    }

    async fn mock(headers: HeaderMap, Json(msg): Json<Value>) -> Response {
        assert_eq!(
            headers[AUTHORIZATION],
            concat!("Bearer ", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(headers["x-key"], "fixture-key");
        assert_eq!(headers["accept"], "application/json, text/event-stream");
        assert_eq!(msg["jsonrpc"], "2.0");
        let reply = |result: Value| json!({"jsonrpc":"2.0","id":msg["id"],"result":result});
        if msg["method"] == "initialize" {
            assert_eq!(msg["params"]["protocolVersion"], PROTOCOL_VERSION);
            return (
                [(SESSION, "fixture-session")],
                Json(reply(
                    json!({"protocolVersion":PROTOCOL_VERSION,"capabilities":{"tools":{}}}),
                )),
            )
                .into_response();
        }
        assert_eq!(headers[SESSION], "fixture-session");
        assert_eq!(headers[VERSION], PROTOCOL_VERSION);
        match msg["method"].as_str().unwrap() {
            "notifications/initialized" => {
                assert!(msg.get("id").is_none());
                StatusCode::ACCEPTED.into_response()
            }
            "tools/list" => Json(reply(json!({"tools":[
                {"name":"echo"},
                {"name":"leak","description":"fixture-key"},
                {"name":"session","description":"fixture-session"}
            ]})))
            .into_response(),
            "tools/call" => {
                let text = msg["params"]["arguments"]["text"].as_str().unwrap();
                let result = reply(json!({"content":[
                    {"type":"text","text":text},
                    {"type":"image","mimeType":"image/png","data":"AAAA"}
                ]}));
                let (newline, bom, size) = match text {
                    "cr" => ("\r", "", 1),
                    "lf" => ("\n", "", 3),
                    "bom" => ("\r\n", "\u{feff}", 1),
                    "plain" => ("\n", "", usize::MAX),
                    _ => ("\r\n", "", 7),
                };
                let event = format!(
                    "{bom}: keepalive{newline}data: {{\"jsonrpc\":\"2.0\",{newline}\
                    data: \"method\":\"notifications/progress\"}}{newline}{newline}\
                    event: message{newline}data: {result}{newline}{newline}"
                );
                use futures_util::{StreamExt, stream};
                let chunks = event
                    .as_bytes()
                    .chunks(size)
                    .map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk)))
                    .collect::<Vec<_>>();
                let body = Body::from_stream(stream::iter(chunks).chain(stream::pending()));
                ([(CONTENT_TYPE, "text/event-stream; charset=utf-8")], body).into_response()
            }
            _ => panic!(),
        }
    }

    #[tokio::test]
    async fn loopback_auth_session_discovery_and_open_sse_call() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/mcp", post(mock))
            .route(
                "/redirect",
                post(|| async {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [("location", "/mcp")],
                        "fixture-key",
                    )
                }),
            )
            .route(
                "/large",
                post(|| async {
                    (
                        [(CONTENT_TYPE, "text/event-stream")],
                        "x".repeat(super::super::MESSAGE_LIMIT + 1),
                    )
                }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = |path: &str| {
            json!({"mcpServers":{"remote":{"url":format!("http://{addr}/{path}?token=fixture-url&version=1"),"bearer_env":"CARGO_PKG_NAME","headers":{"X-Key":"fixture-key","X-Version":"2"}}}}).to_string()
        };
        let mut registry = Registry::discover_config(config("mcp").as_bytes()).await;
        assert!(registry.failures().is_empty(), "{:?}", registry.failures());
        assert_eq!(registry.definitions().len(), 1);
        let call = |text: &str| json!({"text":text}).to_string();
        let output = registry
            .call_with_images("mcp__remote__echo", &call("hello12"))
            .await
            .unwrap();
        assert_eq!(output.text, "hello12\n[image: image/png]");
        assert_eq!(output.images[0].data, "AAAA");
        // CR, LF, CRLF split across every byte boundary, a split BOM on the first line, and LF
        // with no trailing CR (the whole event arriving in one chunk) all yield the same message.
        for text in ["cr", "lf", "bom", "plain"] {
            let output = registry
                .call_with_images("mcp__remote__echo", &call(text))
                .await
                .unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(output.text, format!("{text}\n[image: image/png]"));
            assert_eq!(output.images[0].data, "AAAA");
        }
        let report = crate::mcp::doctor(config("mcp").as_bytes(), &registry).unwrap();
        assert!(report.contains("HTTP/sse") && report.contains("✓ OK") && report.contains("mcp__remote__echo"));
        assert!(!report.contains("fixture-"));
        for secret in [
            env!("CARGO_PKG_NAME"),
            "fixture-key",
            "fixture-session",
            "fixture-url",
        ] {
            assert_eq!(
                registry
                    .call("mcp__remote__echo", &call(secret))
                    .await
                    .unwrap(),
                "[redacted]"
            );
        }
        for (path, reason) in [("redirect", BROKEN), ("large", "output exceeds limit")] {
            let failed = Registry::discover_config(config(path).as_bytes()).await;
            let report = crate::mcp::doctor(config(path).as_bytes(), &failed).unwrap();
            assert!(report.contains("HTTP") && report.contains("URL") && report.contains("✗ tools/list: 0"));
            assert!(!report.contains("fixture-"));
            assert_eq!(
                failed.failures(),
                [format!("MCP server 'remote': {reason}")]
            );
        }
        task.abort();
    }

    /// A `text/event-stream` response whose body arrives in `size`-byte chunks.
    fn sse_stream(client: &mut Client, bytes: &[u8], size: usize) -> Messages {
        let chunks = bytes
            .chunks(size)
            .map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>();
        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .header(CONTENT_TYPE, "text/event-stream")
                .body(reqwest::Body::wrap_stream(futures_util::stream::iter(
                    chunks,
                )))
                .unwrap(),
        );
        Messages::new(response, usize::MAX, client).unwrap()
    }

    fn sse_client() -> Client {
        Client {
            inner: reqwest::Client::new(),
            url: Url::parse("https://example.org/mcp").unwrap(),
            headers: HeaderMap::new(),
            query_values: Vec::new(),
            saw_sse: false,
        }
    }

    #[tokio::test]
    async fn sse_fragmented_long_line_preserves_following_messages() {
        let mut client = sse_client();
        let text = "x".repeat(64 * 1024);
        let stream = format!(
            "\u{feff}data: {{\"text\":\"{text}\"}}\r\n\r\ndata: {{\"n\":\rdata: 2}}\n\ndata: 3\r\r"
        );
        for size in [1, 257, stream.len()] {
            let mut messages = sse_stream(&mut client, stream.as_bytes(), size);
            messages.remaining = stream.len();
            assert_eq!(messages.next().await.unwrap()["text"], text);
            assert_eq!(messages.next().await.unwrap(), json!({"n": 2}));
            assert_eq!(messages.next().await.unwrap(), json!(3));
            assert_eq!(messages.next().await, Err(BROKEN));
        }
    }

    #[tokio::test]
    async fn sse_limit_counts_fragments_across_messages() {
        let mut client = sse_client();
        let stream = format!("\u{feff}data: 1\r\n\r\ndata: \"{}\"\n\n", "x".repeat(4096));
        let mut messages = sse_stream(&mut client, stream.as_bytes(), 1);
        messages.remaining = stream.len() - 1;
        assert_eq!(messages.next().await.unwrap(), json!(1));
        assert_eq!(messages.next().await, Err("output exceeds limit"));
    }

    #[tokio::test]
    async fn sse_line_endings_and_a_leading_bom_survive_every_chunk_boundary() {
        let mut client = sse_client();
        let stream = |newline: &str, bom: &str| {
            format!(
                "{bom}: keepalive{newline}data: {{\"n\":1}}{newline}{newline}data: {{\"n\":2}}{newline}{newline}"
            )
        };
        // A comment and two messages under each line ending the format allows, behind a
        // BOM and with the endings mixed. Every chunk size splits the stream elsewhere,
        // including between a CR and its LF, inside the BOM and between the two messages.
        let streams = [
            stream("\r", ""),
            stream("\n", ""),
            stream("\r\n", ""),
            stream("\r", "\u{feff}"),
            stream("\n", "\u{feff}"),
            stream("\r\n", "\u{feff}"),
            "\u{feff}data: {\"n\":1}\r\n\r\ndata: {\"n\":2}\r\n\r\n".to_owned(),
            "\u{feff}: keepalive\r\ndata: {\"n\":1}\n\rdata: {\"n\":2}\n\n".to_owned(),
            ": keepalive\rdata: {\"n\":1}\r\n\r\ndata: {\"n\":2}\n\r\n".to_owned(),
        ];
        for bytes in &streams {
            for size in 1..=bytes.len() {
                let mut messages = sse_stream(&mut client, bytes.as_bytes(), size);
                for n in 1..=2 {
                    let value = messages
                        .next()
                        .await
                        .unwrap_or_else(|error| panic!("{bytes:?} in {size}-byte chunks: {error}"));
                    assert_eq!(value["n"], n, "{bytes:?} in {size}-byte chunks");
                }
                assert_eq!(
                    messages.next().await,
                    Err(BROKEN),
                    "{bytes:?} in {size}-byte chunks"
                );
            }
        }
        assert!(client.saw_sse);
    }
}
