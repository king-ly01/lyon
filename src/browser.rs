//! Native headless Chromium/CDP browser controller.
//!
//! Spawns a local headless Chromium process lazily on first use, speaks the Chrome DevTools
//! Protocol over a minimal pure-Rust RFC 6455 WebSocket client on loopback TCP, and cleans up
//! both the browser process and its temporary profile directory on `Drop`.

use reqwest::Url;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
    sync::Mutex,
    time::Instant,
};

const MAX_URL_LEN: usize = 2048;
const MAX_TEXT_BYTES: usize = 32 * 1024;
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);
const NAVIGATE_TIMEOUT: Duration = Duration::from_secs(15);
const CDP_TIMEOUT: Duration = Duration::from_secs(15);
const DNS_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_LIST_LIMIT: usize = 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

static PROFILE_SEQ: AtomicU64 = AtomicU64::new(1);
static MASK_SEQ: AtomicU64 = AtomicU64::new(1);

/// Shared lazy headless browser handle attached to `Tools`.
pub struct Browser {
    session: Mutex<Option<BrowserSession>>,
}

impl Default for Browser {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Browser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Browser").finish_non_exhaustive()
    }
}

impl Browser {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(None),
        }
    }

    /// Runs a `browser` action other than writing screenshot bytes to disk (for `screenshot`,
    /// returns the raw PNG bytes via `capture_screenshot` so `Tools` can write them inside the
    /// workspace root).
    pub async fn navigate(&self, raw_url: &str) -> crate::Result<String> {
        let allow_localhost = allow_localhost_from_env();
        let url = validate_url(raw_url, allow_localhost).await?;
        let mut guard = self.session.lock().await;
        let start = Instant::now();
        let session = ensure_session(&mut guard).await.map_err(|e| {
            format!("{e} (launch_ms={}, navigate_ms=0)", start.elapsed().as_millis())
        })?;
        let launch_ms = start.elapsed().as_millis();
        let nav = Instant::now();
        let result = session.navigate(url.as_str()).await;
        let timing = format!("launch_ms={launch_ms}, navigate_ms={}", nav.elapsed().as_millis());
        match result {
            Ok(out) => Ok(format!("{out}\n{timing}")),
            Err(err) => {
                if session.broken {
                    *guard = None;
                }
                Err(format!("{err} ({timing})").into())
            }
        }
    }

    pub async fn text(&self, selector: Option<&str>) -> crate::Result<String> {
        let mut guard = self.session.lock().await;
        let session = ensure_session(&mut guard).await?;
        let result = session.text(selector).await;
        checked_result(&mut guard, result)
    }

    pub async fn click(&self, selector: &str) -> crate::Result<String> {
        let mut guard = self.session.lock().await;
        let session = ensure_session(&mut guard).await?;
        let result = session.click(selector).await;
        checked_result(&mut guard, result)
    }

    pub async fn type_text(&self, selector: &str, text: &str) -> crate::Result<String> {
        let mut guard = self.session.lock().await;
        let session = ensure_session(&mut guard).await?;
        let result = session.type_text(selector, text).await;
        checked_result(&mut guard, result)
    }

    pub async fn eval(&self, js: &str) -> crate::Result<String> {
        let mut guard = self.session.lock().await;
        let session = ensure_session(&mut guard).await?;
        let result = session.eval(js).await;
        checked_result(&mut guard, result)
    }

    pub async fn screenshot_png(&self) -> crate::Result<Vec<u8>> {
        let mut guard = self.session.lock().await;
        let session = ensure_session(&mut guard).await?;
        let result = session.screenshot_png().await;
        checked_result(&mut guard, result)
    }
}

fn checked_result<T>(slot: &mut Option<BrowserSession>, result: crate::Result<T>) -> crate::Result<T> {
    if result.is_err() && slot.as_ref().is_some_and(|s| s.broken) {
        *slot = None;
    }
    result
}

async fn ensure_session(slot: &mut Option<BrowserSession>) -> crate::Result<&mut BrowserSession> {
    if slot.is_none() {
        *slot = Some(BrowserSession::launch().await?);
    }
    Ok(slot.as_mut().expect("session just initialized"))
}

struct BrowserProcess {
    child: Child,
    group: crate::platform::Group,
    user_data_dir: PathBuf,
}

impl BrowserProcess {
    fn new(mut child: Child, user_data_dir: PathBuf) -> crate::Result<Self> {
        let Some(group) = crate::platform::Group::of(&child) else {
            terminate_child(&mut child);
            remove_profile_dir(&user_data_dir);
            return Err("browser: failed to start process group".into());
        };
        Ok(Self {
            child,
            group,
            user_data_dir,
        })
    }
}

impl Drop for BrowserProcess {
    fn drop(&mut self) {
        self.group.kill();
        terminate_child(&mut self.child);
        remove_profile_dir(&self.user_data_dir);
    }
}

struct BrowserSession {
    _process: BrowserProcess,
    ws: WsClient,
    next_id: u64,
    page_enabled: bool,
    broken: bool,
}

fn terminate_child(child: &mut Child) {
    let _ = child.start_kill();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn remove_profile_dir_with<R>(
    path: &Path,
    attempts: usize,
    retry_delay: Duration,
    mut remove: R,
) -> std::io::Result<()>
where
    R: FnMut(&Path) -> std::io::Result<()>,
{
    let mut last = None;
    for attempt in 0..attempts.max(1) {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                if matches!(path.try_exists(), Ok(false)) {
                    return Ok(());
                }
                last = Some(error);
            }
        }
        if attempt + 1 < attempts.max(1) && !retry_delay.is_zero() {
            std::thread::sleep(retry_delay);
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("profile removal failed")))
}

fn remove_profile_dir(path: &Path) {
    if let Err(error) = remove_profile_dir_with(path, 10, Duration::from_millis(25), |p| {
        std::fs::remove_dir_all(p)
    }) {
        eprintln!(
            "browser: failed to remove profile directory {}: {error}",
            path.display()
        );
    }
}

impl BrowserSession {
    async fn launch() -> crate::Result<Self> {
        let bin = discover_binary().ok_or(
            "browser: no Chromium/Chrome binary found (set LYON_CHROME_BIN or install chromium)",
        )?;
        Self::launch_with_bin(bin).await
    }

    async fn launch_with_bin(bin: PathBuf) -> crate::Result<Self> {
        let user_data_dir = create_private_profile_dir()?;

        let mut cmd = browser_command(&bin, &user_data_dir);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                remove_profile_dir(&user_data_dir);
                return Err(format!("browser: failed to launch {}: {err}", bin.display()).into());
            }
        };
        let mut process = BrowserProcess::new(child, user_data_dir)?;

        let stderr = process
            .child
            .stderr
            .take()
            .ok_or("browser: failed to capture Chromium stderr")?;

        let (host, port) = read_devtools_endpoint(stderr).await?;
        let ws_url = fetch_page_ws_url(&host, port).await?;
        let ws = WsClient::connect(&ws_url).await?;

        Ok(Self {
            _process: process,
            ws,
            next_id: 1,
            page_enabled: false,
            broken: false,
        })
    }

    async fn send_cdp(
        &mut self,
        method: &str,
        params: Value,
        watch_event: Option<&str>,
    ) -> crate::Result<(Value, bool)> {
        self.send_cdp_with_timeout(method, params, watch_event, CDP_TIMEOUT)
            .await
    }

    async fn send_cdp_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        watch_event: Option<&str>,
        timeout: Duration,
    ) -> crate::Result<(Value, bool)> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.ws.send_text(&req.to_string()).await {
            self.broken = true;
            return Err(err);
        }

        let deadline = Instant::now() + timeout;
        let mut saw_event = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.broken = true;
                return Err(format!("browser: CDP command {method} timed out").into());
            }
            let text = match tokio::time::timeout(remaining, self.ws.recv_text()).await {
                Ok(Ok(text)) => text,
                Ok(Err(err)) => {
                    self.broken = true;
                    return Err(err);
                }
                Err(_) => {
                    self.broken = true;
                    return Err(format!("browser: CDP command {method} timed out").into());
                }
            };
            let msg: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Some(target_event) = watch_event
                && msg.get("method").and_then(Value::as_str) == Some(target_event)
            {
                saw_event = true;
            }
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = msg.get("error") {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown CDP error");
                    return Err(format!("browser: {method} failed: {message}").into());
                }
                return Ok((msg.get("result").cloned().unwrap_or(Value::Null), saw_event));
            }
        }
    }

    async fn wait_for_event(&mut self, event_name: &str, timeout: Duration) -> crate::Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("browser: timed out waiting for {event_name}").into());
            }
            let text = match tokio::time::timeout(remaining, self.ws.recv_text()).await {
                Ok(Ok(text)) => text,
                Ok(Err(err)) => {
                    self.broken = true;
                    return Err(err);
                }
                Err(_) => return Err(format!("browser: timed out waiting for {event_name}").into()),
            };
            let msg: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if msg.get("method").and_then(Value::as_str) == Some(event_name) {
                return Ok(());
            }
        }
    }

    async fn navigate(&mut self, url: &str) -> crate::Result<String> {
        if !self.page_enabled {
            self.send_cdp("Page.enable", json!({}), None).await?;
            self.page_enabled = true;
        }
        let (result, already_loaded) = self
            .send_cdp(
                "Page.navigate",
                json!({ "url": url }),
                Some("Page.loadEventFired"),
            )
            .await?;
        if let Some(err_text) = result.get("errorText").and_then(Value::as_str)
            && !err_text.is_empty()
        {
            return Err(format!("browser: navigate failed: {err_text}").into());
        }
        if !already_loaded
            && let Err(timeout) = self.wait_for_event("Page.loadEventFired", NAVIGATE_TIMEOUT).await
        {
            if self.broken {
                return Err(timeout);
            }
            let ready = tokio::time::timeout(Duration::from_secs(2), async {
                let (tree, _) = self.send_cdp("Page.getFrameTree", json!({}), None).await?;
                let state = self.eval_value("document.readyState").await?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(loaded_document(&result, &tree["frameTree"]["frame"], &state))
            }).await;
            if !matches!(ready, Ok(Ok(true))) {
                self.broken = true;
                return Err(timeout);
            }
        }
        let info = self
            .eval_value("({ title: document.title || '', url: location.href || '' })")
            .await?;
        let title = info.get("title").and_then(Value::as_str).unwrap_or("");
        let final_url = info.get("url").and_then(Value::as_str).unwrap_or(url);
        Ok(format!("Title: {title}\nURL: {final_url}"))
    }

    async fn text(&mut self, selector: Option<&str>) -> crate::Result<String> {
        let expr = match selector {
            Some(sel) => {
                let sel_json = serde_json::to_string(sel)?;
                format!(
                    "(() => {{ const el = document.querySelector({sel_json}); return el ? (el.innerText ?? el.textContent ?? '') : null; }})()"
                )
            }
            None => "document.body ? (document.body.innerText ?? '') : ''".to_owned(),
        };
        let value = self.eval_value(&expr).await?;
        if value.is_null() {
            return Err("browser: selector not found".into());
        }
        let text = value.as_str().unwrap_or("");
        Ok(truncate_utf8(text, MAX_TEXT_BYTES))
    }

    async fn click(&mut self, selector: &str) -> crate::Result<String> {
        const CLICK_POINT: &str = r#"selector => {
            const el = document.querySelector(selector);
            const blocked = ':disabled, [disabled], [aria-disabled="true" i], [inert], [hidden]';
            if (!el || el.closest(blocked)) return null;
            el.scrollIntoView({block: 'center', inline: 'center', behavior: 'instant'});
            const style = getComputedStyle(el);
            if (style.visibility !== 'visible' || style.pointerEvents === 'none') return null;
            for (let node = el; node; node = node.parentElement) {
                const s = getComputedStyle(node);
                if (s.opacity === '0' || s.contentVisibility === 'hidden') return null;
            }
            const rect = el.getBoundingClientRect();
            const left = Math.max(0, rect.left), right = Math.min(innerWidth, rect.right);
            const top = Math.max(0, rect.top), bottom = Math.min(innerHeight, rect.bottom);
            if (right <= left || bottom <= top) return null;
            const x = (left + right) / 2, y = (top + bottom) / 2;
            const hit = document.elementFromPoint(x, y);
            return hit && el.contains(hit) && !hit.closest(blocked) ? {x, y} : null;
        }"#;
        let sel_json = serde_json::to_string(selector)?;
        let point = self.eval_value(&format!("({CLICK_POINT})({sel_json})")).await?;
        let found = if let (Some(x), Some(y)) = (point["x"].as_f64(), point["y"].as_f64()) {
            for (kind, buttons) in [("mousePressed", 1), ("mouseReleased", 0)] {
                self.send_cdp(
                    "Input.dispatchMouseEvent",
                    json!({"type": kind, "x": x, "y": y, "button": "left",
                           "buttons": buttons, "clickCount": 1}),
                    None,
                )
                .await?;
            }
            true
        } else {
            false
        };
        Ok(json!({ "found": found, "selector": selector }).to_string())
    }

    async fn type_text(&mut self, selector: &str, text: &str) -> crate::Result<String> {
        let sel_json = serde_json::to_string(selector)?;
        let text_json = serde_json::to_string(text)?;
        let expr = format!(
            "(() => {{ const el = document.querySelector({sel_json}); if (!el) return false; el.focus(); if ('value' in el) {{ el.value = {text_json}; }} else if (el.isContentEditable) {{ el.textContent = {text_json}; }} el.dispatchEvent(new Event('input', {{ bubbles: true }})); el.dispatchEvent(new Event('change', {{ bubbles: true }})); return true; }})()"
        );
        let found = self.eval_value(&expr).await?.as_bool().unwrap_or(false);
        Ok(json!({ "found": found, "selector": selector }).to_string())
    }

    async fn eval(&mut self, js: &str) -> crate::Result<String> {
        let value = self.eval_value(js).await?;
        let rendered = serde_json::to_string(&value)?;
        Ok(truncate_utf8(&rendered, MAX_TEXT_BYTES))
    }

    async fn eval_value(&mut self, expression: &str) -> crate::Result<Value> {
        let (result, _) = self
            .send_cdp(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
                None,
            )
            .await?;
        if let Some(exc) = result.get("exceptionDetails") {
            let desc = exc
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| exc.get("text").and_then(Value::as_str))
                .unwrap_or("JavaScript exception");
            return Err(format!("browser: eval error: {desc}").into());
        }
        let remote = result.get("result").cloned().unwrap_or(Value::Null);
        if let Some(val) = remote.get("value") {
            Ok(val.clone())
        } else if remote.get("type").and_then(Value::as_str) == Some("undefined") {
            Ok(Value::Null)
        } else if let Some(desc) = remote.get("description") {
            Ok(desc.clone())
        } else {
            Ok(Value::Null)
        }
    }

    async fn screenshot_png(&mut self) -> crate::Result<Vec<u8>> {
        let (result, _) = self
            .send_cdp("Page.captureScreenshot", json!({ "format": "png" }), None)
            .await?;
        let b64 = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or("browser: screenshot returned no image data")?;
        base64_decode(b64).map_err(|e| format!("browser: invalid screenshot base64: {e}").into())
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_owned();
    out.push_str("\n...[truncated]");
    out
}

fn browser_command(bin: &Path, user_data_dir: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.arg("--headless")
        .arg("--disable-gpu")
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", user_data_dir.display()));
    if matches!(
        std::env::var("LYON_BROWSER_NO_SANDBOX").ok().as_deref(),
        Some("1" | "true" | "TRUE")
    ) {
        cmd.arg("--no-sandbox");
    }
    cmd.arg("about:blank");
    crate::platform::own_group(&mut cmd);
    cmd
}

fn create_private_profile_dir() -> crate::Result<PathBuf> {
    let seq = PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "lyon-browser-{}-{seq}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(path)
}

async fn read_devtools_endpoint(
    stderr: tokio::process::ChildStderr,
) -> crate::Result<(String, u16)> {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let deadline = Instant::now() + LAUNCH_TIMEOUT;

    let endpoint = loop {
        line.clear();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("browser: timed out waiting for DevTools endpoint".into());
        }
        let read = tokio::time::timeout(remaining, reader.read_line(&mut line))
            .await
            .map_err(|_| "browser: timed out waiting for DevTools endpoint")??;
        if read == 0 {
            return Err("browser: Chromium exited before exposing DevTools endpoint; check the browser installation and OS sandbox support".into());
        }
        if line.contains("No usable sandbox") {
            return Err("browser: OS sandbox unavailable. Set LYON_CHROME_BIN to a sandbox-enabled system browser; use web_fetch for public HTTPS text.".into());
        }
        if let Some(ep) = parse_devtools_listening_line(&line) {
            break ep;
        }
    };

    // Keep draining stderr in the background so Chromium never blocks on a full pipe.
    tokio::spawn(async move {
        let mut sink = [0u8; 1024];
        while let Ok(n) = reader.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
    });

    Ok(endpoint)
}

fn parse_devtools_listening_line(line: &str) -> Option<(String, u16)> {
    let marker = "DevTools listening on ";
    let idx = line.find(marker)?;
    let raw_url = line[idx + marker.len()..].trim();
    let parsed = Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.trim_matches(['[', ']']).to_owned();
    let port = parsed.port()?;
    Some((host, port))
}

async fn fetch_page_ws_url(host: &str, port: u16) -> crate::Result<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(body) = http_get_loopback(host, port, "/json/list").await
            && let Ok(targets) = serde_json::from_str::<Vec<Value>>(&body)
        {
            let page = targets
                .iter()
                .find(|t| {
                    t.get("type").and_then(Value::as_str) == Some("page")
                        && t.get("webSocketDebuggerUrl")
                            .and_then(Value::as_str)
                            .is_some()
                })
                .or_else(|| {
                    targets.iter().find(|t| {
                        t.get("webSocketDebuggerUrl")
                            .and_then(Value::as_str)
                            .is_some()
                    })
                });
            if let Some(ws_url) = page
                .and_then(|t| t.get("webSocketDebuggerUrl"))
                .and_then(Value::as_str)
            {
                return Ok(ws_url.to_owned());
            }
        }
        if Instant::now() >= deadline {
            return Err("browser: failed to discover DevTools page WebSocket target".into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn http_get_loopback(host: &str, port: u16, path: &str) -> crate::Result<String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect((host, port)).await?;
        let host_header = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let sep = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if raw.len() > HTTP_LIST_LIMIT {
                return Err("browser: /json/list response headers too large".into());
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Err("browser: malformed HTTP response from DevTools".into());
            }
            raw.extend_from_slice(&buf[..n]);
        };
        let headers = String::from_utf8_lossy(&raw[..sep]).to_ascii_lowercase();
        let body_start = sep + 4;
        if let Some(cl) = headers.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == "content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
        }) {
            if cl > HTTP_LIST_LIMIT {
                return Err("browser: /json/list response too large".into());
            }
            while raw.len() < body_start + cl {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let end = (body_start + cl).min(raw.len());
            return Ok(String::from_utf8(raw[body_start..end].to_vec())?);
        }
        if headers.contains("transfer-encoding: chunked") {
            while !raw[body_start..].windows(5).any(|w| w == b"0\r\n\r\n") {
                if raw.len() > HTTP_LIST_LIMIT {
                    return Err("browser: /json/list response too large".into());
                }
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let decoded = decode_chunked(&raw[body_start..])?;
            return Ok(String::from_utf8(decoded)?);
        }
        while raw.len() <= HTTP_LIST_LIMIT {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        Ok(String::from_utf8(raw[body_start..].to_vec())?)
    })
    .await
    .map_err(|_| -> Box<dyn std::error::Error + Send + Sync> {
        "browser: /json/list request timed out".into()
    })?
}

fn decode_chunked(mut data: &[u8]) -> crate::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = data.windows(2).position(|w| w == b"\r\n") else {
            return Err("browser: truncated chunked response".into());
        };
        let size_str = std::str::from_utf8(&data[..crlf])?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)?;
        data = &data[crlf + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err("browser: truncated chunk body".into());
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Binary discovery
// ---------------------------------------------------------------------------

/// Injectable discovery inputs; tests construct Windows layouts on any host without
/// touching the process environment.
#[derive(Default)]
struct DiscoveryInputs {
    env_bin: Option<PathBuf>,
    path_var: Option<OsString>,
    installed: Vec<PathBuf>,
    playwright_dirs: Vec<PathBuf>,
    windows: bool,
}

#[cfg(any(windows, test))]
fn windows_installed_candidates(
    program_files: Option<&Path>,
    program_files_x86: Option<&Path>,
    local_appdata: Option<&Path>,
) -> Vec<PathBuf> {
    let roots: Vec<&Path> = [program_files, program_files_x86, local_appdata]
        .into_iter()
        .flatten()
        .collect();
    let mut out = Vec::new();
    for root in &roots {
        out.push(root.join("Google/Chrome/Application/chrome.exe"));
    }
    for root in &roots {
        out.push(root.join("Microsoft/Edge/Application/msedge.exe"));
    }
    out
}

#[cfg(any(windows, test))]
fn discover_windows(
    env_bin: Option<PathBuf>,
    local_appdata: Option<&Path>,
    program_files: Option<&Path>,
    program_files_x86: Option<&Path>,
    path_var: Option<OsString>,
) -> Option<PathBuf> {
    let inputs = DiscoveryInputs {
        env_bin,
        path_var,
        installed: windows_installed_candidates(program_files, program_files_x86, local_appdata),
        playwright_dirs: local_appdata
            .map(|root| root.join("ms-playwright"))
            .into_iter()
            .collect(),
        windows: true,
    };
    discover_binary_from(&inputs)
}

pub(crate) fn discover_binary() -> Option<PathBuf> {
    let env_bin = std::env::var_os("LYON_CHROME_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let path_var = std::env::var_os("PATH");
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut inputs = DiscoveryInputs {
        env_bin,
        path_var,
        windows: cfg!(windows),
        ..DiscoveryInputs::default()
    };
    if cfg!(target_os = "macos") {
        inputs.installed.extend(
            [
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
            ]
            .map(PathBuf::from),
        );
    } else if cfg!(windows) {
        #[cfg(windows)]
        {
            let var = |name: &str| {
                std::env::var_os(name)
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
            };
            let pf = var("ProgramFiles");
            let pf86 = var("ProgramFiles(x86)");
            let local = var("LOCALAPPDATA");
            inputs.installed = windows_installed_candidates(
                pf.as_deref(),
                pf86.as_deref(),
                local.as_deref(),
            );
            inputs.playwright_dirs = local
                .map(|root| root.join("ms-playwright"))
                .into_iter()
                .collect();
        }
    } else {
        inputs.installed.extend(
            ["/usr/bin/chromium", "/usr/bin/google-chrome", "/snap/bin/chromium"]
                .map(PathBuf::from),
        );
    }
    if !cfg!(windows)
        && let Some(home) = home
    {
        inputs
            .playwright_dirs
            .push(home.join(".cache").join("ms-playwright"));
    }
    discover_binary_from(&inputs)
}

#[cfg_attr(not(test), allow(dead_code))]
fn discover_binary_with_platform(
    windows: bool,
    env_bin: Option<PathBuf>,
    home: Option<PathBuf>,
    path_var: Option<OsString>,
) -> Option<PathBuf> {
    let inputs = DiscoveryInputs {
        env_bin,
        path_var,
        playwright_dirs: (!windows)
            .then_some(home)
            .flatten()
            .map(|home| home.join(".cache").join("ms-playwright"))
            .into_iter()
            .collect(),
        windows,
        ..DiscoveryInputs::default()
    };
    discover_binary_from(&inputs)
}

fn discover_binary_from(inputs: &DiscoveryInputs) -> Option<PathBuf> {
    // An explicit override is a promise: an invalid path is rejected, never replaced by
    // a browser the user did not choose.
    if let Some(path) = &inputs.env_bin {
        return path.is_file().then(|| path.clone());
    }
    if let Some(path) = inputs.installed.iter().find(|path| path.is_file()) {
        return Some(path.clone());
    }
    let layouts: (&[&str], &[&str]) = if inputs.windows {
        (
            &[
                "chrome-headless-shell-win64/chrome-headless-shell.exe",
                "chrome-win/chrome-headless-shell.exe",
                "chrome-win/headless_shell.exe",
                "chrome-win64/chrome-headless-shell.exe",
            ],
            &["chrome-win64/chrome.exe", "chrome-win/chrome.exe"],
        )
    } else {
        (
            &["chrome-headless-shell-linux64/chrome-headless-shell"],
            &["chrome-linux64/chrome", "chrome-linux/chrome"],
        )
    };
    for base in &inputs.playwright_dirs {
        if let Some(found) =
            find_playwright_binary(base, "chromium_headless_shell-", layouts.0)
        {
            return Some(found);
        }
        if let Some(found) = find_playwright_binary(base, "chromium-", layouts.1) {
            return Some(found);
        }
    }
    if let Some(path_var) = &inputs.path_var {
        let names: &[&str] = if inputs.windows {
            &["chrome.exe", "msedge.exe", "chromium.exe"]
        } else {
            &["chromium", "chromium-browser", "google-chrome"]
        };
        for name in names {
            for dir in std::env::split_paths(path_var) {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn find_playwright_binary(base: &Path, dir_prefix: &str, rel_bins: &[&str]) -> Option<PathBuf> {
    let entries = std::fs::read_dir(base).ok()?;
    let revision = |name: &str| -> Option<u64> {
        let rest = name.strip_prefix(dir_prefix)?;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().ok()
    };
    let mut dirs: Vec<(u64, String, PathBuf)> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            let rev = revision(&name)?;
            Some((rev, name, path))
        })
        .collect();
    // Numeric revision order: 1000 is newer than 999, unlike lexical ordering.
    dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, dir) in dirs.into_iter().rev() {
        for rel_bin in rel_bins {
            let candidate = dir.join(rel_bin);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// URL validation & SSRF protection
// ---------------------------------------------------------------------------

pub(crate) fn allow_localhost_from_env() -> bool {
    std::env::var("LYON_BROWSER_ALLOW_LOCALHOST")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

pub(crate) fn validate_url_syntax(raw: &str, allow_localhost: bool) -> crate::Result<Url> {
    if raw.is_empty() || raw.len() > MAX_URL_LEN || raw.chars().any(char::is_control) {
        return Err("browser: invalid URL".into());
    }
    let url = Url::parse(raw).map_err(|_| "browser: invalid URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("browser: only http and https URLs are allowed".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("browser: URL must not contain credentials".into());
    }
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or("browser: invalid URL")?;
    if !allow_localhost {
        let trimmed = host.trim_matches(['[', ']']);
        if let Ok(ip) = trimmed.parse::<IpAddr>() {
            if !is_public_ip(ip) {
                return Err("browser: address is not public (set LYON_BROWSER_ALLOW_LOCALHOST=1 for local dev)".into());
            }
        } else {
            let lower = trimmed.to_ascii_lowercase();
            if lower == "localhost" || lower.ends_with(".localhost") {
                return Err("browser: address is not public (set LYON_BROWSER_ALLOW_LOCALHOST=1 for local dev)".into());
            }
        }
    }
    Ok(url)
}

pub(crate) async fn validate_url(raw: &str, allow_localhost: bool) -> crate::Result<Url> {
    let url = validate_url_syntax(raw, allow_localhost)?;
    if allow_localhost {
        return Ok(url);
    }
    let host = url
        .host_str()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .to_owned();
    if host.parse::<IpAddr>().is_ok() {
        return Ok(url);
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let resolved = tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host.as_str(), port)))
        .await
        .map_err(|_| "browser: DNS lookup timed out")?
        .map_err(|_| "browser: host not found")?;
    let mut saw_any = false;
    for addr in resolved {
        saw_any = true;
        if !is_public_ip(addr.ip()) {
            return Err("browser: address is not public (set LYON_BROWSER_ALLOW_LOCALHOST=1 for local dev)".into());
        }
    }
    if !saw_any {
        return Err("browser: host not found".into());
    }
    Ok(url)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4() {
                return is_public_v4(v4);
            }
            let s = ip.segments();
            if s[0] & 0xe000 != 0x2000 {
                return false;
            }
            match (s[0], s[1]) {
                (0x2001, 0x0000..=0x01ff) => false,
                (0x2001, 0x0db8) => false,
                (0x2002, _) => is_public_v4(Ipv4Addr::new(
                    (s[1] >> 8) as u8,
                    s[1] as u8,
                    (s[2] >> 8) as u8,
                    s[2] as u8,
                )),
                (0x3fff, 0x0000..=0x0fff) => false,
                _ => true,
            }
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 192 && o[1] == 0 && matches!(o[2], 0 | 2))
        || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || o[0] >= 240)
}

// ---------------------------------------------------------------------------
// Minimal pure-Rust RFC 6455 WebSocket client
// ---------------------------------------------------------------------------

struct WsClient {
    stream: TcpStream,
    read_buf: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WsFrame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

impl WsClient {
    async fn connect(ws_url: &str) -> crate::Result<Self> {
        let parsed = Url::parse(ws_url).map_err(|_| "browser: invalid WebSocket URL")?;
        if parsed.scheme() != "ws" {
            return Err("browser: expected ws:// DevTools URL".into());
        }
        let host = parsed
            .host_str()
            .ok_or("browser: missing WebSocket host")?
            .trim_matches(['[', ']'])
            .to_owned();
        let port = parsed.port().unwrap_or(80);
        let path = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_owned(),
        };

        let mut stream = TcpStream::connect((host.as_str(), port)).await?;
        let nonce = next_nonce_16();
        let key = base64_encode(&nonce);
        let host_header = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let mut read_buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = read_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if read_buf.len() > 64 * 1024 {
                return Err("browser: WebSocket handshake response too large".into());
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err("browser: WebSocket closed during handshake".into());
            }
            read_buf.extend_from_slice(&tmp[..n]);
        };

        let header_text = String::from_utf8_lossy(&read_buf[..header_end]).into_owned();
        read_buf.drain(..header_end + 4);

        let first_line = header_text.lines().next().unwrap_or("");
        if !first_line.contains(" 101 ") {
            return Err(format!("browser: WebSocket handshake failed: {first_line}").into());
        }
        let expected_accept = ws_accept_key(&key);
        let accept_ok = header_text.lines().any(|line| {
            line.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("sec-websocket-accept")
                    && v.trim() == expected_accept
            })
        });
        if !accept_ok {
            return Err("browser: invalid Sec-WebSocket-Accept header".into());
        }

        Ok(Self { stream, read_buf })
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> crate::Result<()> {
        let mask = next_mask_4();
        let frame = encode_ws_frame(opcode, payload, mask);
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }

    async fn send_text(&mut self, text: &str) -> crate::Result<()> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    async fn read_frame(&mut self) -> crate::Result<WsFrame> {
        let mut tmp = [0u8; 8192];
        loop {
            if let Some(frame) = decode_ws_frame(&mut self.read_buf)? {
                return Ok(frame);
            }
            let n = self.stream.read(&mut tmp).await?;
            if n == 0 {
                return Err("browser: WebSocket connection closed".into());
            }
            self.read_buf.extend_from_slice(&tmp[..n]);
        }
    }

    async fn recv_text(&mut self) -> crate::Result<String> {
        let mut assembled = Vec::new();
        let mut expecting_continuation = false;
        loop {
            let frame = self.read_frame().await?;
            match frame.opcode {
                0x9 => {
                    // Ping -> reply with Pong
                    self.send_frame(0xA, &frame.payload).await?;
                }
                0xA => {
                    // Pong -> ignore
                }
                0x8 => {
                    return Err("browser: WebSocket closed by Chromium".into());
                }
                0x1 => {
                    assembled.clear();
                    assembled.extend_from_slice(&frame.payload);
                    if frame.fin {
                        return Ok(String::from_utf8(assembled)?);
                    }
                    expecting_continuation = true;
                }
                0x0 if expecting_continuation => {
                    assembled.extend_from_slice(&frame.payload);
                    if frame.fin {
                        return Ok(String::from_utf8(assembled)?);
                    }
                }
                _ => {}
            }
        }
    }
}

pub(crate) fn ws_accept_key(sec_websocket_key: &str) -> String {
    let mut input = Vec::with_capacity(sec_websocket_key.len() + WS_GUID.len());
    input.extend_from_slice(sec_websocket_key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = sha1(&input);
    base64_encode(&digest)
}

pub(crate) fn encode_ws_frame(opcode: u8, payload: &[u8], mask_key: [u8; 4]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(14 + len);
    out.push(0x80 | (opcode & 0x0f)); // FIN=1
    if len < 126 {
        out.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask_key);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask_key[i & 3]);
    }
    out
}

pub(crate) fn decode_ws_frame(buf: &mut Vec<u8>) -> crate::Result<Option<WsFrame>> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = (buf[0] & 0x80) != 0;
    let opcode = buf[0] & 0x0f;
    let masked = (buf[1] & 0x80) != 0;
    let len_byte = buf[1] & 0x7f;

    let mut pos = 2usize;
    let payload_len: usize = match len_byte {
        0..=125 => len_byte as usize,
        126 => {
            if buf.len() < pos + 2 {
                return Ok(None);
            }
            let n = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
            pos += 2;
            n
        }
        127 => {
            if buf.len() < pos + 8 {
                return Ok(None);
            }
            let n = u64::from_be_bytes([
                buf[pos],
                buf[pos + 1],
                buf[pos + 2],
                buf[pos + 3],
                buf[pos + 4],
                buf[pos + 5],
                buf[pos + 6],
                buf[pos + 7],
            ]);
            pos += 8;
            usize::try_from(n).map_err(|_| "browser: WebSocket frame too large")?
        }
        _ => unreachable!(),
    };

    let mask_key = if masked {
        if buf.len() < pos + 4 {
            return Ok(None);
        }
        let k = [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]];
        pos += 4;
        Some(k)
    } else {
        None
    };

    let total = pos
        .checked_add(payload_len)
        .ok_or("browser: WebSocket frame length overflow")?;
    if buf.len() < total {
        return Ok(None);
    }

    let mut payload = buf[pos..total].to_vec();
    buf.drain(..total);
    if let Some(k) = mask_key {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= k[i & 3];
        }
    }
    Ok(Some(WsFrame {
        fin,
        opcode,
        payload,
    }))
}

fn next_mask_4() -> [u8; 4] {
    let seq = MASK_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos
        .wrapping_mul(6364136223846793005)
        .wrapping_add(seq ^ (std::process::id() as u64));
    (mixed as u32).to_be_bytes()
}

fn next_nonce_16() -> [u8; 16] {
    let a = next_mask_4();
    let b = next_mask_4();
    let c = next_mask_4();
    let d = next_mask_4();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3], c[0], c[1], c[2], c[3], d[0], d[1], d[2],
        d[3],
    ]
}

// ---------------------------------------------------------------------------
// Pure-Rust SHA-1 (RFC 3174) & Base64 (RFC 4648)
// ---------------------------------------------------------------------------

pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *word = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub(crate) fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length");
    }
    let val = |b: u8| -> Result<u8, &'static str> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 character"),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let last = idx + 1 == bytes.len() / 4;
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 && !pad3) || (pad3 && !last) {
            return Err("invalid base64 padding");
        }
        out.push((a << 2) | (b >> 4));
        if !pad2 {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if !pad3 {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn hanging_cdp_ws_url() -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut tmp).await.unwrap();
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let request = String::from_utf8_lossy(&buf);
            let key = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim().to_owned())
                })
                .unwrap();
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                ws_accept_key(&key)
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            let mut sink = [0u8; 1024];
            while let Ok(n) = stream.read(&mut sink).await {
                if n == 0 {
                    break;
                }
            }
        });
        format!("ws://{addr}/devtools/page/test")
    }

    fn idle_child() -> Child {
        let mut cmd;
        #[cfg(windows)]
        {
            cmd = Command::new("cmd");
            cmd.args(["/C", "ping -n 31 127.0.0.1 > NUL"]);
        }
        #[cfg(not(windows))]
        {
            cmd = Command::new("sleep");
            cmd.arg("30");
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::platform::own_group(&mut cmd);
        cmd.kill_on_drop(true).spawn().unwrap()
    }

    #[tokio::test]
    async fn cdp_timeout_marks_session_broken() {
        let ws_url = hanging_cdp_ws_url().await;
        let ws = WsClient::connect(&ws_url).await.unwrap();
        let user_data_dir = std::env::temp_dir().join(format!(
            "lyon-browser-timeout-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&user_data_dir).unwrap();
        let mut session = BrowserSession {
            _process: BrowserProcess::new(idle_child(), user_data_dir).unwrap(),
            ws,
            next_id: 1,
            page_enabled: false,
            broken: false,
        };
        let result = session
            .send_cdp_with_timeout(
                "Runtime.evaluate",
                json!({}),
                None,
                Duration::from_millis(150),
            )
            .await;
        assert!(
            result.unwrap_err().to_string().contains("timed out"),
            "expected a CDP timeout"
        );
        assert!(
            session.broken,
            "CDP timeout must mark the session broken"
        );
        drop(session);
    }

    #[cfg(target_os = "linux")]
    fn process_running(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let state = stat
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.trim_start().chars().next());
                !matches!(state, Some('Z') | Some('X'))
            }
            Err(_) => false,
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancel_during_launch_cleans_profile_and_process_group() {
        use std::os::unix::fs::PermissionsExt;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (handshake_tx, handshake_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = format!(
                r#"[{{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/test"}}]"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            drop(stream);
            let (mut ws_stream, _) = listener.accept().await.unwrap();
            let _ = handshake_tx.send(());
            let mut sink = [0u8; 1024];
            while let Ok(n) = ws_stream.read(&mut sink).await {
                if n == 0 {
                    break;
                }
            }
        });

        let base = std::env::temp_dir().join(format!(
            "lyon-browser-cancel-test-{}-{}",
            std::process::id(),
            PROFILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let script_path = base.join("fake-chromium");
        let profile_path_file = base.join("profile.path");
        let grandchild_pid_file = base.join("grandchild.pid");
        let child_pid_file = base.join("child.pid");
        std::fs::write(
            &script_path,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\necho $$ > '{}'\nfor arg in \"$@\"; do\n  case \"$arg\" in --user-data-dir=*) printf '%s' \"${{arg#--user-data-dir=}}\" > '{}' ;; esac\ndone\necho 'DevTools listening on ws://127.0.0.1:{}/devtools/browser/test' >&2\nwait\n",
                grandchild_pid_file.display(),
                child_pid_file.display(),
                profile_path_file.display(),
                port,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handle = tokio::spawn(BrowserSession::launch_with_bin(script_path));
        let deadline = Instant::now() + Duration::from_secs(3);
        let (profile_dir, grandchild_pid) = loop {
            let profile = std::fs::read_to_string(&profile_path_file)
                .ok()
                .map(|s| PathBuf::from(s.trim()));
            let grandchild = std::fs::read_to_string(&grandchild_pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok());
            if let (Some(profile), Some(grandchild)) = (profile, grandchild) {
                break (profile, grandchild);
            }
            assert!(Instant::now() < deadline, "fake Chromium did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        tokio::time::timeout(Duration::from_secs(3), handshake_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(profile_dir.exists());
        assert!(process_running(grandchild_pid));

        handle.abort();
        let _ = handle.await;

        let deadline = Instant::now() + Duration::from_secs(2);
        while (profile_dir.exists() || process_running(grandchild_pid))
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let profile_removed = !profile_dir.exists();
        let grandchild_running = process_running(grandchild_pid);
        if grandchild_running {
            unsafe {
                libc::kill(grandchild_pid, libc::SIGKILL);
            }
        }
        let _ = std::fs::remove_dir_all(&profile_dir);
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            profile_removed,
            "profile directory leaked after cancelling launch"
        );
        assert!(
            !grandchild_running,
            "process group survived cancelling launch"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn drop_kills_process_group_and_removes_profile() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "lyon-browser-drop-test-{}-{}",
            std::process::id(),
            PROFILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        let profile_dir = base.join("profile");
        std::fs::create_dir_all(&profile_dir).unwrap();
        std::fs::write(profile_dir.join("marker"), b"x").unwrap();
        let script_path = base.join("fake-chromium");
        let grandchild_pid_path = base.join("grandchild.pid");
        let child_pid_path = base.join("child.pid");
        std::fs::write(
            &script_path,
            "#!/bin/sh\nsleep 30 &\necho $! > \"$LYON_TEST_GRANDCHILD_PID\"\necho $$ > \"$LYON_TEST_CHILD_PID\"\nwait\n",
        )
        .unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cmd = browser_command(&script_path, &profile_dir);
        cmd.env("LYON_TEST_GRANDCHILD_PID", &grandchild_pid_path)
            .env("LYON_TEST_CHILD_PID", &child_pid_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = cmd.spawn().unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let (grandchild_pid, child_pid) = loop {
            let grandchild = std::fs::read_to_string(&grandchild_pid_path)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok());
            let direct = std::fs::read_to_string(&child_pid_path)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok());
            if let (Some(grandchild), Some(direct)) = (grandchild, direct) {
                break (grandchild, direct);
            }
            assert!(
                Instant::now() < deadline,
                "fake Chromium did not write its pid files"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(Some(child_pid), child.id().map(|pid| pid as i32));
        assert!(process_running(grandchild_pid));

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = TcpStream::connect(addr).await.unwrap();
        let session = BrowserSession {
            _process: BrowserProcess::new(child, profile_dir.clone()).unwrap(),
            ws: WsClient {
                stream,
                read_buf: Vec::new(),
            },
            next_id: 1,
            page_enabled: false,
            broken: false,
        };
        drop(session);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut running = process_running(grandchild_pid);
        while running && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
            running = process_running(grandchild_pid);
        }
        let profile_removed = !profile_dir.exists();
        if running {
            unsafe {
                libc::kill(grandchild_pid, libc::SIGKILL);
            }
        }
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            !running,
            "grandchild in the browser process group survived Drop"
        );
        assert!(
            profile_removed,
            "profile directory was not removed on Drop"
        );
    }

    #[tokio::test]
    #[ignore = "requires a launchable Chromium"]
    async fn click_requires_a_hit_and_sends_trusted_mouse_events() {
        let browser = super::Browser::new();
        browser.eval(r#"
            document.body.innerHTML = `
                <button id=hidden hidden>hidden</button>
                <div style="opacity:0"><button id=transparent>transparent</button></div>
                <button id=disabled disabled>disabled</button>
                <button id=aria aria-disabled=true>disabled</button>
                <button id=none style="pointer-events:none">none</button>
                <div style="position:relative">
                    <button id=covered>covered</button><div style="position:absolute;inset:0"></div>
                </div>
                <div style="height:200vh"></div>
                <button id=go><span>Go</span></button>`;
            window.eventsSeen = [];
            for (const type of ['mousedown', 'mouseup', 'click']) {
                document.addEventListener(type, e => eventsSeen.push([e.type, e.isTrusted, e.target.tagName]));
            }
        "#).await.unwrap();
        for selector in ["#missing", "#hidden", "#transparent", "#disabled", "#aria", "#none", "#covered", "#go"] {
            let result = browser.click(selector).await.unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&result).unwrap(),
                serde_json::json!({"found": selector == "#go", "selector": selector})
            );
        }
        assert_eq!(
            browser.eval("window.eventsSeen").await.unwrap(),
            r#"[["mousedown",true,"SPAN"],["mouseup",true,"SPAN"],["click",true,"SPAN"]]"#
        );
    }

    #[test]
    fn url_validation_blocks_private_and_non_http_unless_allowed() {
        // Allowed public http/https
        assert!(validate_url_syntax("https://example.com/path", false).is_ok());
        assert!(validate_url_syntax("http://93.184.216.34/", false).is_ok());

        // Blocked schemes
        assert!(validate_url_syntax("file:///etc/passwd", false).is_err());
        assert!(validate_url_syntax("javascript:alert(1)", false).is_err());
        assert!(validate_url_syntax("data:text/html,hi", false).is_err());
        assert!(validate_url_syntax("ftp://example.com", false).is_err());

        // Blocked credentials
        assert!(validate_url_syntax("https://user:pass@example.com/", false).is_err());

        // Blocked loopback & private IPs when allow_localhost == false
        for blocked in [
            "http://127.0.0.1:8080/",
            "http://localhost:3000/",
            "http://sub.localhost/",
            "http://[::1]:8080/",
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0/",
        ] {
            assert!(
                validate_url_syntax(blocked, false).is_err(),
                "expected {blocked} to be blocked"
            );
        }

        // Allowed when allow_localhost == true
        assert!(validate_url_syntax("http://127.0.0.1:8080/", true).is_ok());
        assert!(validate_url_syntax("http://localhost:3000/", true).is_ok());
        assert!(validate_url_syntax("http://[::1]:8080/", true).is_ok());
        // Still blocks non-http(s) even when allow_localhost == true
        assert!(validate_url_syntax("file:///etc/passwd", true).is_err());
    }

    #[test]
    fn rfc6455_websocket_handshake_and_frame_roundtrip() {
        // Official RFC 6455 §1.3 handshake vector
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );

        // Small frame (<126 bytes)
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let mut buf = encode_ws_frame(0x1, b"Hello, CDP!", mask);
        let frame = decode_ws_frame(&mut buf).unwrap().unwrap();
        assert!(buf.is_empty());
        assert!(frame.fin);
        assert_eq!(frame.opcode, 0x1);
        assert_eq!(frame.payload, b"Hello, CDP!");

        // Medium frame (16-bit length, >= 126 bytes)
        let medium = vec![b'A'; 300];
        let mut buf = encode_ws_frame(0x1, &medium, [1, 2, 3, 4]);
        // Partial buffer returns Ok(None)
        let mut partial = buf[..10].to_vec();
        assert!(decode_ws_frame(&mut partial).unwrap().is_none());
        let frame = decode_ws_frame(&mut buf).unwrap().unwrap();
        assert_eq!(frame.payload, medium);

        // Large frame (64-bit length, > 65535 bytes)
        let large = vec![b'Z'; 70_000];
        let mut buf = encode_ws_frame(0x1, &large, [9, 8, 7, 6]);
        let frame = decode_ws_frame(&mut buf).unwrap().unwrap();
        assert_eq!(frame.payload, large);

        // Base64 roundtrip
        let sample = b"\x89PNG\r\n\x1a\n\x00\x01\x02\xff";
        assert_eq!(base64_decode(&base64_encode(sample)).unwrap(), sample);
    }

    #[test]
    fn binary_discovery_prefers_env_then_playwright_then_path() {
        let base = std::env::temp_dir().join(format!(
            "lyon-browser-discover-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let fake_home = base.join("home");
        let fake_path_dir = base.join("bin");
        let env_bin = base.join("custom-chrome");
        let headless_old = fake_home.join(
            ".cache/ms-playwright/chromium_headless_shell-1200/chrome-headless-shell-linux64/chrome-headless-shell",
        );
        let headless_new = fake_home.join(
            ".cache/ms-playwright/chromium_headless_shell-1259/chrome-headless-shell-linux64/chrome-headless-shell",
        );
        let full_chrome = fake_home.join(
            ".cache/ms-playwright/chromium-1259/chrome-linux64/chrome",
        );
        let path_chrome = fake_path_dir.join("chromium");

        for p in [&env_bin, &headless_old, &headless_new, &full_chrome, &path_chrome] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"#!/bin/sh\n").unwrap();
        }

        // 1. LYON_CHROME_BIN wins
        assert_eq!(
            discover_binary_with_platform(
                false,
                Some(env_bin.clone()),
                Some(fake_home.clone()),
                Some(fake_path_dir.as_os_str().to_owned())
            ),
            Some(env_bin)
        );

        // 2. Latest playwright headless_shell wins over older & full chrome & PATH
        assert_eq!(
            discover_binary_with_platform(
                false,
                None,
                Some(fake_home.clone()),
                Some(fake_path_dir.as_os_str().to_owned())
            ),
            Some(headless_new.clone())
        );

        // 3. Removing headless_shell falls back to playwright full chromium
        std::fs::remove_file(&headless_old).unwrap();
        std::fs::remove_file(&headless_new).unwrap();
        assert_eq!(
            discover_binary_with_platform(
                false,
                None,
                Some(fake_home.clone()),
                Some(fake_path_dir.as_os_str().to_owned())
            ),
            Some(full_chrome.clone())
        );

        // 4. Removing playwright falls back to PATH
        std::fs::remove_file(&full_chrome).unwrap();
        assert_eq!(
            discover_binary_with_platform(
                false,
                None,
                Some(fake_home),
                Some(fake_path_dir.as_os_str().to_owned())
            ),
            Some(path_chrome)
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    fn touch(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"exe").unwrap();
    }

    #[test]
    fn windows_discovery_ranks_revisions_and_skips_bad_candidates() {
        let base = std::env::temp_dir().join(format!(
            "lyon-win-discover-{}-",
            std::process::id()
        ))
        .join("用户 Local App");
        let _ = std::fs::remove_dir_all(&base);
        let local = base.join("LocalAppData");
        let pf = base.join("Program Files");
        let pw = local.join("ms-playwright");
        let old_full = pw.join("chromium-999/chrome-win/chrome.exe");
        let new_full = pw.join("chromium-1000/chrome-win64/chrome.exe");
        touch(&old_full);
        touch(&new_full);
        assert_eq!(
            discover_windows(None, Some(&local), Some(&pf), None, None),
            Some(new_full.clone()),
            "numeric 1000 must beat 999"
        );

        // A non-file newer candidate is skipped.
        std::fs::create_dir_all(pw.join("chromium-2000/chrome-win64/chrome.exe")).unwrap();
        assert_eq!(
            discover_windows(None, Some(&local), Some(&pf), None, None),
            Some(new_full.clone())
        );

        // Legacy and current headless-shell layouts take precedence over full chromium.
        let legacy = pw.join("chromium_headless_shell-50/chrome-win/headless_shell.exe");
        touch(&legacy);
        assert_eq!(
            discover_windows(None, Some(&local), Some(&pf), None, None),
            Some(legacy)
        );
        let current = pw.join(
            "chromium_headless_shell-1000/chrome-headless-shell-win64/chrome-headless-shell.exe",
        );
        touch(&current);
        assert_eq!(
            discover_windows(None, Some(&local), Some(&pf), None, None),
            Some(current)
        );

        // Installed browser beats Playwright; an invalid explicit override beats neither.
        let installed = pf.join("Google/Chrome/Application/chrome.exe");
        touch(&installed);
        assert_eq!(
            discover_windows(None, Some(&local), Some(&pf), None, None),
            Some(installed.clone())
        );
        assert_eq!(
            discover_windows(
                Some(base.join("missing.exe")),
                Some(&local),
                Some(&pf),
                None,
                None
            ),
            None
        );
        assert_eq!(
            discover_windows(
                Some(installed.clone()),
                Some(&local),
                Some(&pf),
                None,
                None
            ),
            Some(installed)
        );

        // PATH-only Edge and missing HOME.
        let path_dir = base.join("path dir");
        let edge = path_dir.join("msedge.exe");
        touch(&edge);
        let path_var = std::env::join_paths([&path_dir]).unwrap();
        assert_eq!(
            discover_windows(None, None, None, None, Some(path_var.clone())),
            Some(edge.clone())
        );
        assert_eq!(
            discover_binary_with_platform(false, None, None, Some(path_var.clone())),
            None,
            "Linux PATH lookup does not treat msedge.exe as a Linux browser"
        );
        assert_eq!(
            discover_binary_with_platform(true, None, None, Some(path_var)),
            Some(edge),
            "Windows PATH lookup accepts msedge.exe"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn profile_removal_retries_and_reports_exhaustion() {
        let base = std::env::temp_dir().join(format!("lyon-profile-remove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let profile = base.join("profile");
        let unrelated = base.join("unrelated");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(profile.join("Cookies"), b"x").unwrap();
        std::fs::write(unrelated.join("keep"), b"y").unwrap();
        let mut calls = 0;
        remove_profile_dir_with(&profile, 4, Duration::ZERO, |path| {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from_raw_os_error(32))
            } else {
                std::fs::remove_dir_all(path)
            }
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert!(!profile.exists());
        assert!(unrelated.join("keep").exists());

        std::fs::create_dir_all(&profile).unwrap();
        let mut persistent_calls = 0;
        let error = remove_profile_dir_with(&profile, 3, Duration::ZERO, |_| {
            persistent_calls += 1;
            Err(std::io::Error::from_raw_os_error(5))
        })
        .unwrap_err();
        assert_eq!(persistent_calls, 3);
        assert_eq!(error.raw_os_error(), Some(5));
        assert!(profile.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}

fn loaded_document(nav: &Value, frame: &Value, state: &Value) -> bool {
    state == "complete" && ["frameId", "loaderId"].iter().all(|key| {
        let field = if *key == "frameId" { "id" } else { *key };
        nav[*key].as_str().is_some_and(|id| !id.is_empty() && frame[field] == id)
    })
}

#[test]
fn only_accept_complete_current_navigation() {
    let nav = json!({"frameId":"f","loaderId":"new"});
    let frame = json!({"id":"f","loaderId":"new"});
    assert!(loaded_document(&nav, &frame, &json!("complete")));
    assert!(!loaded_document(&nav, &frame, &json!("interactive")));
    assert!(!loaded_document(&nav, &json!({"id":"f","loaderId":"old"}), &json!("complete")));
}
