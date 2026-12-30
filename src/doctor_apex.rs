//! Apex v2 environment doctor: `lyon-rust doctor --apex [--json]`.
//!
//! Six checks, three of them core: the 4-OS sandbox capability reported by `lyon-sandbox`,
//! the `LYON_TELEMETRY=off` privacy gate, `lyon-contracts` schema + `SessionBridge v1`,
//! sidecar discovery (`lyon-desktopd`, `lyon-live-panel`), `v0.38.x` migration readiness,
//! and the compiled workspace features. Core checks may `WARN`; only `FAIL` fails the run.

use crate::Result;
use lyon_ai::{TELEMETRY_ENV, TelemetryGate};
use lyon_sandbox::{CapabilityReport, SandboxProfile};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const LIVE_PANEL_ENV: &str = "LYON_LIVE_PANEL_BIN";
const LIVE_PANEL_NAME: &str = "lyon-live-panel";
const SIDECAR_NAMES: [&str; 2] = ["lyon-desktopd", LIVE_PANEL_NAME];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Grade {
    Pass,
    Warn,
    Fail,
}

impl Grade {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Check {
    pub id: &'static str,
    pub title: String,
    pub grade: Grade,
    pub core: bool,
    pub detail: String,
    pub data: Value,
}

impl Check {
    fn json(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "grade": self.grade.label(),
            "core": self.core,
            "detail": self.detail,
            "data": self.data,
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Report {
    pub config_dir: PathBuf,
    pub apex: bool,
    pub checks: Vec<Check>,
    pub core_ok: bool,
}

/// Environment inputs, injected so tests never touch the process environment.
pub(crate) struct Probe {
    pub telemetry: Option<String>,
    pub do_not_track: bool,
    pub no_telemetry: bool,
    pub live_panel_bin: Option<String>,
    pub desktopd: Option<PathBuf>,
}

impl Probe {
    pub(crate) fn from_process() -> Self {
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
        Self {
            telemetry: std::env::var(TELEMETRY_ENV).ok(),
            do_not_track: env("DO_NOT_TRACK").is_some(),
            no_telemetry: env("LYON_NO_TELEMETRY").is_some(),
            live_panel_bin: std::env::var_os(LIVE_PANEL_ENV)
                .filter(|v| !v.is_empty())
                .map(|v| v.to_string_lossy().into_owned()),
            desktopd: lyon_desktop_client::discover_desktopd_binary(),
        }
    }
}

pub(crate) fn inspect(config_dir: &Path, apex: bool, probe: &Probe) -> Report {
    let checks = vec![
        sandbox_check(),
        privacy_check(probe),
        contracts_check(),
        sidecar_check(probe),
        migration_check(config_dir),
        features_check(),
    ];
    let core_ok = checks.iter().filter(|c| c.core).all(|c| c.grade != Grade::Fail);
    Report { config_dir: config_dir.to_path_buf(), apex, checks, core_ok }
}

fn sandbox_check() -> Check {
    let report = CapabilityReport::collect();
    let (grade, detail) = sandbox_grade(report.profile, report.available, &report.reason, runtime_backend());
    let wsl_boundary = report.wsl.as_ref().map(|info| {
        let boundary = lyon_sandbox::WslPathBoundary::new(info.clone()).allow_drive('c');
        json!({
            "generation": format!("{:?}", info.generation),
            "in_wsl": info.in_wsl(),
            "drive_c_probe": format!("{:?}", boundary.check("/mnt/c/Users")),
            "unc_share_denied": matches!(
                boundary.check("\\\\wsl$\\Ubuntu\\etc\\shadow"),
                lyon_sandbox::wsl2::BoundaryVerdict::Denied(_)
            ),
            "disallowed_drive_denied": matches!(
                boundary.check("/mnt/d/secrets"),
                lyon_sandbox::wsl2::BoundaryVerdict::Denied(_)
            ),
        })
    });
    Check {
        id: "sandbox",
        title: "4-OS sandbox capability".into(),
        grade,
        core: true,
        detail,
        data: json!({
            "os": report.os,
            "profile": report.profile.map(profile_label),
            "available": report.available,
            "runtime_backend": runtime_backend(),
            "reason": report.reason,
            "tools": report.tools.iter().map(|(name, ok)| json!({"name": name, "present": ok})).collect::<Vec<_>>(),
            "wsl_path_boundary": wsl_boundary,
            "linux_bwrap": cfg!(target_os = "linux") && lyon_sandbox::capability::program_on_path("bwrap"),
            "linux_landlock": cfg!(target_os = "linux") && lyon_sandbox::capability::landlock_lsm_present(),
        }),
    }
}

/// The backend the shell really uses for `workspace-write` here; the crate profile is
/// only a claim until this agrees with it.
fn runtime_backend() -> &'static str {
    crate::sandbox::SandboxPolicy::WorkspaceWrite.backend()
}

/// A profile passes only when the host backend the shell uses agrees; otherwise the
/// check says what runs instead of claiming the default works.
fn sandbox_grade(
    profile: Option<SandboxProfile>,
    available: bool,
    reason: &str,
    runtime_backend: &str,
) -> (Grade, String) {
    const FALLBACK: &str = "; use --sandbox dev-restricted (environment only, no isolation) or --sandbox off";
    match (profile, available) {
        (Some(_), true) if runtime_backend == "unavailable" => (
            Grade::Warn,
            format!("profile reported ready but the runtime backend for workspace-write is unavailable on this host{FALLBACK}"),
        ),
        (Some(_), true) if runtime_backend == "seatbelt" && !reason.contains("Seatbelt") && !reason.contains("seatbelt") => {
            (Grade::Pass, format!("{reason}; Seatbelt also refuses TIOCSTI, job-creation, appleevent-send and credential files"))
        }
        (Some(_), true) => (Grade::Pass, reason.to_owned()),
        (Some(profile), false) => (
            Grade::Warn,
            format!("{} profile ready, host backend missing: {reason}{FALLBACK}", profile_label(profile)),
        ),
        (None, _) => (Grade::Fail, reason.to_owned()),
    }
}

#[cfg(test)]
#[test]
fn doctor_apex_sandbox_probe_is_honest() {
    let windows = sandbox_grade(Some(SandboxProfile::WindowsAppContainer), true, "appcontainer ready", "unavailable");
    assert!(matches!(windows.0, Grade::Warn) && windows.1.contains("dev-restricted"), "{:?}", windows.0);
    let linux = sandbox_grade(Some(SandboxProfile::LinuxLandlockSeccomp), true, "landlock ABI 3", "landlock");
    assert!(matches!(linux.0, Grade::Pass) && linux.1 == "landlock ABI 3");
    let missing = sandbox_grade(Some(SandboxProfile::MacOsSeatbelt), false, "no sandbox-exec", "unavailable");
    assert!(matches!(missing.0, Grade::Warn) && missing.1.contains("macos-seatbelt"));
    assert!(matches!(sandbox_grade(None, false, "none", "unavailable").0, Grade::Fail));
}

fn profile_label(profile: SandboxProfile) -> &'static str {
    match profile {
        SandboxProfile::LinuxLandlockSeccomp => "linux-landlock-seccomp",
        SandboxProfile::MacOsSeatbelt => "macos-seatbelt",
        SandboxProfile::WindowsAppContainer => "windows-appcontainer",
        SandboxProfile::Wsl2Bridge => "wsl2-path-bridge",
    }
}

fn privacy_check(probe: &Probe) -> Check {
    let gate = TelemetryGate::from_env(probe.telemetry.as_deref());
    let enabled = gate.is_enabled() && !probe.do_not_track && !probe.no_telemetry;
    let raw = probe.telemetry.clone().unwrap_or_else(|| "unset".into());
    let (grade, detail) = if enabled {
        (Grade::Warn, format!("opt-in telemetry enabled ({TELEMETRY_ENV}={raw}); local-only gate not active"))
    } else {
        (Grade::Pass, format!("local-only, zero outbound telemetry ({TELEMETRY_ENV}={raw})"))
    };
    Check {
        id: "privacy",
        title: "LYON_TELEMETRY=off privacy gate".into(),
        grade,
        core: true,
        detail,
        data: json!({
            "env": raw,
            "gate": gate.privacy_label(),
            "outbound_allowed": enabled,
            "do_not_track": probe.do_not_track,
            "no_telemetry": probe.no_telemetry,
        }),
    }
}

const CONTRACT_DOMAINS: [(&str, &[&str]); 9] = [
    ("steering", lyon_contracts::steering::TYPES),
    ("acp_jsonrpc", lyon_contracts::acp_jsonrpc::TYPES),
    ("tool_router", lyon_contracts::tool_router::TYPES),
    ("plugins", lyon_contracts::plugins::TYPES),
    ("desktop", lyon_contracts::desktop::TYPES),
    ("codeintel", lyon_contracts::codeintel::TYPES),
    ("memory_dag", lyon_contracts::memory_dag::TYPES),
    ("msghub_reme", lyon_contracts::msghub_reme::TYPES),
    ("live_session", lyon_contracts::live_session::TYPES),
];

fn contracts_check() -> Check {
    let handshake = json!({
        "negotiated_v": 1,
        "host_version": env!("CARGO_PKG_VERSION"),
        "capabilities": ["steer", "approve"],
        "accepted": true,
    });
    let descriptor = lyon_contracts::live_session::LiveDescriptor {
        session_id: "lyon-doctor-probe".into(),
        min_bridge_v: 1,
        max_bridge_v: 2,
        capabilities: vec!["steer".into()],
        execution_mode: lyon_contracts::desktop::ExecutionMode::CopilotGuide,
        hide_mode: "hidden".into(),
        remote_relay_url: None,
    };
    let descriptor_payload = serde_json::to_value(&descriptor).unwrap_or(Value::Null);
    let accepted = lyon_contracts::validate("live_session", "BridgeHandshakeResponse", &handshake);
    let shape = lyon_contracts::validate("live_session", "LiveDescriptor", &descriptor_payload);
    let rejected = lyon_contracts::validate(
        "live_session",
        "BridgeHandshakeResponse",
        &json!({"negotiated_v": 0, "host_version": "", "accepted": true}),
    );
    let types: usize = CONTRACT_DOMAINS.iter().map(|(_, list)| list.len()).sum();
    let invariants = lyon_contracts::ACTIVE_TOOLS_MIN >= 1
        && lyon_contracts::ACTIVE_TOOLS_MIN <= lyon_contracts::ACTIVE_TOOLS_TARGET_MIN
        && lyon_contracts::ACTIVE_TOOLS_TARGET_MIN <= lyon_contracts::ACTIVE_TOOLS_MAX
        && lyon_contracts::STEERING_QUEUE_CAPACITY == 16
        && lyon_contracts::DIAGNOSTICS_BUDGET_MAX_MS == 300;
    let (grade, detail) = match (&accepted, &shape, rejected.is_err(), invariants) {
        (Ok(()), Ok(()), true, true) => (
            Grade::Pass,
            format!("{} contract domains, {types} types; SessionBridge v1 handshake validates", CONTRACT_DOMAINS.len()),
        ),
        _ => (
            Grade::Fail,
            format!("contract validation drift: handshake={accepted:?} shape={shape:?} invariants={invariants}"),
        ),
    };
    Check {
        id: "contracts",
        title: "lyon-contracts schema + SessionBridge v1".into(),
        grade,
        core: true,
        detail,
        data: json!({
            "schema_manifest_version": 1,
            "domains": CONTRACT_DOMAINS.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            "domain_count": CONTRACT_DOMAINS.len(),
            "type_count": types,
            "bridge_version_min": 1,
            "bridge_version_max": 2,
            "handshake_v1_valid": accepted.is_ok(),
            "invalid_handshake_rejected": rejected.is_err(),
            "invariants_ok": invariants,
        }),
    }
}

fn sidecar_check(probe: &Probe) -> Check {
    let desktopd = probe.desktopd.as_ref().map(|path| sidecar_status(path));
    let live = locate_live_panel(probe).map(|path| sidecar_status(&path));
    let insecure = [&desktopd, &live]
        .into_iter()
        .flatten()
        .any(|status| status["secure"] == json!(false));
    let present = usize::from(desktopd.is_some()) + usize::from(live.is_some());
    let (grade, detail) = if insecure {
        (Grade::Fail, "a discovered sidecar binary failed the ownership/permission check".to_string())
    } else if present == SIDECAR_NAMES.len() {
        (Grade::Pass, "lyon-desktopd and lyon-live-panel discovered and validated".to_string())
    } else {
        (
            Grade::Warn,
            format!("{present}/{} sidecars present; missing: {}", SIDECAR_NAMES.len(), missing(&desktopd, &live)),
        )
    };
    Check {
        id: "sidecars",
        title: "lyon-desktopd + lyon-live-panel discovery".into(),
        grade,
        core: false,
        detail,
        data: json!({
            "lyon_desktopd": desktopd,
            "lyon_live_panel": live,
            "ipc_path": lyon_desktop_client::default_ipc_path().display().to_string(),
            "transport": if cfg!(windows) { "named-pipe" } else { "unix-socket" },
        }),
    }
}

fn missing(desktopd: &Option<Value>, live: &Option<Value>) -> String {
    let mut names = Vec::new();
    if desktopd.is_none() {
        names.push(SIDECAR_NAMES[0]);
    }
    if live.is_none() {
        names.push(SIDECAR_NAMES[1]);
    }
    names.join(", ")
}

fn locate_live_panel(probe: &Probe) -> Option<PathBuf> {
    let file = format!("{LIVE_PANEL_NAME}{}", std::env::consts::EXE_SUFFIX);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(raw) = probe.live_panel_bin.as_ref() {
        candidates.push(PathBuf::from(raw));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(&file));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).filter(|d| d.is_absolute()).map(|d| d.join(&file)));
    }
    candidates.into_iter().find(|candidate| sidecar_status(candidate)["secure"] == json!(true))
}

/// Read-only inspection: absolute path, regular file, no symlink hop, no group/other write.
fn sidecar_status(path: &Path) -> Value {
    let absolute = path.is_absolute();
    let meta = std::fs::symlink_metadata(path);
    let mut problems: Vec<String> = Vec::new();
    if !absolute {
        problems.push("path is not absolute".into());
    }
    let (exists, regular, symlink, executable, world_writable) = match &meta {
        Err(error) => {
            problems.push(format!("{error}"));
            (false, false, false, false, false)
        }
        Ok(meta) => {
            let symlink = meta.file_type().is_symlink();
            let regular = meta.file_type().is_file();
            if symlink {
                problems.push("refusing a symlink sidecar".into());
            }
            if !regular {
                problems.push("sidecar is not a regular file".into());
            }
            let (executable, world_writable) = executable_bits(meta);
            if !executable {
                problems.push("sidecar is not executable".into());
            }
            if world_writable {
                problems.push("sidecar is group/world writable".into());
            }
            (true, regular, symlink, executable, world_writable)
        }
    };
    json!({
        "path": path.display().to_string(),
        "exists": exists,
        "regular_file": regular,
        "symlink": symlink,
        "executable": executable,
        "world_writable": world_writable,
        "secure": absolute && exists && regular && !symlink && executable && !world_writable,
        "problems": problems,
    })
}

#[cfg(unix)]
fn executable_bits(meta: &std::fs::Metadata) -> (bool, bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode();
    (mode & 0o111 != 0, mode & 0o022 != 0)
}

#[cfg(not(unix))]
fn executable_bits(meta: &std::fs::Metadata) -> (bool, bool) {
    (meta.is_file(), false)
}

fn migration_check(config_dir: &Path) -> Check {
    let ready = crate::migrate_v038::readiness(config_dir);
    let mut problems = Vec::new();
    let mut verified = false;
    if ready.already_migrated {
        match crate::migrate_v038::verify_v038(config_dir) {
            Ok(report) if report.ok => verified = true,
            Ok(report) => problems.extend(report.problems),
            Err(error) => problems.push(error),
        }
    }
    let (grade, detail) = if ready.already_migrated && verified {
        (Grade::Pass, "v0.38.x state already migrated to Apex v2 and verified lossless".to_string())
    } else if ready.already_migrated {
        (Grade::Fail, format!("Apex v2 migration failed verification: {}", problems.join("; ")))
    } else if ready.has_v038 {
        (
            Grade::Warn,
            format!("{} pending v0.38.x artifact(s): run `lyon-rust --migrate-v038 --dry-run`", ready.pending.len()),
        )
    } else {
        (Grade::Pass, "no v0.38.x state awaiting migration".to_string())
    };
    Check {
        id: "migration",
        title: "v0.38.x → Apex v2 migration readiness".into(),
        grade,
        core: true,
        detail,
        data: json!({
            "config_dir": config_dir.display().to_string(),
            "has_v038": ready.has_v038,
            "already_migrated": ready.already_migrated,
            "backup_present": ready.backup_present,
            "pending": ready.pending,
            "lossless_verified": verified,
            "problems": problems,
            "source_schema": crate::migrate_v038::SOURCE_SCHEMA,
            "target_dir": crate::migrate_v038::V2_DIR,
            "backup_dir": crate::migrate_v038::BACKUP_DIR,
        }),
    }
}

fn features_check() -> Check {
    let features = [
        ("codeintel", cfg!(feature = "codeintel")),
        ("memory", cfg!(feature = "memory")),
        ("compiler", cfg!(feature = "compiler")),
        ("p5", cfg!(feature = "p5")),
    ];
    let missing: Vec<&str> = features.iter().filter(|(_, on)| !*on).map(|(name, _)| *name).collect();
    let (grade, detail) = if missing.is_empty() {
        (Grade::Pass, "all workspace features compiled in".to_string())
    } else {
        (Grade::Warn, format!("features not compiled in: {}", missing.join(", ")))
    };
    Check {
        id: "features",
        title: "workspace features".into(),
        grade,
        core: false,
        detail,
        data: json!({
            "features": features.iter().map(|(name, on)| json!({"name": name, "enabled": on})).collect::<Vec<_>>(),
            "missing": missing,
        }),
    }
}

impl Report {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "component": "lyon-rust",
            "version": env!("CARGO_PKG_VERSION"),
            "apex": self.apex,
            "config_dir": self.config_dir.display().to_string(),
            "core_ok": self.core_ok,
            "checks": self.checks.iter().map(Check::json).collect::<Vec<_>>(),
        })
    }

    pub(crate) fn text(&self) -> String {
        let mut out = format!("lyon-rust {} · apex doctor\n", env!("CARGO_PKG_VERSION"));
        for check in &self.checks {
            out.push_str(&format!(
                "[{}] {:<10} {} — {}\n",
                check.grade.label(),
                check.id,
                if check.core { "core" } else { "info" },
                check.detail
            ));
        }
        let failed = self.checks.iter().filter(|c| c.core && c.grade == Grade::Fail).count();
        out.push_str(&format!(
            "core_ok: {} ({failed} failing core check(s))\n",
            if self.core_ok { "yes" } else { "no" }
        ));
        out
    }
}

/// `lyon-rust doctor --apex [--json]`. Core failures are reported on stderr through `Err`.
pub(crate) fn run_cli(apex: bool, json: bool) -> Result<()> {
    let config_dir = crate::platform::config_root()?;
    let probe = Probe::from_process();
    let report = inspect(&config_dir, apex, &probe);
    if json {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.text());
    }
    if report.core_ok {
        Ok(())
    } else {
        Err("apex doctor: core checks failed".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline_probe(telemetry: Option<&str>) -> Probe {
        Probe {
            telemetry: telemetry.map(str::to_owned),
            do_not_track: true,
            no_telemetry: true,
            live_panel_bin: None,
            desktopd: None,
        }
    }

    fn opt_in_probe() -> Probe {
        Probe { telemetry: Some("1".into()), do_not_track: false, no_telemetry: false, ..offline_probe(None) }
    }

    fn scratch(tag: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lyon-doctor-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn apex_doctor_reports_all_six_checks_as_clean_json() {
        let dir = scratch("json");
        let report = inspect(&dir, true, &offline_probe(Some("off")));
        let json = report.to_json();
        assert_eq!(json["core_ok"], json!(true), "{}", report.text());
        assert_eq!(json["apex"], json!(true));
        let ids: Vec<&str> = json["checks"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["sandbox", "privacy", "contracts", "sidecars", "migration", "features"]);
        assert_eq!(json["checks"][1]["grade"], json!("PASS"));
        assert_eq!(json["checks"][2]["data"]["domain_count"], json!(9));
        assert_eq!(json["checks"][2]["data"]["handshake_v1_valid"], json!(true));
        assert_eq!(json["checks"][2]["data"]["invalid_handshake_rejected"], json!(true));
        assert_ne!(json["checks"][0]["grade"], json!("FAIL"));
        assert_eq!(json["checks"][4]["grade"], json!("PASS"));
        let text = report.text();
        assert!(text.contains("core_ok: yes") && text.contains("sandbox"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn telemetry_opt_in_warns_and_tampered_migration_fails_core() {
        let dir = scratch("tamper");
        let profile = dir.join("profiles.json");
        std::fs::write(&profile, br#"{"default":"main","profiles":{"main":{"base_url":"https://api.openai.com/v1","model":"gpt-5"}}}"#).unwrap();
        crate::migrate_v038::migrate_v038(&dir, false).unwrap();
        let clean = inspect(&dir, true, &opt_in_probe());
        assert_eq!(clean.checks[1].grade, Grade::Warn, "opt-in telemetry must warn");
        assert_eq!(clean.checks[4].grade, Grade::Pass);
        assert!(clean.core_ok);
        let migrated = dir.join(crate::migrate_v038::V2_DIR).join("profiles.json");
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&migrated).unwrap()).unwrap();
        doc["source"]["profiles"]["main"]["model"] = json!("tampered");
        std::fs::write(&migrated, serde_json::to_vec(&doc).unwrap()).unwrap();
        let broken = inspect(&dir, true, &offline_probe(Some("off")));
        assert_eq!(broken.checks[4].grade, Grade::Fail);
        assert!(!broken.core_ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidecar_status_rejects_symlinks_and_world_writable_binaries() {
        let dir = scratch("sidecar");
        let binary = dir.join("lyon-live-panel");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(sidecar_status(&binary)["secure"], json!(true));
        let link = dir.join("link");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::os::unix::fs::symlink(&binary, &link).unwrap();
            assert_eq!(sidecar_status(&link)["secure"], json!(false));
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
            let open = sidecar_status(&binary);
            assert_eq!(open["secure"], json!(false));
            assert_eq!(open["world_writable"], json!(true));
        }
        assert_eq!(sidecar_status(Path::new("relative/lyon-desktopd"))["secure"], json!(false));
        let mut probe = offline_probe(Some("off"));
        probe.live_panel_bin = Some(dir.join("absent").display().to_string());
        let report = inspect(&dir, true, &probe);
        assert_eq!(report.checks[3].id, "sidecars");
        assert_ne!(report.checks[3].grade, Grade::Fail);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
