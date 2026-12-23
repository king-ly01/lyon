//! AWS Signature Version 4 for the Bedrock runtime (plan §6): RFC 2104
//! HMAC-SHA256 over `sha2`, the canonical request taken from the path as it
//! travels (encoded once more for signing), and the credential snapshot of one
//! attempt. Everything here is a pure function with the clock injected; the
//! retry loop signs immediately before every send and never caches a dated
//! header. Credentials carry no `Debug`: nothing prints them.
use super::wire;
use crate::Result;
use reqwest::{Url, header};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

/// The service of the signing scope: `bedrock`, never `bedrock-runtime`.
pub(crate) const SERVICE: &str = "bedrock";
const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const TERMINATOR: &str = "aws4_request";
const CREDENTIAL_LIMIT: usize = 8192;
const MISSING_PAIR: &str =
    "sigv4 needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in the environment";

thread_local! {
    /// A test's stand-in for the process environment of this thread, consulted
    /// before `std::env::var`, so in-process tests never race over `AWS_*`.
    static AMBIENT: std::cell::RefCell<Option<Box<dyn Fn(&str) -> Option<String>>>> =
        const { std::cell::RefCell::new(None) };
}

/// One ambient variable: this thread's test override first, then the process
/// environment.
pub(crate) fn ambient(name: &str) -> Option<String> {
    AMBIENT.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|lookup| lookup(name))
            .or_else(|| std::env::var(name).ok())
    })
}

/// Keeps a test's answers for the ambient variables of this thread until dropped.
#[cfg(test)]
pub(crate) struct Ambient;

#[cfg(test)]
impl Drop for Ambient {
    fn drop(&mut self) {
        AMBIENT.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Answers `lookup` for the ambient variables of this thread while the guard lives.
#[cfg(test)]
pub(crate) fn set_ambient(lookup: impl Fn(&str) -> Option<String> + 'static) -> Ambient {
    AMBIENT.with(|slot| *slot.borrow_mut() = Some(Box::new(lookup)));
    Ambient
}

/// One attempt's credentials: the access key pair and an optional session
/// token, each free of control characters and header-safe.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub access: String,
    pub secret: String,
    pub session: Option<String>,
}

impl Credentials {
    pub(crate) fn new(access: &str, secret: &str, session: Option<&str>) -> Result<Self> {
        let check = |name: &str, value: &str| -> Result<()> {
            if value.is_empty()
                || value.len() > CREDENTIAL_LIMIT
                || value.chars().any(char::is_control)
            {
                return Err(format!("invalid {name}").into());
            }
            Ok(())
        };
        check("AWS_ACCESS_KEY_ID", access)?;
        check("AWS_SECRET_ACCESS_KEY", secret)?;
        let session = match session.map(str::trim) {
            Some(token) if !token.is_empty() => {
                check("AWS_SESSION_TOKEN", token)?;
                Some(token.to_owned())
            }
            _ => None,
        };
        Ok(Self {
            access: access.to_owned(),
            secret: secret.to_owned(),
            session,
        })
    }

    /// The ambient pair of one attempt: `AWS_ACCESS_KEY_ID` and
    /// `AWS_SECRET_ACCESS_KEY`, plus a nonblank `AWS_SESSION_TOKEN` when one is
    /// set. A blank variable counts as absent; a half pair is refused.
    pub(crate) fn from_env() -> Result<Self> {
        Self::from_lookup(ambient)
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let read = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let (Some(access), Some(secret)) = (
            read("AWS_ACCESS_KEY_ID"),
            read("AWS_SECRET_ACCESS_KEY"),
        ) else {
            return Err(MISSING_PAIR.into());
        };
        Self::new(&access, &secret, read("AWS_SESSION_TOKEN").as_deref())
    }

    /// Every value that must never reach a public surface: the access id, the
    /// secret and the session token.
    pub(crate) fn secrets(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.access.as_str())
            .chain(std::iter::once(self.secret.as_str()))
            .chain(self.session.as_deref())
    }
}

/// What one signing produced: the headers of the attempt and the values a
/// test or a diagnostic may look at (never the credentials themselves).
pub(crate) struct Signed {
    pub headers: header::HeaderMap,
    /// Lowercase hex SHA-256 of the exact payload bytes.
    #[cfg(test)]
    pub payload_hash: String,
    /// Lowercase hex SHA-256 of the canonical request.
    #[cfg(test)]
    pub canonical_hash: String,
    /// The lowercase hex signature, as it appears in `Authorization`.
    pub signature: String,
    /// `YYYYMMDD'T'HHMMSS'Z'`, the `X-Amz-Date` that was signed.
    #[cfg(test)]
    pub date: String,
}

/// Signs one request: `method` to `url` with exactly `payload` bytes, in
/// `region`, at `now`. The canonical query is empty and the signed headers are
/// `content-type;host;x-amz-content-sha256;x-amz-date`, plus
/// `x-amz-security-token` when the credentials carry a session.
pub(crate) fn sign(
    method: &str,
    url: &Url,
    payload: &[u8],
    region: &str,
    credentials: &Credentials,
    now: SystemTime,
) -> Result<Signed> {
    if !wire::valid_region(region) {
        return Err("an AWS region like us-east-1 is required to sign".into());
    }
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "the system clock is before the Unix epoch")?
        .as_secs();
    let (date, amz_date) = timestamp(seconds);
    let payload_hash = hex(&Sha256::digest(payload));
    let mut names = ["content-type", "host", "x-amz-content-sha256", "x-amz-date"]
        .map(str::to_owned)
        .to_vec();
    let mut canonical = String::with_capacity(512);
    canonical.push_str(method);
    canonical.push('\n');
    canonical.push_str(&canonical_uri(url));
    canonical.push_str("\n\n");
    canonical.push_str("content-type:");
    canonical.push_str(wire::JSON);
    canonical.push('\n');
    canonical.push_str("host:");
    canonical.push_str(&host(url));
    canonical.push('\n');
    canonical.push_str("x-amz-content-sha256:");
    canonical.push_str(&payload_hash);
    canonical.push('\n');
    canonical.push_str("x-amz-date:");
    canonical.push_str(&amz_date);
    canonical.push('\n');
    if let Some(token) = &credentials.session {
        names.push("x-amz-security-token".to_owned());
        canonical.push_str("x-amz-security-token:");
        canonical.push_str(token);
        canonical.push('\n');
    }
    canonical.push('\n');
    let signed = names.join(";");
    canonical.push_str(&signed);
    canonical.push('\n');
    canonical.push_str(&payload_hash);
    let canonical_hash = hex(&Sha256::digest(canonical.as_bytes()));
    let scope = format!("{date}/{region}/{SERVICE}/{TERMINATOR}");
    let string_to_sign = format!("{ALGORITHM}\n{amz_date}\n{scope}\n{canonical_hash}");
    let key = signing_key(&credentials.secret, &date, region);
    let signature = hex(&hmac(&key, string_to_sign.as_bytes()));
    let authorization = format!(
        "{ALGORITHM} Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
        credentials.access
    );
    let mut headers = header::HeaderMap::new();
    let value = |text: &str, sensitive: bool| -> Result<header::HeaderValue> {
        let mut value = header::HeaderValue::from_str(text).map_err(|_| wire::InvalidHeader)?;
        value.set_sensitive(sensitive);
        Ok(value)
    };
    headers.insert("x-amz-date", value(&amz_date, false)?);
    headers.insert("x-amz-content-sha256", value(&payload_hash, false)?);
    if let Some(token) = &credentials.session {
        headers.insert("x-amz-security-token", value(token, true)?);
    }
    headers.insert(header::AUTHORIZATION, value(&authorization, true)?);
    Ok(Signed {
        headers,
        #[cfg(test)]
        payload_hash,
        #[cfg(test)]
        canonical_hash,
        signature,
        #[cfg(test)]
        date: amz_date,
    })
}

/// The authority as signed and sent: the host without the scheme, with the
/// port when the URL names one.
fn host(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

/// The path as it travels, encoded once more for signing: every byte of the
/// escaped path but the unreserved characters and the `/` separators becomes
/// `%XX`, so `%3A` on the wire signs as `%253A`.
fn canonical_uri(url: &Url) -> String {
    let path = url.path();
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

type Hash = sha2::digest::Output<Sha256>;

/// The derived signing key: `AWS4` + secret, then HMAC over the date, the
/// region, the service and the terminator.
fn signing_key(secret: &str, date: &str, region: &str) -> Hash {
    let date_key = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let region_key = hmac(&date_key, region.as_bytes());
    let service_key = hmac(&region_key, SERVICE.as_bytes());
    hmac(&service_key, TERMINATOR.as_bytes())
}

/// RFC 2104 HMAC-SHA256 with the 64-byte block: a key longer than the block is
/// hashed first, then zero-padded; the inner and outer pads are 0x36 and 0x5c.
fn hmac(key: &[u8], data: &[u8]) -> Hash {
    let key: Vec<u8> = if key.len() > 64 {
        Sha256::digest(key).to_vec()
    } else {
        key.to_vec()
    };
    let mut block = [0u8; 64];
    block[..key.len()].copy_from_slice(&key);
    let inner: Vec<u8> = block.iter().map(|byte| byte ^ 0x36).collect();
    let outer: Vec<u8> = block.iter().map(|byte| byte ^ 0x5c).collect();
    let digest = Sha256::new()
        .chain_update(&inner)
        .chain_update(data)
        .finalize();
    Sha256::new().chain_update(&outer).chain_update(digest).finalize()
}

/// `YYYYMMDD` and `YYYYMMDD'T'HHMMSS'Z'` of a UTC second since the epoch,
/// by the proleptic Gregorian calendar.
pub(crate) fn timestamp(seconds: u64) -> (String, String) {
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    let clock = seconds % 86_400;
    let date = format!("{year:04}{month:02}{day:02}");
    let time = format!("{:02}{:02}{:02}", clock / 3600, (clock % 3600) / 60, clock % 60);
    (date.clone(), format!("{date}T{time}Z"))
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header;

    /// The frozen vector of plan §6, checked against an independent Python
    /// `hmac`/`hashlib` derivation of the same description.
    #[test]
    fn r48_frozen_vector_matches_the_reference_signer() {
        let credentials = Credentials::new("AKIDEXAMPLE", "exampleSecret", Some("SESSIONEXAMPLE"))
            .unwrap();
        let signed = sign(
            "POST",
            &Url::parse("https://bedrock-runtime.us-east-1.amazonaws.com/model/vendor.test-v1%3A0/converse-stream")
                .unwrap(),
            br#"{"messages":[]}"#,
            "us-east-1",
            &credentials,
            UNIX_EPOCH + std::time::Duration::from_secs(1_735_787_045),
        )
        .unwrap();
        assert_eq!(signed.date, "20250102T030405Z");
        assert_eq!(
            signed.payload_hash,
            "5e4ce7b36ba37b78a5d5f9fd08e6b7b54ba6879d651aa46ec9e1d6fa24ebe30a"
        );
        assert_eq!(
            signed.canonical_hash,
            "4fdd7683ddf21626bd8793cd43abe59313e06e810eb6aef2065b83099e408fdf"
        );
        assert_eq!(
            signed.signature,
            "aa0c6340d3fac69a354fcdacda041a46fa6b587f7c93118ff70f2c40c3ffd711"
        );
        assert_eq!(
            signed.headers.get(header::AUTHORIZATION).unwrap(),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20250102/us-east-1/bedrock/aws4_request, \
             SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token, \
             Signature=aa0c6340d3fac69a354fcdacda041a46fa6b587f7c93118ff70f2c40c3ffd711"
        );
        assert_eq!(signed.headers.get("x-amz-date").unwrap(), "20250102T030405Z");
        assert_eq!(
            signed.headers.get("x-amz-content-sha256").unwrap(),
            "5e4ce7b36ba37b78a5d5f9fd08e6b7b54ba6879d651aa46ec9e1d6fa24ebe30a"
        );
        assert_eq!(
            signed.headers.get("x-amz-security-token").unwrap(),
            "SESSIONEXAMPLE"
        );
        for name in ["authorization", "x-amz-security-token"] {
            assert!(
                signed.headers.get(name).unwrap().is_sensitive(),
                "{name}"
            );
        }
        assert_eq!(signed.headers.len(), 4, "nothing else is signed or sent");
    }

    /// No session token, a non-default port, an ARN's encoded slash and a
    /// refreshed timestamp each change exactly what they should.
    #[test]
    fn r48_variants_change_only_what_they_should() {
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_735_787_045);
        let payload = br#"{"messages":[]}"#;
        let at = |host: &str, path: &str| Url::parse(&format!("https://{host}{path}")).unwrap();
        // Without a session the token header is neither signed nor sent.
        let plain = Credentials::new("AKIDEXAMPLE", "exampleSecret", None).unwrap();
        let signed = sign(
            "POST",
            &at(
                "bedrock-runtime.us-east-1.amazonaws.com",
                "/model/vendor.test-v1%3A0/converse-stream",
            ),
            payload,
            "us-east-1",
            &plain,
            now,
        )
        .unwrap();
        assert_eq!(
            signed.canonical_hash,
            "6d46486ff2aceeff9e02e77e1ffe257ff16595db327876e661fb4ced1878924b"
        );
        assert_eq!(
            signed.signature,
            "32a21013235ca77d9bb9d87653f9598946cdf6bc3409349029f8e938de23c387"
        );
        assert!(signed.headers.get("x-amz-security-token").is_none());
        assert_eq!(signed.headers.len(), 3);
        // A non-default port is part of the signed host.
        let port = sign(
            "POST",
            &at("127.0.0.1:8443", "/model/vendor.test-v1%3A0/converse-stream"),
            payload,
            "us-east-1",
            &plain,
            now,
        )
        .unwrap();
        assert_eq!(
            port.canonical_hash,
            "ad22622fff4ebbb0031968ff30375a5aa7bfe4a53749aff978d5a2d14a868bc1"
        );
        assert_eq!(
            port.signature,
            "61cfa323defbb55bd5b86a831217adff907fa2c69496b1fe55920502ea1e207b"
        );
        assert_ne!(port.signature, signed.signature);
        // A default port is not part of it; the ARN's slash signs as `%252F`.
        let default_port = sign(
            "POST",
            &at(
                "bedrock-runtime.us-east-1.amazonaws.com:443",
                "/model/vendor.test-v1%3A0/converse-stream",
            ),
            payload,
            "us-east-1",
            &plain,
            now,
        )
        .unwrap();
        assert_eq!(default_port.signature, signed.signature);
        let session = Credentials::new("AKIDEXAMPLE", "exampleSecret", Some("SESSIONEXAMPLE"))
            .unwrap();
        let arn = sign(
            "POST",
            &at(
                "bedrock-runtime.us-east-1.amazonaws.com",
                "/model/arn%3Aaws%3Abedrock%3Aus-east-1%3A123456789012%3Ainference-profile%2Fus.anthropic.claude-sonnet-4-5-20250929-v1%3A0/converse-stream",
            ),
            payload,
            "us-east-1",
            &session,
            now,
        )
        .unwrap();
        assert_eq!(
            arn.canonical_hash,
            "815d8df6d0a9da254331bc4b25798da0991a1a51c1973973c68a126d5f450007"
        );
        assert_eq!(
            arn.signature,
            "523e05a7a01f541f34d8102596d2318edac2225dbc3b5c7a59419d637e1e0ab3"
        );
        // One second later the scope date, the header and the signature differ.
        let refreshed = sign(
            "POST",
            &at(
                "bedrock-runtime.us-east-1.amazonaws.com",
                "/model/vendor.test-v1%3A0/converse-stream",
            ),
            payload,
            "us-east-1",
            &session,
            now + std::time::Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(refreshed.date, "20250102T030406Z");
        assert_eq!(
            refreshed.signature,
            "ff57d49dbf5a6ab0fc44315cd11842dbd088cb8f9a3e3f181baf43a73f7cac47"
        );
        assert_eq!(refreshed.payload_hash, signed.payload_hash);
        // The route built by the wire layer signs the model id exactly as it
        // travels: encoded once on the wire, once more in the canonical request.
        let root = wire::root(Api::Bedrock, "https://bedrock-runtime.us-east-1.amazonaws.com")
            .unwrap();
        let route = wire::route(
            Api::Bedrock,
            &root,
            "vendor.test-v1:0",
            &Options::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            route.url.path(),
            "/model/vendor.test-v1%3A0/converse-stream"
        );
        let built = sign("POST", &route.url, payload, "us-east-1", &session, now).unwrap();
        assert_eq!(built.signature, "aa0c6340d3fac69a354fcdacda041a46fa6b587f7c93118ff70f2c40c3ffd711");
        assert_eq!(canonical_uri(&route.url), "/model/vendor.test-v1%253A0/converse-stream");
        // A region is required and an invalid one is refused before anything is hashed.
        assert!(sign("POST", &route.url, payload, "us-east", &session, now).is_err());
    }

    /// RFC 4231 cases 1 and 6: the short key and the 131-byte key that must be
    /// hashed first.
    #[test]
    fn hmac_is_rfc_2104_over_sha256() {
        assert_eq!(
            hex(&hmac(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        // A key of exactly the block size is used as is, not hashed first.
        assert_eq!(
            hex(&hmac(
                &[0xaa; 64],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "84332a7580ed3cf75de83c644c8d2c1c262ad90e0190e5c5ae4b82b2102e8e75"
        );
    }

    /// The timestamp is civil UTC: midnight, leap days, the far future and the
    /// epoch itself; the clock never goes before the epoch.
    #[test]
    fn timestamps_are_civil_utc() {
        assert_eq!(timestamp(1_735_787_045).1, "20250102T030405Z");
        assert_eq!(timestamp(0), ("19700101".to_owned(), "19700101T000000Z".to_owned()));
        assert_eq!(timestamp(951_782_400).1, "20000229T000000Z");
        assert_eq!(timestamp(1_709_164_800).1, "20240229T000000Z");
        assert_eq!(timestamp(4_104_637_200).1, "21000126T090000Z");
        assert_eq!(timestamp(86_399).1, "19700101T235959Z");
        let credentials = Credentials::new("AKIDEXAMPLE", "exampleSecret", None).unwrap();
        let url = Url::parse("https://bedrock-runtime.us-east-1.amazonaws.com/model/m/converse-stream")
            .unwrap();
        assert!(
            sign("POST", &url, b"", "us-east-1", &credentials, UNIX_EPOCH - std::time::Duration::from_secs(1))
                .is_err()
        );
    }

    /// Credentials come from the environment as a complete pair; blanks count as
    /// absent, a half pair or a control character is refused, and the values
    /// are offered for redaction.
    #[test]
    fn credentials_are_a_complete_pair_free_of_controls() {
        let lookup = |vars: &[(&str, &str)]| {
            Credentials::from_lookup(|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            })
        };
        let full = lookup(&[
            ("AWS_ACCESS_KEY_ID", " AKIDEXAMPLE "),
            ("AWS_SECRET_ACCESS_KEY", "exampleSecret"),
            ("AWS_SESSION_TOKEN", "  "),
        ])
        .unwrap();
        assert!(full == Credentials::new("AKIDEXAMPLE", "exampleSecret", None).unwrap());
        let session = lookup(&[
            ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
            ("AWS_SECRET_ACCESS_KEY", "exampleSecret"),
            ("AWS_SESSION_TOKEN", " SESSIONEXAMPLE "),
        ])
        .unwrap();
        assert_eq!(session.secrets().collect::<Vec<_>>(), ["AKIDEXAMPLE", "exampleSecret", "SESSIONEXAMPLE"]);
        for vars in [
            vec![],
            vec![("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")],
            vec![("AWS_SECRET_ACCESS_KEY", "exampleSecret")],
            vec![("AWS_ACCESS_KEY_ID", " "), ("AWS_SECRET_ACCESS_KEY", "exampleSecret")],
        ] {
            assert_eq!(lookup(&vars).err().unwrap().to_string(), MISSING_PAIR);
        }
        assert!(
            Credentials::new("AKIDEXAMPLE", "exampleSecret\ninjected", None).is_err(),
            "a control byte never reaches a header"
        );
        assert!(Credentials::new("", "exampleSecret", None).is_err());
        assert!(Credentials::new("AKIDEXAMPLE", "exampleSecret", Some("bad\ttoken")).is_err());
    }

    use super::super::{Api, Options};
}
