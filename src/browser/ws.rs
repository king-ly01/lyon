// Part ws of `browser.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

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
