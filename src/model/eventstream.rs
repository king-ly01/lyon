//! The AWS event stream framing under the Bedrock Converse Stream (plan §6). A
//! frame is `[total u32 BE][headers_len u32 BE][prelude_crc u32 BE][headers]
//! [payload][message_crc u32 BE]`: both IEEE CRC32s are verified before anything
//! is parsed, the lengths are bounded before anything is allocated, and bytes
//! reassemble across arbitrary chunk boundaries. Nothing of a bad frame is parsed
//! or emitted; a partial frame at EOF is a truncation, never resynchronized.
use super::wire::Failure;
use crate::Result;
use flate2::Crc;
use serde_json::Value;
use std::fmt;

/// The smallest frame that holds a prelude and its message CRC, and the largest
/// one ever buffered: both checked before a byte of body is kept.
pub(super) const FRAME_MIN: usize = PRELUDE + TRAILER;
pub(super) const FRAME_LIMIT: usize = 16 * 1024 * 1024;
pub(super) const HEADERS_LIMIT: usize = 128 * 1024;
/// Total length, headers length and the prelude CRC: 12 bytes, CRC included.
const PRELUDE: usize = 12;
const LENGTHS: usize = 8;
const TRAILER: usize = 4;
const JSON: &str = "application/json";

/// A failure of the stream itself: a framing fault or an exception frame, with
/// whether another attempt of the same request may succeed.
#[derive(Debug)]
pub(crate) struct Fault {
    pub text: String,
    pub retryable: bool,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Fault {}

fn framing(text: &str) -> Failure {
    Fault {
        text: text.to_owned(),
        retryable: false,
    }
    .into()
}

/// Whether an AWS exception code names a condition another attempt may pass:
/// throttling, a model still loading, the service unavailable or failing
/// internally, or the stream breaking mid-reply. Case-insensitive, and read
/// after the last `#` of a `com.amazon.coral.service#ThrottlingException` shape.
pub(crate) fn retryable(code: &str) -> bool {
    matches!(
        code.rsplit('#')
            .next()
            .unwrap_or(code)
            .to_ascii_lowercase()
            .as_str(),
        "throttlingexception"
            | "modelnotreadyexception"
            | "serviceunavailableexception"
            | "internalserverexception"
            | "modelstreamerrorexception"
            | "modelstreamerror"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Event,
    Exception,
    Error,
}

/// One verified frame: the routing headers and the unwrapped JSON payload.
#[derive(Clone, Debug)]
pub(super) struct Frame {
    pub kind: Kind,
    /// The event type, the exception type, or the error code when there is one.
    pub name: Option<String>,
    /// The error frame's `:error-message`.
    pub message: Option<String>,
    /// The JSON payload, `Null` when the frame carries none.
    pub payload: Value,
}

/// Reassembles frames from the body chunks of one attempt. A fault is final:
/// once a frame failed verification nothing after it is decoded.
#[derive(Default)]
pub(super) struct EventStream {
    buffer: Vec<u8>,
    failed: bool,
}

impl EventStream {
    /// Feeds one body chunk; every frame it completes is verified and returned
    /// in order. A fault fails the stream: nothing of that frame is parsed.
    pub(super) fn push(&mut self, bytes: &[u8]) -> Result<Vec<Frame>> {
        if self.failed {
            return Err(framing("model stream corrupted"));
        }
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        while let Some(frame) = self.take() {
            match frame {
                Ok(frame) => frames.push(frame),
                Err(error) => {
                    self.failed = true;
                    return Err(error);
                }
            }
        }
        Ok(frames)
    }

    /// At EOF: nothing may remain undecoded, so a partial frame is a truncation.
    pub(super) fn finish(&self) -> Result<()> {
        if self.failed {
            return Err(framing("model stream corrupted"));
        }
        if self.buffer.is_empty() {
            Ok(())
        } else {
            Err(framing("truncated model stream"))
        }
    }

    fn take(&mut self) -> Option<Result<Frame>> {
        let buffer = &self.buffer;
        if buffer.len() < PRELUDE {
            return None;
        }
        let total = be32(&buffer[0..4]) as usize;
        let headers_len = be32(&buffer[4..8]) as usize;
        let prelude_crc = be32(&buffer[8..12]);
        if !(PRELUDE..=FRAME_LIMIT).contains(&total) {
            return Some(Err(framing("model stream frame out of bounds")));
        }
        if headers_len == 0 {
            return Some(Err(framing("model stream frame without headers")));
        }
        if headers_len > HEADERS_LIMIT.min(total - PRELUDE) {
            return Some(Err(framing("model stream headers too large")));
        }
        // Payload = total - prelude (12, CRC included) - headers - message CRC (4).
        if total
            .checked_sub(FRAME_MIN + headers_len)
            .is_none()
        {
            return Some(Err(framing("model stream frame out of bounds")));
        }
        if buffer.len() < total {
            return None;
        }
        let rest = self.buffer.split_off(total);
        let frame = std::mem::replace(&mut self.buffer, rest);
        let mut crc = Crc::new();
        crc.update(&frame[..LENGTHS]);
        if crc.sum() != prelude_crc {
            return Some(Err(framing("model stream prelude checksum mismatch")));
        }
        let mut crc = Crc::new();
        crc.update(&frame[..total - TRAILER]);
        if crc.sum() != be32(&frame[total - TRAILER..]) {
            return Some(Err(framing("model stream message checksum mismatch")));
        }
        let headers = &frame[PRELUDE..PRELUDE + headers_len];
        let payload = &frame[PRELUDE + headers_len..total - TRAILER];
        Some(decode(headers, payload))
    }
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// The routing headers, each seen at most once.
#[derive(Default)]
struct Routing {
    message_type: Option<String>,
    event_type: Option<String>,
    exception_type: Option<String>,
    content_type: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
}

/// A cursor over the header bytes, confined to the declared header length.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| framing("malformed model stream headers"))?;
        let out = &self.bytes[self.at..end];
        self.at = end;
        Ok(out)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
}

/// Parses the headers strictly inside their declared length: a nonzero name
/// length, a UTF-8 name, a known type, a value of exactly that type's width.
/// Routing headers must be strings and may appear once; the others are skipped.
fn decode(headers: &[u8], payload: &[u8]) -> Result<Frame> {
    let mut routing = Routing::default();
    let mut cursor = Cursor {
        bytes: headers,
        at: 0,
    };
    while cursor.at < headers.len() {
        let name_len = cursor.byte()? as usize;
        if name_len == 0 {
            return Err(framing("malformed model stream headers"));
        }
        let name = std::str::from_utf8(cursor.take(name_len)?)
            .map_err(|_| framing("invalid UTF-8 in model stream headers"))?;
        // 0 true, 1 false, 2 byte, 3 short, 4 int, 5 long, 6 byte array,
        // 7 string, 8 timestamp, 9 UUID; the widths of the fixed-size values.
        const WIDTH: [usize; 10] = [0, 0, 1, 2, 4, 8, 0, 0, 8, 16];
        let kind = cursor.byte()?;
        let text = match kind {
            0 | 1 => None,
            2..=5 | 8 | 9 => {
                cursor.take(WIDTH[kind as usize])?;
                None
            }
            6 | 7 => {
                let high = cursor.byte()? as usize;
                let low = cursor.byte()? as usize;
                let value = cursor.take(high << 8 | low)?.to_vec();
                if kind == 7 {
                    std::str::from_utf8(&value)
                        .map_err(|_| framing("invalid UTF-8 in model stream headers"))?;
                }
                (kind == 7).then_some(value)
            }
            _ => return Err(framing("unsupported model stream header type")),
        };
        if let Some(pseudo) = name.strip_prefix(':') {
            let slot = match pseudo {
                "message-type" => &mut routing.message_type,
                "event-type" => &mut routing.event_type,
                "exception-type" => &mut routing.exception_type,
                "content-type" => &mut routing.content_type,
                "error-code" => &mut routing.error_code,
                "error-message" => &mut routing.error_message,
                _ => return Err(framing("malformed model stream headers")),
            };
            if slot.is_some() {
                return Err(framing("duplicate model stream header"));
            }
            let Some(text) = text else {
                return Err(framing("malformed model stream headers"));
            };
            *slot = Some(
                String::from_utf8(text)
                    .map_err(|_| framing("invalid UTF-8 in model stream headers"))?,
            );
        }
    }
    let kind = match routing.message_type.as_deref() {
        Some("event") => Kind::Event,
        Some("exception") => Kind::Exception,
        Some("error") => Kind::Error,
        Some(_) => return Err(framing("invalid model stream message type")),
        None => return Err(framing("model stream frame without message type")),
    };
    if routing
        .content_type
        .as_deref()
        .is_some_and(|ct| !ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case(JSON))
    {
        return Err(framing("unsupported model stream content type"));
    }
    let payload = if payload.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(payload).map_err(|_| framing("invalid model stream JSON"))?
    };
    match kind {
        Kind::Event => {
            if routing.event_type.as_deref().is_none_or(str::is_empty) {
                return Err(framing("model stream event without event type"));
            }
            Ok(Frame {
                kind,
                name: routing.event_type,
                message: None,
                payload,
            })
        }
        Kind::Exception => {
            if routing
                .exception_type
                .as_deref()
                .is_none_or(str::is_empty)
            {
                return Err(framing("model stream exception without type"));
            }
            Ok(Frame {
                kind,
                name: routing.exception_type,
                message: None,
                payload,
            })
        }
        Kind::Error => Ok(Frame {
            kind,
            name: routing.error_code,
            message: routing.error_message,
            payload,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transcript of plan §9, built by Python's `zlib.crc32` and `struct`
    /// outside this crate: messageStart (usage in the message), two text deltas,
    /// contentBlockStop, messageStop and the trailing metadata.
    const START: &str = "000000d00000005269b290e80d3a6d6573736167652d747970650700056576656e740b3a6576656e742d7479706507000c6d65737361676553746172740d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b226d657373616765223a7b22726f6c65223a22617373697374616e74222c227573616765223a7b22696e707574546f6b656e73223a31302c22636163686552656164496e707574546f6b656e73223a372c2263616368655772697465496e707574546f6b656e73223a337d7d7d963d98ab";
    const HELLO: &str = "0000009700000057f30be03e0d3a6d6573736167652d747970650700056576656e740b3a6576656e742d74797065070011636f6e74656e74426c6f636b44656c74610d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b22636f6e74656e74426c6f636b496e646578223a302c2264656c7461223a7b2274657874223a2248656c6c6f227d7dd3df8db4";
    const WORLD: &str = "0000009800000057715b77ef0d3a6d6573736167652d747970650700056576656e740b3a6576656e742d74797065070011636f6e74656e74426c6f636b44656c74610d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b22636f6e74656e74426c6f636b496e646578223a302c2264656c7461223a7b2274657874223a2220776f726c64227d7d9abeabc9";
    const BLOCK_STOP: &str = "0000007d00000056e6680fd60d3a6d6573736167652d747970650700056576656e740b3a6576656e742d74797065070010636f6e74656e74426c6f636b53746f700d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b22636f6e74656e74426c6f636b496e646578223a307d587eaac2";
    const STOP: &str = "0000007a00000051ca2c46650d3a6d6573736167652d747970650700056576656e740b3a6576656e742d7479706507000b6d65737361676553746f700d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b2273746f70526561736f6e223a22656e645f7475726e227d3dc33bfa";
    const METADATA: &str = "000000eb0000004eab4245300d3a6d6573736167652d747970650700056576656e740b3a6576656e742d747970650700086d657461646174610d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b227573616765223a7b22696e707574546f6b656e73223a31302c226f7574707574546f6b656e73223a352c22746f74616c546f6b656e73223a32352c22636163686552656164496e707574546f6b656e73223a372c2263616368655772697465496e707574546f6b656e73223a337d2c226d657472696373223a7b226c6174656e63794d73223a3132337d7dba02edae";
    /// An exception frame: `throttlingException` with a message.
    const EXCEPTION: &str = "000000a30000006168106be10d3a6d6573736167652d74797065070009657863657074696f6e0f3a657863657074696f6e2d747970650700137468726f74746c696e67457863657074696f6e0d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e7b226d657373616765223a22546f6f206d616e792072657175657374732c20706c656173652074727920616761696e2e227d827fa040";
    /// Every header type in one frame, plus a UTF-8 string and a byte array.
    const ALL_TYPES: &str = "000000d3000000a3e4a828b20d3a6d6573736167652d747970650700056576656e740b3a6576656e742d7479706507000c6d65737361676553746172740d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e016100016201016302fd016403fed4016504fffeee90016605fffffffed5fa0e0001670600030102030168080000018bcfe56800016909000102030405060708090a0b0c0d0e0f036a6574070003e4b8ad7b226d657373616765223a7b22726f6c65223a22617373697374616e74227d7d98afc34f";
    /// An error frame with headers only: `:error-code` and `:error-message`, no payload.
    const ERROR: &str = "000000630000005349d2d2ba0d3a6d6573736167652d747970650700056572726f720b3a6572726f722d636f64650700137468726f74746c696e67457863657074696f6e0e3a6572726f722d6d657373616765070009736c6f7720646f776eaaec72e8";
    /// A 16-byte prelude with no room for a message CRC: the smallest lie.
    const MINIMAL: &str = "000000100000000005c248eb";

    const TRANSCRIPT: [&str; 6] = [START, HELLO, WORLD, BLOCK_STOP, STOP, METADATA];
    const EVENTS: [&str; 6] = [
        "messageStart",
        "contentBlockDelta",
        "contentBlockDelta",
        "contentBlockStop",
        "messageStop",
        "metadata",
    ];

    fn unhex(text: &str) -> Vec<u8> {
        assert!(text.len().is_multiple_of(2));
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    fn transcript() -> Vec<u8> {
        TRANSCRIPT.iter().flat_map(|f| unhex(f)).collect()
    }

    /// Feeds `bytes` in pieces of the given sizes; the last piece is cut to fit.
    fn drain(
        stream: &mut EventStream,
        bytes: &[u8],
        sizes: impl Iterator<Item = usize>,
    ) -> Vec<Frame> {
        let mut at: usize = 0;
        let mut frames = Vec::new();
        for size in sizes {
            let end = at.saturating_add(size).min(bytes.len());
            frames.extend(stream.push(&bytes[at..end]).unwrap());
            at = end;
            if at == bytes.len() {
                break;
            }
        }
        assert_eq!(at, bytes.len(), "every byte fed");
        stream.finish().unwrap();
        frames
    }

    fn names(frames: &[Frame]) -> Vec<&str> {
        frames
            .iter()
            .map(|f| f.name.as_deref().unwrap_or(""))
            .collect()
    }

    /// A naive bitwise IEEE CRC32 for the mutated fixtures: independent of the
    /// table-driven `flate2::Crc` the decoder uses.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in bytes {
            crc ^= *byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// A test-only frame builder: headers as raw bytes, so a test can shape
    /// every field the decoder must refuse.
    fn frame(headers: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + headers.len() + payload.len());
        out.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        out.extend_from_slice(&crc32(&out).to_be_bytes());
        out.extend_from_slice(headers);
        out.extend_from_slice(payload);
        out.extend_from_slice(&crc32(&out).to_be_bytes());
        out
    }

    fn string(name: &str, value: &str) -> Vec<u8> {
        let mut out = vec![name.len() as u8];
        out.extend_from_slice(name.as_bytes());
        out.push(7);
        out.extend_from_slice(&(value.len() as u16).to_be_bytes());
        out.extend_from_slice(value.as_bytes());
        out
    }

    fn bytes(value: impl AsRef<[u8]>) -> Vec<u8> {
        value.as_ref().to_vec()
    }

    fn routing(event: &str) -> Vec<u8> {
        [string(":message-type", "event"), string(":event-type", event), string(":content-type", JSON)].concat()
    }

    #[test]
    fn r48_crc_is_ieee_crc32() {
        let mut crc = Crc::new();
        crc.update(b"123456789");
        assert_eq!(crc.sum(), 0xcbf4_3926);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    /// The frozen transcript, whole, one byte at a time, at every single split
    /// and at deterministic random partitions: the same six frames in order.
    #[test]
    fn r48_frozen_transcript_decodes_whole_and_split_every_way() {
        let bytes = transcript();
        let whole = drain(&mut EventStream::default(), &bytes, [usize::MAX].into_iter());
        assert_eq!(names(&whole), EVENTS);
        assert!(whole.iter().all(|f| f.kind == Kind::Event));
        assert_eq!(whole[0].payload["message"]["role"], "assistant");
        assert_eq!(whole[0].payload["message"]["usage"]["cacheReadInputTokens"], 7);
        assert_eq!(whole[1].payload["delta"]["text"], "Hello");
        assert_eq!(whole[2].payload["delta"]["text"], " world");
        assert_eq!(whole[3].payload["contentBlockIndex"], 0);
        assert_eq!(whole[4].payload["stopReason"], "end_turn");
        assert_eq!(whole[5].payload["usage"]["totalTokens"], 25);
        assert_eq!(whole[5].payload["metrics"]["latencyMs"], 123);
        let ones = drain(&mut EventStream::default(), &bytes, std::iter::repeat(1));
        assert_eq!(names(&ones), EVENTS);
        for split in 0..=bytes.len() {
            let parts = drain(&mut EventStream::default(), &bytes, [split, usize::MAX].into_iter());
            assert_eq!(names(&parts), EVENTS, "split at {split}");
        }
        let mut seed = 0x48u64;
        let mut sizes = Vec::new();
        while sizes.iter().sum::<usize>() < bytes.len() {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            sizes.push((seed >> 33) as usize % 7 + 1);
        }
        let random = drain(&mut EventStream::default(), &bytes, sizes.into_iter());
        assert_eq!(names(&random), EVENTS);
    }

    /// Truncating the transcript at every byte either yields exactly the frames
    /// that were complete or fails `finish`; nothing partial ever decodes.
    #[test]
    fn r48_every_truncation_is_a_truncation() {
        let bytes = transcript();
        let mut complete = Vec::new();
        let mut at = 0;
        for hex in TRANSCRIPT {
            at += unhex(hex).len();
            complete.push(at);
        }
        for cut in 0..bytes.len() {
            let mut stream = EventStream::default();
            let frames = stream.push(&bytes[..cut]).unwrap();
            let expected = complete.iter().filter(|end| **end <= cut).count();
            assert_eq!(frames.len(), expected, "cut at {cut}");
            // Nothing fed is an empty stream, not a truncation; anything else
            // that is not on a frame boundary is.
            assert_eq!(
                stream.finish().is_ok(),
                cut == 0 || complete.contains(&cut),
                "cut at {cut}"
            );
        }
        let mut stream = EventStream::default();
        assert_eq!(stream.push(&bytes).unwrap().len(), 6);
        stream.finish().unwrap();
    }

    /// A flipped bit in either CRC, a length that lies, a header block that
    /// overruns: each fails before anything is parsed, and nothing after a
    /// fault is resynchronized.
    #[test]
    fn r48_corrupt_frames_fail_closed() {
        let good = unhex(HELLO);
        for at in [8, 11, good.len() - 1] {
            let mut bad = good.clone();
            bad[at] ^= 0x01;
            let mut stream = EventStream::default();
            assert!(stream.push(&bad).is_err(), "byte {at}");
            // Nothing is picked up again after a fault.
            assert!(stream.push(&unhex(STOP)).is_err());
            assert!(stream.finish().is_err());
        }
        // The lengths lie: under the prelude, and too small for any CRC pair.
        for total in [0u32, 8, 15, 16, 19] {
            let mut bad = good.clone();
            bad[..4].copy_from_slice(&total.to_be_bytes());
            if total >= 16 {
                let prelude_crc = crc32(&bad[..8]);
                bad[8..12].copy_from_slice(&prelude_crc.to_be_bytes());
            }
            assert!(EventStream::default().push(&bad).is_err(), "total {total}");
        }
        let mut oversize = good.clone();
        oversize[..4].copy_from_slice(&(16 * 1024 * 1024 + 1u32).to_be_bytes());
        assert!(EventStream::default().push(&oversize).is_err());
        // Headers longer than allowed, and longer than the frame could hold.
        for headers in [128 * 1024 + 1u32, u32::MAX] {
            let mut bad = good.clone();
            bad[4..8].copy_from_slice(&headers.to_be_bytes());
            let prelude_crc = crc32(&bad[..8]);
            bad[8..12].copy_from_slice(&prelude_crc.to_be_bytes());
            assert!(
                EventStream::default().push(&bad).is_err(),
                "headers {headers}"
            );
        }
        // The smallest lie: a 16-byte frame with no room for its own CRC.
        assert!(EventStream::default().push(&unhex(MINIMAL)).is_err());
    }

    /// Malformed headers: zero name length, an unknown type, a value running
    /// past the header block, a non-string or duplicated or unknown routing
    /// header, no message type, no event type, invalid UTF-8, a non-JSON
    /// content type and a payload that is not JSON.
    #[test]
    fn r48_malformed_headers_are_refused() {
        let payload = br#"{"message":{"role":"assistant"}}"#;
        let ok = frame(&routing("messageStart"), payload);
        assert_eq!(EventStream::default().push(&ok).unwrap().len(), 1);
        fn refuse(headers: impl AsRef<[u8]>, payload: &[u8]) {
            let mut stream = EventStream::default();
            let result = stream.push(&frame(headers.as_ref(), payload));
            assert!(result.is_err(), "{:02x?}", headers.as_ref());
            assert!(stream.finish().is_err());
        }
        refuse(
            [bytes(routing("messageStart")), bytes([0u8, 7])].concat(),
            payload,
        );
        refuse(
            [bytes(&routing("messageStart")), bytes(b"\x01x\x0a\x00".to_vec())].concat(),
            payload,
        );
        // A string header whose length runs past the block.
        refuse(
            [bytes(&routing("messageStart")), bytes(b"\x01x\x07\x00\x10ab".to_vec())].concat(),
            payload,
        );
        // A long header with only three of its eight bytes.
        refuse(
            [bytes(&routing("messageStart")), bytes(b"\x01y\x05\x00\x00\x00".to_vec())].concat(),
            payload,
        );
        // The routing headers must be strings, once, and known.
        refuse(
            [bytes(string(":message-type", "event")), bytes(b"\x0b:event-type\x04\x00\x00\x00\x01".to_vec())].concat(),
            payload,
        );
        refuse(
            [bytes(routing("messageStart")), bytes(string(":event-type", "ping"))].concat(),
            payload,
        );
        refuse(
            [bytes(routing("messageStart")), bytes(string(":message-type", "event"))].concat(),
            payload,
        );
        refuse(
            [bytes(routing("messageStart")), bytes(string(":trace", "x"))].concat(),
            payload,
        );
        refuse(
            [bytes(string(":event-type", "messageStart")), bytes(string(":content-type", JSON))].concat(),
            payload,
        );
        refuse(
            [bytes(string(":message-type", "request")), bytes(string(":event-type", "messageStart")), bytes(string(":content-type", JSON))].concat(),
            payload,
        );
        refuse(
            [bytes(string(":message-type", "event")), bytes(string(":event-type", "messageStart")), bytes(string(":content-type", "application/octet-stream"))].concat(),
            payload,
        );
        refuse(
            [bytes(string(":message-type", "event")), bytes(string(":event-type", ""))].concat(),
            payload,
        );
        refuse(&routing("messageStart"), b"{not json");
        // Invalid UTF-8 in a name or a string value.
        refuse(
            [bytes(&routing("messageStart")), bytes(b"\x01x\x07\x00\x02\xff\xfe".to_vec())].concat(),
            payload,
        );
        refuse(
            [bytes(&routing("messageStart")), bytes(b"\x02:\xff\x07\x00\x01x".to_vec())].concat(),
            payload,
        );
        // Exceptions need their type; errors may carry only codes.
        refuse(
            [bytes(string(":message-type", "exception")), bytes(string(":content-type", JSON))].concat(),
            br#"{"message":"x"}"#,
        );
        let error = EventStream::default()
            .push(&frame(
                &[string(":message-type", "error"), string(":error-code", "throttlingException")].concat(),
                b"",
            ))
            .unwrap();
        assert_eq!(error[0].kind, Kind::Error);
        assert_eq!(error[0].name.as_deref(), Some("throttlingException"));
        assert!(error[0].payload.is_null());
    }

    /// Exception, error and every-type frames decode with their routing
    /// headers; non-routing headers of all ten types are skipped in bounds.
    #[test]
    fn r48_exception_error_and_all_header_types() {
        let exception = EventStream::default()
            .push(&unhex(EXCEPTION))
            .unwrap()
            .remove(0);
        assert_eq!(exception.kind, Kind::Exception);
        assert_eq!(exception.name.as_deref(), Some("throttlingException"));
        assert_eq!(
            exception.payload["message"],
            "Too many requests, please try again."
        );
        let error = EventStream::default().push(&unhex(ERROR)).unwrap().remove(0);
        assert_eq!(error.kind, Kind::Error);
        assert_eq!(error.name.as_deref(), Some("throttlingException"));
        assert_eq!(error.message.as_deref(), Some("slow down"));
        let all = EventStream::default()
            .push(&unhex(ALL_TYPES))
            .unwrap()
            .remove(0);
        assert_eq!(all.kind, Kind::Event);
        assert_eq!(all.name.as_deref(), Some("messageStart"));
        assert_eq!(all.payload["message"]["role"], "assistant");
        for code in [
            "throttlingException",
            "ThrottlingException",
            "com.amazon.coral.service#ThrottlingException",
            "modelNotReadyException",
            "ServiceUnavailableException",
            "internalServerException",
            "modelStreamErrorException",
            "modelStreamError",
        ] {
            assert!(retryable(code), "{code}");
        }
        for code in [
            "validationException",
            "accessDeniedException",
            "resourceNotFoundException",
            "",
        ] {
            assert!(!retryable(code), "{code}");
        }
    }

    /// Coalesced frames decode in one push, and frames split across pushes at
    /// every boundary yield the same sequence.
    #[test]
    fn r48_coalesced_and_split_frames() {
        let mut stream = EventStream::default();
        let first = stream.push(&unhex(START)).unwrap();
        assert_eq!(names(&first), ["messageStart"]);
        let pair = stream
            .push(&[unhex(HELLO), unhex(WORLD)].concat())
            .unwrap();
        assert_eq!(names(&pair), ["contentBlockDelta", "contentBlockDelta"]);
        stream.finish().unwrap();
        let all = [unhex(START), unhex(HELLO), unhex(STOP)].concat();
        for split in 0..all.len() {
            let mut stream = EventStream::default();
            let mut frames = stream.push(&all[..split]).unwrap();
            frames.extend(stream.push(&all[split..]).unwrap());
            stream.finish().unwrap();
            assert_eq!(
                names(&frames),
                ["messageStart", "contentBlockDelta", "messageStop"],
                "split {split}"
            );
        }
    }
}
