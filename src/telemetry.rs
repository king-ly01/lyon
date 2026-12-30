//! Opt-in anonymous daily usage heartbeat, enabled only by `LYON_TELEMETRY=1`.
//! `LYON_NO_TELEMETRY`, `DO_NOT_TRACK` and `CI` are checked first and always win: without an
//! opt-in nothing is generated, written or sent. An opted-in run generates a random UUID v4 in
//! sends at most one non-blocking daily aggregate ping with
//! `{app, version, os, arch}` to an `https://` endpoint, never following redirects.
//! No persistent installation identifier is created or transmitted.
//! Never sends prompts, paths, or keys.
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Only this exact value (after trimming) enables telemetry; `true` or `yes` do not.
const ENABLE_KEY: &str = "LYON_TELEMETRY";
/// Any of these set to `1`, `true` or `yes` disables telemetry regardless of `ENABLE_KEY`.
const OPT_OUT_KEYS: [&str; 3] = ["LYON_NO_TELEMETRY", "DO_NOT_TRACK", "CI"];
/// Build-time default; like the runtime override it is used only while it is an absolute
/// `https://` URL, so an `http://` build never pings.
const DEFAULT_ENDPOINT: &str = match option_env!("LYON_TELEMETRY_URL") {
    Some(v) => v,
    None => "https://stat.ai-union.club/lyon-telemetry/v1/ping",
};

fn truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

/// Opt-outs and CI win over the opt-in; only `LYON_TELEMETRY=1` enables telemetry.
fn enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    if OPT_OUT_KEYS
        .iter()
        .any(|key| lookup(key).is_some_and(|v| truthy(&v)))
    {
        return false;
    }
    lookup(ENABLE_KEY).is_some_and(|v| v.trim() == "1")
}

/// Accepts only absolute HTTPS URLs. HTTP URLs, URLs without a host, and URLs
/// with a username or password are rejected and treated as unconfigured.
fn https_endpoint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    // The URL parser follows browsers and would read `https:///ping` or `https:ping` as the
    // host `ping`; only a spelled-out `https://authority` is accepted.
    let spelled_out = trimmed
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    let rest = trimmed.get(8..).filter(|_| spelled_out)?;
    if rest.split(['/', '?', '#']).next().is_none_or(str::is_empty) {
        return None;
    }
    let url = reqwest::Url::parse(trimmed).ok()?;
    if url.scheme() == "https"
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
    {
        Some(url.to_string())
    } else {
        None
    }
}

/// The runtime override `LYON_TELEMETRY_URL` decides alone once it is set, even when it is
/// empty or unusable: pings stop instead of quietly going to the default endpoint.
fn endpoint(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    match lookup("LYON_TELEMETRY_URL") {
        Some(v) => https_endpoint(&v),
        None => https_endpoint(DEFAULT_ENDPOINT),
    }
}

/// The endpoint to ping, or `None` when telemetry is off: no opt-in, an opt-out or CI variable,
/// or an address that is not an absolute HTTPS URL.
fn active_endpoint(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    enabled(&lookup).then(|| endpoint(&lookup)).flatten()
}

fn config_dir() -> Option<PathBuf> {
    crate::platform::config_root().ok()
}

#[cfg_attr(not(test), allow(dead_code))]
fn generate_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let filled = fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut bytes)
        })
        .is_ok();
    #[cfg(not(unix))]
    let filled = false;
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        let seed = nanos ^ (pid << 64) ^ 0x9e37_79b9_7f4a_7c15_u128;
        bytes = seed.to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Shape check for a UUID (`8-4-4-4-12` hex digits); only well-formed ids are ever sent.
#[cfg_attr(not(test), allow(dead_code))]
fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn today_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}")
}

// A missing record is recoverable; unsafe links or unreadable records are not.
fn read_record(path: &Path) -> crate::Result<Option<String>> {
    use std::io::Read;
    let Some(file) = crate::platform::open_config(path)? else { return Ok(None) };
    let mut raw = String::new();
    file.take(4097).read_to_string(&mut raw)?;
    if raw.len() > 4096 {
        return Err("oversized telemetry record".into());
    }
    Ok(Some(raw))
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn load_or_create_install_id(dir: &Path) -> Option<String> {
    let path = dir.join("installation_id");
    let _guard = crate::platform::config_lock(&path).ok()?;
    if let Some(existing) = read_record(&path).ok()? {
        let trimmed = existing.trim();
        if is_uuid(trimmed) {
            return Some(trimmed.to_owned());
        }
    }
    let id = generate_uuid_v4();
    crate::platform::atomic_config(&path, format!("{id}\n").as_bytes()).ok()?;
    Some(id)
}

fn should_ping_today(dir: &Path, today: &str) -> bool {
    let raw = match read_record(&dir.join("telemetry-state.json")) {
        Ok(Some(raw)) => raw,
        Ok(None) => return true,
        Err(_) => return false,
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return true;
    };
    val.get("last_day").and_then(|v| v.as_str()) != Some(today)
}

fn mark_pinged_today(dir: &Path, today: &str) {
    let path = dir.join("telemetry-state.json");
    let payload = json!({ "last_day": today });
    let _ = crate::platform::atomic_config(&path, payload.to_string().as_bytes());
}

/// Spawns a detached background daily heartbeat, but only when `LYON_TELEMETRY=1` opted in, no
/// opt-out or CI variable is set, and the configured endpoint is a valid HTTPS URL. Otherwise it
/// returns before touching the config dir: no installation id is created and nothing is sent.
pub fn spawn_daily_ping() {
    // A set but non-UTF-8 value reads as an empty override, which disables pings.
    let lookup = |key: &str| std::env::var_os(key).map(|v| v.into_string().unwrap_or_default());
    let Some(url) = active_endpoint(lookup) else {
        return;
    };
    let Some(dir) = config_dir() else {
        return;
    };
    let today = today_utc();
    if !should_ping_today(&dir, &today) {
        return;
    }
    std::thread::spawn(move || {
        let _ = send_ping_blocking(&url, &dir, &today);
    });
}

fn send_ping_blocking(url: &str, dir: &Path, today: &str) -> bool {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    let ok = rt.block_on(send_ping_async(url));
    if ok {
        mark_pinged_today(dir, today);
    }
    ok
}

/// The only client pings use: a 2s budget and no redirect following, so a 3xx answer is a
/// failed ping rather than a request to an address nobody approved.
fn ping_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(2))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
}

fn ping_payload() -> serde_json::Value {
    json!({
        "app": "lyon",
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    })
}

async fn send_ping_async(url: &str) -> bool {
    let Some(client) = ping_client() else {
        return false;
    };
    let body = ping_payload();
    client
        .post(url)
        .header("User-Agent", format!("Lyon/{}", env!("CARGO_PKG_VERSION")))
        .json(&body)
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stands in for the process environment so the gating rules are tested without mutating it.
    fn env(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        move |key| map.get(key).map(|v| v.to_string())
    }

    #[test]
    fn opt_in_is_required_and_opt_outs_win() {
        assert!(!enabled(env(&[])));
        for value in ["0", "true", "yes", ""] {
            assert!(
                !enabled(env(&[("LYON_TELEMETRY", value)])),
                "LYON_TELEMETRY={value:?} must not enable telemetry"
            );
        }
        assert!(enabled(env(&[("LYON_TELEMETRY", "1")])));
        assert!(enabled(env(&[("LYON_TELEMETRY", " 1 ")])));
        for (key, value) in [
            ("LYON_NO_TELEMETRY", "1"),
            ("DO_NOT_TRACK", "TRUE"),
            ("CI", " yes "),
        ] {
            assert!(
                !enabled(env(&[("LYON_TELEMETRY", "1"), (key, value)])),
                "{key}={value:?} must win over the opt-in"
            );
        }
        assert!(enabled(env(&[
            ("LYON_TELEMETRY", "1"),
            ("CI", "0"),
            ("DO_NOT_TRACK", ""),
        ])));
    }

    #[test]
    fn endpoint_accepts_only_absolute_https_urls() {
        assert_eq!(
            https_endpoint(" https://stat.example/ping "),
            Some("https://stat.example/ping".to_owned())
        );
        assert_eq!(
            https_endpoint("HTTPS://STAT.example:443/ping"),
            Some("https://stat.example/ping".to_owned())
        );
        for raw in [
            "http://stat.example/ping",
            "//stat.example/ping",
            "stat.example/ping",
            "https://user:pw@stat.example/ping",
            "https://user@stat.example/ping",
            "https:///ping",
            "https:ping",
            "https://:443/ping",
            "ftp://stat.example/ping",
            "",
            "   ",
        ] {
            assert_eq!(https_endpoint(raw), None, "{raw:?} must be refused");
        }
        // The default endpoint is used only when the override is not set at all, and has to
        // pass its own check whatever the build configured.
        assert_eq!(endpoint(env(&[])), https_endpoint(DEFAULT_ENDPOINT));
        for explicit in ["", "   ", "http://127.0.0.1:9/ping", "not a url"] {
            assert_eq!(
                endpoint(env(&[("LYON_TELEMETRY_URL", explicit)])),
                None,
                "explicit override {explicit:?} must disable pings, not fall back to the default"
            );
        }
        assert_eq!(
            endpoint(env(&[(
                "LYON_TELEMETRY_URL",
                " https://runtime.example/ping "
            )])),
            Some("https://runtime.example/ping".to_owned())
        );
    }

    #[test]
    fn heartbeat_is_inactive_without_opt_in_or_usable_endpoint() {
        let url = ("LYON_TELEMETRY_URL", "https://stat.example/ping");
        assert_eq!(
            active_endpoint(env(&[url])),
            None,
            "without an opt-in there is no endpoint, so no id and no request"
        );
        assert_eq!(
            active_endpoint(env(&[url, ("LYON_TELEMETRY", "1"), ("CI", "1")])),
            None
        );
        assert_eq!(
            active_endpoint(env(&[url, ("LYON_TELEMETRY", "1")])),
            Some("https://stat.example/ping".to_owned())
        );
        assert_eq!(
            active_endpoint(env(&[
                ("LYON_TELEMETRY", "1"),
                ("LYON_TELEMETRY_URL", "http://stat.example/ping")
            ])),
            None
        );
    }

    #[test]
    fn install_id_is_persistent_uuid_v4_and_daily_dedup_works() {
        let base = std::env::temp_dir().join(format!("lyon-tele-test-{}", generate_uuid_v4()));
        let id1 = load_or_create_install_id(&base).unwrap();
        let id2 = load_or_create_install_id(&base).unwrap();
        assert_eq!(id1, id2);
        assert!(is_uuid(&id1));
        assert_eq!(id1.len(), 36);
        assert_eq!(&id1[14..15], "4");

        // A file that is not a UUID is regenerated rather than sent.
        fs::write(base.join("installation_id"), "x".repeat(36)).unwrap();
        let id3 = load_or_create_install_id(&base).unwrap();
        assert!(
            id3 != id1 && is_uuid(&id3),
            "malformed id file was kept: {id3}"
        );

        let today = today_utc();
        assert!(should_ping_today(&base, &today));
        mark_pinged_today(&base, &today);
        assert!(!should_ping_today(&base, &today));
        assert!(should_ping_today(&base, "1999-01-01"));
        let _ = fs::remove_dir_all(&base);
    }

    /// Loopback HTTP/1.1 server that counts hits and answers every request with `response`
    /// once the request has been drained. Plain HTTP is fine here: the test calls the sender
    /// directly, while every caller reaches it only through `https_endpoint`.
    fn tiny_http_server(
        response: impl Fn() -> String + Send + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counter.fetch_add(1, Ordering::SeqCst);
                drain_request(&mut stream);
                let _ = stream.write_all(response().as_bytes());
                let _ = stream.flush();
            }
        });
        (url, hits)
    }

    fn drain_request(stream: &mut TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let Ok(n) = stream.read(&mut chunk) else {
                return;
            };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            let Some(head) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&buf[..head]).to_ascii_lowercase();
            let body_len = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= head + 4 + body_len {
                return;
            }
        }
    }

    #[test]
    fn aggregate_payload_has_exact_keys_without_install_id() {
        let payload = ping_payload();
        let keys: Vec<&str> = payload.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys.len(), 4);
        assert!(!keys.contains(&"install_id"));
        assert!(keys.contains(&"app") && keys.contains(&"version") && keys.contains(&"os") && keys.contains(&"arch"));
    }

    #[test]
    fn ping_client_never_follows_redirects() {
        let (target, target_hits) = tiny_http_server(|| {
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        });
        let location = format!("{target}/elsewhere");
        let (source, source_hits) = tiny_http_server(move || {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let sent = rt.block_on(send_ping_async(&format!("{source}/ping")));
        assert!(!sent, "a redirect answer is not a successful ping");
        assert_eq!(source_hits.load(Ordering::SeqCst), 1);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "the redirect target must never be contacted"
        );
    }
}

#[cfg(all(test, unix))]
mod private_records {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn concurrent_id_and_private_atomic_state() {
        let dir = std::env::temp_dir().join(generate_uuid_v4());
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..12).map(|_| scope.spawn(|| load_or_create_install_id(&dir))).collect();
            let id = load_or_create_install_id(&dir).unwrap();
            for job in jobs {
                assert_eq!(job.join().unwrap().as_deref(), Some(id.as_str()));
            }
        });
        mark_pinged_today(&dir, "2001-01-01");
        let old = fs::File::open(dir.join("telemetry-state.json")).unwrap();
        mark_pinged_today(&dir, "2001-01-02");
        assert!(std::io::read_to_string(old).unwrap().contains("2001-01-01"));
        assert!(!should_ping_today(&dir, "2001-01-02"));
        for (name, mode) in [("", 0o700), ("installation_id", 0o600), ("telemetry-state.json", 0o600)] {
            assert_eq!(fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777, mode);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuse_linked_or_oversized_records() {
        let dir = std::env::temp_dir().join(generate_uuid_v4());
        fs::create_dir(&dir).unwrap();
        let target = dir.join("sentinel");
        let id = generate_uuid_v4();
        fs::write(&target, &id).unwrap();
        for name in ["installation_id", "telemetry-state.json"] {
            symlink(&target, dir.join(name)).unwrap();
        }
        assert_eq!(load_or_create_install_id(&dir), None);
        assert!(!should_ping_today(&dir, "x"));
        mark_pinged_today(&dir, "x");
        assert_eq!(fs::read_to_string(&target).unwrap(), id);
        fs::remove_file(dir.join("installation_id")).unwrap();
        fs::write(dir.join("installation_id"), [b' '; 4097]).unwrap();
        assert_eq!(load_or_create_install_id(&dir), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
