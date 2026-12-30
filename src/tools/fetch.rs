use super::*;

#[cfg(windows)]
pub(crate) fn decode_windows_code_page(code_page: u32, strict: bool, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    if strict && code_page == CP_GBK && !valid_gbk(bytes) {
        return None;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            multi_byte_str: *const u8,
            multi_byte_len: i32,
            wide_char_str: *mut u16,
            wide_char_len: i32,
        ) -> i32;
    }
    let flags = conversion_flags(code_page, strict);
    let len = i32::try_from(bytes.len()).ok()?;
    let needed = unsafe {
        MultiByteToWideChar(code_page, flags, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    let written = unsafe {
        MultiByteToWideChar(code_page, flags, bytes.as_ptr(), len, wide.as_mut_ptr(), needed)
    };
    if written <= 0 {
        return None;
    }
    wide.truncate(written as usize);
    let text = if strict {
        String::from_utf16(&wide).ok()?
    } else {
        String::from_utf16_lossy(&wide)
    };
    if strict && text.contains('\u{FFFD}') {
        return None;
    }
    Some(text)
}

pub(crate) fn append_tail(tail: &mut VecDeque<u8>, chunk: &[u8], limit: usize) {
    if chunk.len() >= limit {
        tail.clear();
        tail.extend(&chunk[chunk.len() - limit..]);
        return;
    }
    let excess = (tail.len() + chunk.len()).saturating_sub(limit);
    if excess > 0 {
        tail.drain(..excess);
    }
    tail.extend(chunk);
}

pub(crate) fn open_skills_roots(paths: Vec<PathBuf>) -> Vec<(PathBuf, Arc<Dir>)> {
    let mut roots = Vec::new();
    for p in paths {
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Ok(canonical) = p.canonicalize() else {
            continue;
        };
        if roots.iter().any(|(existing, _)| *existing == canonical) {
            continue;
        }
        if let Ok(dir) = platform::open_absolute_dir(&canonical) {
            roots.push((canonical, Arc::new(dir)));
        }
    }
    roots
}

pub(crate) fn strip_skills_prefix<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    if let Ok(rest) = path.strip_prefix(root) {
        return Some(rest);
    }
    let plain_root = platform::display_path(root);
    path.strip_prefix(Path::new(&plain_root)).ok()
}

impl Tools {
    pub(crate) async fn browser_call(&self, args: &Value) -> crate::Result<String> {
        let action = args["action"].as_str().unwrap_or("");
        match action {
            "navigate" => self.browser.navigate(args["url"].as_str().unwrap()).await,
            "text" => {
                self.browser
                    .text(args.get("selector").and_then(Value::as_str))
                    .await
            }
            "click" => self.browser.click(args["selector"].as_str().unwrap()).await,
            "type" => {
                self.browser
                    .type_text(
                        args["selector"].as_str().unwrap(),
                        args["text"].as_str().unwrap(),
                    )
                    .await
            }
            "eval" => self.browser.eval(args["js"].as_str().unwrap()).await,
            "screenshot" => {
                if !self.write || self.sandbox == SandboxPolicy::ReadOnly {
                    return Err("tool permission denied".into());
                }
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("screenshot.png");
                // Query the live page, not a model-supplied asset list. Return only a
                // boolean, never resource URLs (which may contain signed parameters).
                let resource_state = self.browser.eval(r#"(() => {
                    const test = /(?:fixture|mock|test[-_]?floor|test[-_]?scene|harness|sandbox|placeholder|\/tests?\/|debug=)/i;
                    const visual = /\.(?:png|jpe?g|webp|gif|svg|avif|glb|gltf|ktx2?)$/i;
                    const auxiliary = /\.(?:woff2?|atlas|css)$/i;
                    // A failed resource lookup is not proof of a self-contained page.
                    const local = (location.protocol === 'file:' && !location.hostname) ||
                        ['127.0.0.1', 'localhost', '[::1]'].includes(location.hostname);
                    const entries = performance.getEntriesByType('resource');
                    if (local && !test.test(location.href) && entries.every(r => r.name.startsWith('data:') || r.name.startsWith('blob:')) &&
                        !document.querySelector('iframe,object,embed,link[href],script[src]') &&
                        Array.from(document.images).every(i => i.complete && i.naturalWidth > 0 && /^(data|blob):/.test(i.currentSrc))) return 2;
                    let loaded = false;
                    for (const r of entries) {
                        const path = r.name.split(/[?#]/, 1)[0];
                        const isVisual = visual.test(path);
                        if (!isVisual && !auxiliary.test(path)) continue;
                        if (test.test(r.name) || r.responseStatus >= 400) return false;
                        if (isVisual && r.responseStatus >= 200 && r.responseStatus < 300 &&
                            r.decodedBodySize > 0) loaded = true;
                    }
                    return loaded && !test.test(location.href) && Array.from(document.images).every(i =>
                        !i.getClientRects().length || (i.complete && i.naturalWidth > 0 && i.naturalHeight > 0));
                })()"#).await.unwrap_or_default();
                let resources = resource_state == "true";
                let inline = resource_state == "2";
                let png = self.browser.screenshot_png().await?;
                let bytes = png.len();
                let (dir, name) = self.parent(path, true, false)?;
                let _lock = dir.lock()?;
                let mode = dir.open_file(&name)?.map(|(_, mode)| mode);
                dir.write(&name, &png, mode)?;
                use sha2::{Digest, Sha256};
                let digest = Sha256::digest(&png);
                Ok(format!("Screenshot saved to {path} ({bytes} bytes) inline={inline} production={resources} sha256={digest:x}"))
            }
            _ => Err("browser: unknown action".into()),
        }
    }

    /// Fetches a public HTTPS page: the host is resolved here, filtered, and pinned so the
    /// connection cannot be re-resolved to a private address.
    pub(crate) async fn web_fetch(&self, args: &Value) -> crate::Result<String> {
        let url = web_url(args["url"].as_str().unwrap_or(""))?;
        let max_chars = args["max_chars"]
            .as_u64()
            .unwrap_or(WEB_DEFAULT_CHARS as u64) as usize;
        let client = Self::pinned_client(&url).await?;
        fetch_pinned(client, url, max_chars).await
    }

    pub(crate) async fn pinned_client(url: &Url) -> crate::Result<Client> {
        let host = url
            .host_str()
            .unwrap_or("")
            .trim_matches(['[', ']'])
            .to_owned();
        let port = url.port_or_known_default().unwrap_or(443);
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(WEB_TIMEOUT)
            .timeout(WEB_TIMEOUT);
        match host.parse::<IpAddr>() {
            Ok(ip) => {
                if !is_public(ip) {
                    return Err("web_fetch: address is not public".into());
                }
            }
            Err(_) => {
                let resolved = tokio::time::timeout(
                    WEB_TIMEOUT,
                    tokio::net::lookup_host((host.as_str(), port)),
                )
                .await
                .map_err(|_| "web_fetch: DNS lookup timed out")?
                .map_err(|_| "web_fetch: host not found")?;
                let addrs: Vec<SocketAddr> = resolved.filter(|addr| is_public(addr.ip())).collect();
                if addrs.is_empty() {
                    return Err("web_fetch: address is not public".into());
                }
                builder = builder.resolve_to_addrs(&host, &addrs);
            }
        }
        builder
            .build()
            .map_err(|_| "web_fetch: request failed".into())
    }
}

/// Accepts only `https` URLs without credentials or control characters.
pub(crate) fn web_url(raw: &str) -> crate::Result<Url> {
    if raw.len() > WEB_URL_LIMIT || raw.chars().any(char::is_control) {
        return Err("web_fetch: invalid URL".into());
    }
    let url = Url::parse(raw).map_err(|_| "web_fetch: invalid URL")?;
    if url.scheme() != "https" {
        return Err("web_fetch: only https URLs are allowed".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("web_fetch: URL must not contain credentials".into());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("web_fetch: invalid URL".into());
    }
    Ok(url)
}

/// False for every address that is not globally reachable unicast: the local machine, private
/// and special-purpose networks, and the IPv6 forms that embed or translate such an IPv4
/// address (mapped, compatible, 6to4, NAT64). Only `2000::/3` counts as global IPv6.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            // `::ffff:a.b.c.d` (mapped) and `::a.b.c.d` (the deprecated compatible form).
            if let Some(v4) = ip.to_ipv4() {
                return is_public_v4(v4);
            }
            let s = ip.segments();
            if s[0] & 0xe000 != 0x2000 {
                return false;
            }
            match (s[0], s[1]) {
                (0x2001, 0x0000..=0x01ff) => false, // IETF protocol assignments, Teredo included
                (0x2001, 0x0db8) => false,          // documentation
                (0x2002, _) => is_public_v4(Ipv4Addr::new(
                    (s[1] >> 8) as u8,
                    s[1] as u8,
                    (s[2] >> 8) as u8,
                    s[2] as u8,
                )), // 6to4 carries the IPv4 address
                (0x3fff, 0x0000..=0x0fff) => false, // documentation (RFC 9637)
                _ => true,
            }
        }
    }
}

pub(crate) fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || o[0] == 0 // "this network"
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // shared address space (CGNAT)
        || (o[0] == 192 && o[1] == 0 && matches!(o[2], 0 | 2)) // IETF assignments, TEST-NET-1
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 6to4 relay anycast, deprecated
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // TEST-NET-2
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // TEST-NET-3
        || o[0] >= 240) // reserved
}

/// What the approval prompt and the tool line show for a `web_fetch`: scheme, host, port
/// and path. The query, where signatures and tokens travel, and the fragment are left out,
/// and a credential-shaped token in the path is redacted. The raw URL is never displayed.
pub(crate) fn web_summary(url: &Url) -> String {
    let mut out = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
    if let Some(port) = url.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(url.path());
    if url.query().is_some() {
        out.push_str("?…");
    }
    crate::progress::redact_shapes(&out)
}

/// The summary for a URL that passes the gate, otherwise the gate's reason.
pub(crate) fn web_label(raw: &str) -> String {
    match web_url(raw) {
        Ok(url) => web_summary(&url),
        Err(reason) => reason
            .to_string()
            .split_once(": ")
            .map_or_else(|| reason.to_string(), |(_, why)| why.to_owned()),
    }
}

/// Performs one request with a client whose resolver is already pinned and turns the body
/// into bounded plain text; the body of an error status is never read.
pub(crate) async fn fetch_pinned(
    client: Client,
    url: Url,
    max_chars: usize,
) -> crate::Result<String> {
    let response = match client.get(url).send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            return Err("web_fetch: timed out (15s)".into());
        }
        Err(_) => return Err("web_fetch: request failed".into()),
    };
    if !response.status().is_success() {
        return Err(format!("web_fetch: HTTP status {}", response.status().as_u16()).into());
    }
    let kind = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let html = matches!(kind.as_str(), "text/html" | "application/xhtml+xml");
    let textual = html
        || kind.starts_with("text/")
        || matches!(
            kind.as_str(),
            "application/json" | "application/xml" | "application/javascript"
        )
        || kind.ends_with("+json")
        || kind.ends_with("+xml");
    if !textual {
        return Err("web_fetch: unsupported content type".into());
    }
    let body = web_body(response).await?;
    let text = String::from_utf8_lossy(&body);
    let text = if html {
        html_to_text(&text)
    } else {
        tidy_text(&text)
    };
    // A page may print somebody's key; it is not passed on to the model, the screen or the store.
    Ok(clip_chars(
        &crate::progress::redact_shapes(&text),
        max_chars,
    ))
}

pub(crate) async fn web_body(response: reqwest::Response) -> crate::Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "web_fetch: response interrupted")?;
        if chunk.len() > WEB_BODY - body.len() {
            return Err("web_fetch: response exceeds 512 KiB".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The tag that starts at `<`: its name, whether it closes (`</`), and the index just past
/// its `>` (the whole input when the `>` is missing). A quoted attribute value may hold `<`
/// and `>`. The name runs to the first byte that is neither a letter, a digit, `-` nor `_`,
/// so `</script-foo>` and `<script_widget>` are not the `script` element. `delimited` records
/// whether that byte is whitespace, `/` or `>`; callers matching a name must require it.
pub(crate) struct Tag<'a> {
    pub(crate) name: &'a str,
    pub(crate) closing: bool,
    pub(crate) end: usize,
    pub(crate) delimited: bool,
}

/// `tail` must start with `<`; `None` when this `<` is literal text (`a < b`).
pub(crate) fn tag_at(tail: &str) -> Option<Tag<'_>> {
    let bytes = tail.as_bytes();
    let second = *bytes.get(1)?;
    if !(second.is_ascii_alphabetic() || matches!(second, b'/' | b'!' | b'?')) {
        return None;
    }
    let closing = second == b'/';
    let start = usize::from(closing) + 1;
    let name_end = bytes[start..]
        .iter()
        .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        .map_or(bytes.len(), |at| start + at);
    let mut quote = 0u8;
    let end = bytes[start..]
        .iter()
        .position(|&b| {
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
                false
            } else if matches!(b, b'"' | b'\'') {
                quote = b;
                false
            } else {
                b == b'>'
            }
        })
        .map_or(bytes.len(), |at| start + at + 1);
    let delimited = bytes
        .get(name_end)
        .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'));
    Some(Tag {
        name: &tail[start..name_end],
        closing,
        end,
        delimited,
    })
}

/// Where a comment starting at `<!--` ends: just past its `-->`, or past the `>` of an empty
/// comment closed abruptly (`<!-->` or `<!--->`); the whole input when it never closes.
/// `None` when `html` does not start with `<!--`.
pub(crate) fn comment_end(html: &str) -> Option<&str> {
    let rest = html.strip_prefix("<!--")?;
    if let Some(after) = rest.strip_prefix("->").or_else(|| rest.strip_prefix('>')) {
        return Some(after);
    }
    Some(rest.find("-->").map_or("", |end| &rest[end + 3..]))
}

/// Where a `<script>` or `<style>` block ends given the input after its opening tag: just
/// past the `>` of its own end tag (`</name` followed by whitespace, `/` or `>`), the whole
/// input when the `>` is missing, or `None` when the block is never closed. A quoted
/// attribute value on the end tag may hold `>`; the tag ends after its real `>`. The name is
/// compared bytewise, so a `</` followed by a multi-byte character is only a candidate that
/// does not match, not the end of the scan.
pub(crate) fn raw_end<'a>(rest: &'a str, name: &str) -> Option<&'a str> {
    let mut scan = rest;
    while let Some(at) = scan.find("</") {
        let tail = &scan[at..];
        // Too short to hold any close tag from here on. The slice behind the name is a
        // char boundary only once the ASCII name has matched, so it is checked second.
        let after = tail.as_bytes()[2..].get(..name.len())?;
        if after.eq_ignore_ascii_case(name.as_bytes())
            && tail[2 + name.len()..]
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
        {
            // The name is matched first, at a bounded cost per candidate, so the
            // quote-aware scan of the tag runs once and the block scan stays linear.
            return tag_at(tail).map(|tag| &tail[tag.end..]);
        }
        scan = &tail[2..];
    }
    None
}

/// Whether dropping this tag leaves a line break: closing block elements and `<br>`.
pub(crate) fn block_break(tag: &Tag<'_>) -> bool {
    if tag.closing {
        ["p", "div", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6"]
            .iter()
            .any(|name| tag.name.eq_ignore_ascii_case(name))
    } else {
        tag.name.eq_ignore_ascii_case("br")
    }
}

pub(crate) fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some('\u{a0}'),
        _ if name.starts_with("#x") || name.starts_with("#X") => {
            u32::from_str_radix(&name[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        _ if name.starts_with('#') => name[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

/// Decodes the handful of entities that matter; an unknown or invalid one stays literal.
/// The lookahead for `;` is bounded to the longest entity, so a page of bare `&` is linear.
pub(crate) fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        let (before, tail) = rest.split_at(at);
        out.push_str(before);
        let decoded = tail.as_bytes()[1..]
            .iter()
            .take(13)
            .position(|&b| b == b';')
            .and_then(|end| decode_entity(&tail[1..1 + end]).map(|char| (char, end + 2)));
        match decoded {
            Some((char, consumed)) => {
                out.push(char);
                rest = &tail[consumed..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Visible text of an HTML page in one pass: a comment, a `<script>` or `<style>` block is
/// skipped where it starts, so a `<script>` inside a comment does not swallow the text after
/// the comment and a comment inside a script does not end it early; an empty comment closed
/// abruptly ends at its `>`; tags are dropped with block breaks kept as newlines; entities
/// are decoded last so escaped markup stays literal.
pub(crate) fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    loop {
        let Some(at) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = comment_end(rest) {
            rest = after;
            continue;
        }
        let Some(tag) = tag_at(rest) else {
            out.push('<');
            rest = &rest[1..];
            continue;
        };
        rest = &rest[tag.end..];
        let name = tag.name;
        if !tag.closing
            && (name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style"))
        {
            rest = raw_end(
                rest,
                if name.eq_ignore_ascii_case("script") {
                    "script"
                } else {
                    "style"
                },
            )
            .unwrap_or("");
        } else if block_break(&tag) {
            out.push('\n');
        }
    }
    tidy_text(&decode_entities(&out))
}

/// Control characters dropped (tabs become spaces), whitespace inside each line collapsed,
/// empty lines removed.
pub(crate) fn tidy_text(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let clean: String = line
            .chars()
            .map(|c| if c == '\t' { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect();
        let collapsed = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    lines.join("\n")
}

/// At most `max_chars` characters and `OUTPUT_LIMIT - 16` bytes, with a marker when cut.
pub(crate) fn clip_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    let mut out: String = text.chars().take(max_chars).collect();
    let limit = OUTPUT_LIMIT - 16;
    let cut_bytes = out.len() > limit;
    if cut_bytes {
        let mut end = limit;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    if cut_bytes || total > max_chars {
        out.push_str("\n[truncated]");
    }
    out
}

pub(crate) fn ambiguous_bom(index: usize, target: &str) -> String {
    let snippet: String = crate::store::redact_output(target).chars().take(60).collect();
    format!(
        "edit {}: target {snippet:?} is ambiguous: it could be the first line's copied file BOM or a literal U+FEFF line; pass start_line/end_line with replacement or give a longer target",
        index + 1
    )
}

/// A BOM the caller copied from `read_file` is the file's own marker only at byte zero;
/// a literal U+FEFF later in the file is content and matches or inserts as is.
pub(crate) fn without_copied_bom(text: &str, bom: bool, at_start: bool) -> &str {
    match bom && at_start {
        true => text.strip_prefix('\u{feff}').unwrap_or(text),
        false => text,
    }
}

/// `replacement` with its LF line endings turned into the CRLF a CRLF `content` uses;
/// a bare `\n` would otherwise leave the file with mixed endings.
pub(crate) fn with_file_newlines<'a>(content: &str, replacement: &'a str) -> std::borrow::Cow<'a, str> {
    match content.contains("\r\n") && replacement.contains('\n') {
        true => std::borrow::Cow::Owned(
            replacement
                .replace("\r\n", "\n")
                .replace('\n', "\r\n"),
        ),
        false => std::borrow::Cow::Borrowed(replacement),
    }
}

/// The `edit_file` error for a target that is not found exactly once: how many there
/// are, and either where the occurrences start (so a line range can name one) or the
/// closest passages in the file with their line numbers.
pub(crate) fn no_match(content: &str, index: usize, target: &str, first: Option<usize>) -> String {
    // A file that spells the target with other spacing more than once is ambiguous,
    // not missing it: the tolerant spellings are the occurrences, never "0 times".
    let tolerant_lines = match first {
        None => patch::tolerant_match_lines(content, target, 9),
        Some(_) => Vec::new(),
    };
    let found = if first.is_some() || tolerant_lines.len() >= 2 {
        "at least 2"
    } else {
        "0"
    };
    let first_line = target.lines().next().unwrap_or("");
    let snippet: String = crate::store::redact_output(first_line).chars().take(60).collect();
    let message = format!(
        "edit {}: target {snippet:?} found {found} times, expected exactly 1",
        index + 1
    );
    if first.is_none() && tolerant_lines.len() >= 2 {
        let shown = tolerant_lines.len().min(8);
        let listed = tolerant_lines[..shown]
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let more = if tolerant_lines.len() > shown { ", ..." } else { "" };
        return format!(
            "{message} (after whitespace normalization); occurrences start at lines {listed}{more} — pass start_line/end_line with replacement to edit the one you mean"
        );
    }
    if let Some(first) = first {
        let mut numbers = Vec::new();
        let mut line = 1 + content[..first].matches('\n').count();
        let mut offset = first;
        while numbers.len() < 8 {
            numbers.push(line);
            let Some(next) = content[offset + target.len()..].find(target) else {
                break;
            };
            let from = offset;
            offset += target.len() + next;
            line += content[from..offset].matches('\n').count();
        }
        let more = if content[offset + target.len()..].contains(target) {
            ", ..."
        } else {
            ""
        };
        let listed = numbers
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "{message}; occurrences start at lines {listed}{more} — pass start_line/end_line with replacement to edit the one you mean"
        );
    }
    let lines: Vec<&str> = content.lines().collect();
    let wanted: Vec<&str> = target.lines().collect();
    match patch::closest_passages(&lines, 1, &wanted) {
        Some(passages) => format!("{message}; closest passages:\n{}", crate::store::redact_output(&passages)),
        None => format!("{message}; no similar passage found, call read_file for the lines you mean"),
    }
}

/// Replaces the whole lines `start..=end` (1-based) of `content` with `replacement`,
/// which takes the place of those lines: a missing final newline is added, and a file
/// with CRLF endings keeps them. With `target`, the range must hold exactly that text
/// (a final newline may be left out) before anything changes.
pub(crate) fn edit_lines(
    content: &mut String,
    start: u64,
    end: u64,
    target: Option<&str>,
    replacement: &str,
) -> crate::Result<String> {
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut position = 0;
    for line in content.split_inclusive('\n') {
        lines.push((position, position + line.len()));
        position += line.len();
    }
    let total = lines.len() as u64;
    if start > total || end > total {
        return Err(format!(
            "edit_file: lines {start}-{end} are past the end of the file ({total} line(s))"
        )
        .into());
    }
    let (from, to) = (lines[start as usize - 1].0, lines[end as usize - 1].1);
    let range = &content[from..to];
    if let Some(target) = target
        && !target.lines().eq(range.lines())
    {
        let shown: String = crate::store::redact_output(range).chars().take(80).collect();
        let hint = no_match(content, 0, target, None);
        return Err(format!(
            "edit_file: lines {start}-{end} do not match target; the range holds {shown:?}; {hint}"
        )
        .into());
    }
    let newline = match range.ends_with(['\r', '\n']) {
        true if range.ends_with("\r\n") => "\r\n",
        true => "\n",
        false => "",
    };
    let mut text = replacement.to_owned();
    if content.contains("\r\n") {
        text = text.replace("\r\n", "\n").replace("\n", "\r\n");
    }
    if !newline.is_empty() && !text.is_empty() && !text.ends_with('\n') {
        text.push_str(newline);
    }
    content.replace_range(from..to, &text);
    Ok(match start == end {
        true => format!("File edited. Line {start} replaced."),
        false => format!("File edited. Lines {start}-{end} replaced."),
    })
}
