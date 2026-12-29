//! A blocking HTTP/1.1 [`Transport`] built on `std::net`, so failover (and the telemetry gate)
//! can talk to a real socket without pulling a TLS stack into `lyon-ai`.
//!
//! `https://` endpoints are rejected with [`TransportError::Tls`]: the binary's `reqwest` client
//! owns TLS, and this transport exists for loopback failover tests and plain-HTTP local providers
//! such as Ollama. [`StdHttpTransport::loopback`] additionally refuses any non-loopback host, so a
//! test can never reach the network by accident.
use crate::failover::{HttpRequest, HttpResponse, Transport, TransportError};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct StdHttpTransport {
    loopback_only: bool,
    timeout: Duration,
}

impl Default for StdHttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl StdHttpTransport {
    /// Plain HTTP to any host. `https://` URLs are refused, not downgraded.
    pub fn new() -> Self {
        Self { loopback_only: false, timeout: DEFAULT_TIMEOUT }
    }

    /// Plain HTTP restricted to `127.0.0.1` / `localhost` / `::1`.
    pub fn loopback() -> Self {
        Self { loopback_only: true, timeout: DEFAULT_TIMEOUT }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[derive(Debug)]
struct Target {
    host: String,
    port: u16,
    path: String,
    loopback: bool,
}

fn parse_url(raw: &str) -> Result<Target, TransportError> {
    let rest = raw
        .strip_prefix("http://")
        .ok_or_else(|| {
            if raw.starts_with("https://") {
                TransportError::Tls("https endpoints need the TLS transport".into())
            } else {
                TransportError::Connect(format!("unsupported URL {raw}"))
            }
        })?;
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, "/".to_owned()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_owned(), p.parse::<u16>().map_err(|_| TransportError::Connect(format!("bad port in {raw}")))?),
        None => (authority.to_owned(), 80),
    };
    if host.is_empty() {
        return Err(TransportError::Connect(format!("no host in {raw}")));
    }
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]");
    Ok(Target { host, port, path, loopback })
}

impl Transport for StdHttpTransport {
    fn name(&self) -> &str {
        "std_http"
    }

    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let target = parse_url(&request.url)?;
        if self.loopback_only && !target.loopback {
            return Err(TransportError::Connect(format!("loopback transport refuses {}", target.host)));
        }
        let payload = serde_json::to_vec(&request.body).map_err(|e| TransportError::Io(e.to_string()))?;
        let addr = (target.host.trim_start_matches('[').trim_end_matches(']'), target.port)
            .to_socket_addrs()
            .map_err(|e| TransportError::Connect(format!("{}: {e}", target.host)))?
            .next()
            .ok_or_else(|| TransportError::Connect(format!("{}: no address", target.host)))?;
        let mut stream = TcpStream::connect_timeout(&addr, self.timeout)
            .map_err(|e| TransportError::Connect(format!("{addr}: {e}")))?;
        stream.set_read_timeout(Some(self.timeout)).map_err(|e| TransportError::Io(e.to_string()))?;
        stream.set_write_timeout(Some(self.timeout)).map_err(|e| TransportError::Io(e.to_string()))?;

        let mut head = format!("{} {} HTTP/1.1\r\nhost: {}:{}\r\n", request.method, target.path, target.host, target.port);
        for (k, v) in &request.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!("content-length: {}\r\nconnection: close\r\n\r\n", payload.len()));
        stream.write_all(head.as_bytes()).map_err(|e| TransportError::Io(e.to_string()))?;
        stream.write_all(&payload).map_err(|e| TransportError::Io(e.to_string()))?;
        stream.flush().map_err(|e| TransportError::Io(e.to_string()))?;

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(|e| {
            if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) {
                TransportError::Timeout(format!("{addr}: {e}"))
            } else {
                TransportError::Io(format!("{addr}: {e}"))
            }
        })?;
        parse_response(&raw)
    }
}

fn parse_response(raw: &[u8]) -> Result<HttpResponse, TransportError> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| TransportError::Io("response has no header terminator".into()))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| TransportError::Io(format!("bad status line {status_line:?}")))?;
    // Header names are lowercased so lookups (`retry-after`) stay case-insensitive.
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let body_bytes = &raw[split + 4..];
    let body = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body_bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(body_bytes).into_owned()))
    };
    Ok(HttpResponse { status, headers, body })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failover::Transport;
    use crate::protocols::ProtocolKind;
    use serde_json::json;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    fn request(url: &str) -> HttpRequest {
        HttpRequest { provider: 0, protocol: ProtocolKind::OpenAiChat, url: url.into(), method: "POST".into(), headers: vec![("content-type".into(), "application/json".into())], body: json!({"ping": 1}) }
    }

    #[test]
    fn posts_the_body_and_returns_status_headers_and_json() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"ping": 1}));
                assert!(first.starts_with("POST /v1/chat/completions HTTP/1.1"), "{first}");
                let payload = br#"{"ok":true}"#;
                let head = format!("HTTP/1.1 429 Too Many\r\nRetry-After: 3\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", payload.len());
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(payload).unwrap();
            }
        });
        let response = StdHttpTransport::loopback().send(&request(&url)).unwrap();
        assert_eq!(response.status, 429);
        assert!(response.headers.contains(&("retry-after".to_owned(), "3".to_owned())));
        assert_eq!(response.body, json!({"ok": true}));
    }

    #[test]
    fn loopback_transport_refuses_remote_hosts_and_tls_is_not_downgraded() {
        let refusal = StdHttpTransport::loopback().send(&request("http://example.com/v1/chat/completions")).unwrap_err();
        assert!(matches!(refusal, TransportError::Connect(_)), "{refusal:?}");
        let tls = StdHttpTransport::new().send(&request("https://api.openai.com/v1/chat/completions")).unwrap_err();
        assert!(matches!(tls, TransportError::Tls(_)), "{tls:?}");
        assert!(matches!(parse_url("ftp://x/y").unwrap_err(), TransportError::Connect(_)));
        assert_eq!(parse_url("http://127.0.0.1:1/a").unwrap().port, 1);
        assert_eq!(parse_url("http://localhost/b").unwrap().path, "/b");
        assert!(matches!(StdHttpTransport::loopback().send(&request("http://127.0.0.1:1/nothing")), Err(TransportError::Connect(_) | TransportError::Io(_))));
    }

    #[test]
    fn malformed_responses_surface_as_io_errors_not_panics() {
        assert!(matches!(parse_response(b"HTTP/1.1 200 OK\r\n\r\n{}").unwrap().status, 200));
        assert!(matches!(parse_response(b"garbage"), Err(TransportError::Io(_))));
        assert!(matches!(parse_response(b"nonsense\r\n\r\n"), Err(TransportError::Io(_))));
        assert_eq!(parse_response(b"HTTP/1.1 503 X\r\n\r\nnot json").unwrap().body, Value::String("not json".into()));
    }
}
