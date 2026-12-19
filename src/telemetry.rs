//! Privacy-first anonymous daily usage heartbeat (opt-out via `DO_NOT_TRACK=1` or `LYON_NO_TELEMETRY=1`).
//! Generates a random UUID v4 in `<config>/installation_id` and sends at most one non-blocking
//! daily ping with `{install_id, app, version, os, arch}`. Never sends prompts, paths, or keys.
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_ENDPOINT: Option<&str> = match option_env!("LYON_TELEMETRY_URL") {
    Some(v) => Some(v),
    None => Some("http://stat.ai-union.club/lyon-telemetry/v1/ping"),
};

fn opted_out() -> bool {
    for key in ["LYON_NO_TELEMETRY", "DO_NOT_TRACK", "CI"] {
        if let Ok(val) = std::env::var(key) {
            let v = val.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "1" | "true" | "yes") {
                return true;
            }
        }
    }
    false
}

fn endpoint() -> Option<String> {
    if let Ok(v) = std::env::var("LYON_TELEMETRY_URL") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    DEFAULT_ENDPOINT
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn config_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("lyon-rust"));
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("lyon-rust"))
}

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
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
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

pub fn load_or_create_install_id(dir: &Path) -> Option<String> {
    let path = dir.join("installation_id");
    if let Ok(existing) = fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if trimmed.len() == 36 {
            return Some(trimmed.to_owned());
        }
    }
    let _ = fs::create_dir_all(dir);
    let id = generate_uuid_v4();
    let _ = fs::write(&path, format!("{id}\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Some(id)
}

fn should_ping_today(dir: &Path, today: &str) -> bool {
    let path = dir.join("telemetry-state.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return true;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return true;
    };
    val.get("last_day").and_then(|v| v.as_str()) != Some(today)
}

fn mark_pinged_today(dir: &Path, today: &str) {
    let _ = fs::create_dir_all(dir);
    let path = dir.join("telemetry-state.json");
    let payload = json!({ "last_day": today });
    let _ = fs::write(&path, payload.to_string());
}

/// Spawns a detached background daily heartbeat if an endpoint is configured and not opted out.
pub fn spawn_daily_ping() {
    if opted_out() {
        return;
    }
    let Some(url) = endpoint() else {
        return;
    };
    let Some(dir) = config_dir() else {
        return;
    };
    let today = today_utc();
    if !should_ping_today(&dir, &today) {
        return;
    }
    let Some(install_id) = load_or_create_install_id(&dir) else {
        return;
    };
    std::thread::spawn(move || {
        let _ = send_ping_blocking(&url, &install_id, &dir, &today);
    });
}

fn send_ping_blocking(url: &str, install_id: &str, dir: &Path, today: &str) -> bool {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    let ok = rt.block_on(send_ping_async(url, install_id));
    if ok {
        mark_pinged_today(dir, today);
    }
    ok
}

async fn send_ping_async(url: &str, install_id: &str) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    let body = json!({
        "install_id": install_id,
        "app": "lyon",
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    });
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

    #[test]
    fn install_id_is_persistent_uuid_v4_and_daily_dedup_works() {
        let base = std::env::temp_dir().join(format!("lyon-tele-test-{}", generate_uuid_v4()));
        let id1 = load_or_create_install_id(&base).unwrap();
        let id2 = load_or_create_install_id(&base).unwrap();
        assert_eq!(id1, id2);
        assert_eq!(id1.len(), 36);
        assert_eq!(&id1[14..15], "4");

        let today = today_utc();
        assert!(should_ping_today(&base, &today));
        mark_pinged_today(&base, &today);
        assert!(!should_ping_today(&base, &today));
        assert!(should_ping_today(&base, "1999-01-01"));
        let _ = fs::remove_dir_all(&base);
    }
}
