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
include!("browser/ws.rs");

#[cfg(test)]
#[path = "browser/tests/mod.rs"]
mod tests;
