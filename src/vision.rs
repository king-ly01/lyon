use crate::{Result, browser, model::Model, platform, profiles};
use flate2::{Compression, Crc, write::ZlibEncoder};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    hash::{BuildHasher, RandomState},
    io::{Read, Write},
    time::Duration,
};

const QUESTION: &str = "Read the six digits in this image from left to right. Reply with exactly those six ASCII digits, including leading zeros, and nothing else.";
const DIGITS: [[u8; 7]; 10] = [
    [14, 17, 17, 17, 17, 17, 14],
    [4, 12, 4, 4, 4, 4, 14],
    [14, 17, 1, 2, 4, 8, 31],
    [30, 1, 1, 14, 1, 1, 30],
    [2, 6, 10, 18, 31, 2, 2],
    [31, 16, 16, 30, 1, 1, 30],
    [14, 16, 16, 30, 17, 17, 14],
    [31, 1, 2, 4, 8, 8, 8],
    [14, 17, 17, 14, 17, 17, 14],
    [14, 17, 17, 15, 1, 1, 14],
];

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let mut crc = Crc::new();
    crc.update(kind);
    crc.update(data);
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    png.extend_from_slice(&crc.sum().to_be_bytes());
}

// Grayscale PNG with no text, filenames or ancillary chunks.
fn image(answer: &str) -> Result<Vec<u8>> {
    const SCALE: usize = 12;
    let width = (answer.len() * 7 + 2) * SCALE;
    let height = 11 * SCALE;
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend_from_slice(&(width as u32).to_be_bytes());
    header.extend_from_slice(&(height as u32).to_be_bytes());
    header.extend_from_slice(&[8, 0, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &header);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    for y in 0..11 {
        let mut row = vec![255; width + 1];
        row[0] = 0; // PNG filter: none
        if (2..9).contains(&y) {
            for (i, digit) in answer.bytes().enumerate() {
                let bits = DIGITS[(digit - b'0') as usize][y - 2];
                for x in 0..5 {
                    if bits & (16 >> x) != 0 {
                        let left = 1 + (2 + 7 * i + x) * SCALE;
                        row[left..left + SCALE].fill(0);
                    }
                }
            }
        }
        for _ in 0..SCALE {
            encoder.write_all(&row)?;
        }
    }
    chunk(&mut png, b"IDAT", &encoder.finish()?);
    chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn challenge() -> Result<(Value, String)> {
    let number = RandomState::new().hash_one("lyon-vision") % 1_000_000;
    let answer = format!("{number:06}");
    let url = format!(
        "data:image/png;base64,{}",
        browser::base64_encode(&image(&answer)?)
    );
    let message = json!({"role":"user", "content":[
        {"type":"text", "text":QUESTION},
        {"type":"image_url", "image_url":{"url":url}}
    ]});
    Ok((message, answer))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Unknown,
    Verified,
    Mismatch,
    Timeout,
    Error,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Verified => "verified",
            Self::Mismatch => "mismatch",
            Self::Timeout => "timeout",
            Self::Error => "error",
        }
    }

    pub fn tested(self) -> bool {
        matches!(self, Self::Verified | Self::Mismatch)
    }
}

fn check(reply: &Value, answer: &str) -> Status {
    if reply["content"].as_str().map(str::trim) == Some(answer)
        && reply["tool_calls"].as_array().is_none_or(Vec::is_empty)
    {
        Status::Verified
    } else {
        Status::Mismatch
    }
}

pub(crate) async fn probe(model: &Model) -> Status {
    let Ok((message, answer)) = challenge() else {
        return Status::Error;
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let messages = [message];
    let request = model.complete_with_hint(&messages, &[], &tx, None);
    let result = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(30), request) => result,
        _ = async { while rx.recv().await.is_some() {} } => return Status::Error,
    };
    match result {
        Ok(Ok((reply, _))) => check(&reply, &answer),
        Ok(Err(_)) => Status::Error,
        Err(_) => Status::Timeout,
    }
}

const CACHE_LIMIT: u64 = 256 * 1024;
const CACHE_FILE: &str = "vision_probe.json";
type Cache = BTreeMap<String, Value>;

fn fresh(record: &Value, now: u64) -> Option<Status> {
    let age = now.checked_sub(record["probed_at"].as_u64()?)?;
    if age >= profiles::PROBE_TTL_SECS {
        return None;
    }
    match record["status"].as_str()? {
        "verified" => Some(Status::Verified),
        "mismatch" => Some(Status::Mismatch),
        "timeout" => Some(Status::Timeout),
        "error" => Some(Status::Error),
        _ => None,
    }
}

fn read_cache(path: &std::path::Path) -> Result<Cache> {
    let Some(file) = platform::open_config(path)? else {
        return Ok(Cache::new());
    };
    let mut bytes = Vec::new();
    file.take(CACHE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > CACHE_LIMIT {
        return Ok(Cache::new());
    }
    Ok(serde_json::from_slice(&bytes).unwrap_or_default())
}

pub(crate) fn cached(model: &Model) -> Status {
    platform::data_root()
        .ok()
        .and_then(|dir| read_cache(&dir.join(CACHE_FILE)).ok())
        .and_then(|cache| fresh(cache.get(&model.vision_id())?, profiles::now_secs()))
        .unwrap_or(Status::Unknown)
}

pub(crate) fn save(results: &[(String, Status)]) -> Result<()> {
    let path = platform::data_root()?.join(CACHE_FILE);
    let _lock = platform::config_lock(&path)?;
    let mut cache = read_cache(&path)?;
    let now = profiles::now_secs();
    cache.retain(|_, record| fresh(record, now).is_some());
    for (id, status) in results {
        if *status == Status::Unknown {
            cache.remove(id);
        } else {
            cache.insert(
                id.clone(),
                json!({"status":status.label(), "probed_at":now}),
            );
        }
    }
    let bytes = serde_json::to_vec(&cache)?;
    if bytes.len() as u64 > CACHE_LIMIT {
        return Err("vision cache exceeds limit".into());
    }
    platform::atomic_config(&path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_image_answer_passes() -> Result<()> {
        let (message, answer) = challenge()?;
        assert_eq!(answer.len(), 6);
        assert!(!QUESTION.contains(&answer));
        let uri = message["content"][1]["image_url"]["url"].as_str().unwrap();
        let bytes = browser::base64_decode(uri.strip_prefix("data:image/png;base64,").unwrap())?;
        assert_eq!(bytes, image(&answer)?);
        assert_ne!(image("123456")?, image("123457")?);
        assert_eq!(check(&json!({"content":answer}), &answer), Status::Verified);
        for wrong in ["ok", "yes", "1234567", "code: 123456", "12345"] {
            assert_eq!(check(&json!({"content":wrong}), "123456"), Status::Mismatch);
        }
        Ok(())
    }

    #[test]
    fn cache_requires_exact_target_and_recent_evidence() -> Result<()> {
        let model = Model::new("https://example.org/a", None, "one")?;
        let mut other = model.clone();
        other.set_api(crate::model::Api::Responses)?;
        for target in [
            other,
            Model::new("https://example.org/b", None, "one")?,
            Model::new("https://example.org/a", None, "two")?,
        ] {
            assert_ne!(model.vision_id(), target.vision_id());
        }
        let record = json!({"status":"verified", "probed_at":10});
        assert_eq!(fresh(&record, 11), Some(Status::Verified));
        assert_eq!(fresh(&record, 9), None);
        assert_eq!(fresh(&record, 10 + profiles::PROBE_TTL_SECS), None);
        assert_eq!(fresh(&json!({"status":"ok", "probed_at":10}), 11), None);
        Ok(())
    }
}
