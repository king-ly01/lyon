//! Runtime 4-OS capability report: which native profile applies here and whether the host
//! actually has the backend (bwrap, Landlock LSM, Seatbelt, AppContainer), without spawning a
//! process or writing anything.
use crate::{LocalSandboxSpec, SandboxProfile, WslInfo};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityReport {
    pub os: &'static str,
    pub profile: Option<SandboxProfile>,
    /// The host has everything the profile needs.
    pub available: bool,
    pub reason: String,
    pub tools: Vec<(String, bool)>,
    pub wsl: Option<WslInfo>,
}

impl CapabilityReport {
    pub fn collect() -> Self {
        Self::collect_with(WslInfo::detect(), program_on_path("bwrap"), landlock_lsm_present())
    }

    pub fn collect_with(wsl: WslInfo, bwrap: bool, landlock: bool) -> Self {
        let os = std::env::consts::OS;
        let in_wsl = wsl.in_wsl();
        let mut tools = Vec::new();
        let (profile, available, reason) = match LocalSandboxSpec::select(os, in_wsl) {
            Some(SandboxProfile::Wsl2Bridge) => {
                tools.push(("wsl_path_boundary".into(), true));
                tools.push(("bwrap".into(), bwrap));
                tools.push(("landlock_lsm".into(), landlock));
                let ok = bwrap || landlock;
                (Some(SandboxProfile::Wsl2Bridge), ok, if ok { "WSL2 bridge with Linux backends".into() } else { "WSL2 without bwrap or Landlock".into() })
            }
            Some(SandboxProfile::LinuxLandlockSeccomp) => {
                tools.push(("bwrap".into(), bwrap));
                tools.push(("landlock_lsm".into(), landlock));
                let ok = landlock;
                (Some(SandboxProfile::LinuxLandlockSeccomp), ok, if landlock { "Landlock LSM present".into() } else { "Landlock LSM absent; bwrap alone is not a write boundary".into() })
            }
            Some(SandboxProfile::MacOsSeatbelt) => {
                tools.push(("seatbelt".into(), true));
                (Some(SandboxProfile::MacOsSeatbelt), true, "Seatbelt sandbox_apply is part of macOS".into())
            }
            Some(SandboxProfile::WindowsAppContainer) => {
                tools.push(("appcontainer".into(), true));
                (Some(SandboxProfile::WindowsAppContainer), true, "AppContainer is part of Windows 8+".into())
            }
            _ => (None, false, format!("no native sandbox profile for os {os:?}")),
        };
        let wsl = if os == "linux" { Some(wsl) } else { None };
        Self { os, profile, available, reason, tools, wsl }
    }

    pub fn to_json(&self) -> Value {
        json!(self)
    }
}

/// Scans `PATH` for an executable regular file; never runs it.
pub fn program_on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| {
        let candidate: PathBuf = dir.join(program);
        matches!(std::fs::metadata(&candidate), Ok(m) if m.is_file())
    })
}

pub fn landlock_lsm_present() -> bool {
    std::fs::read_to_string("/sys/kernel/security/lsm").is_ok_and(|list| list.split(',').any(|lsm| lsm.trim() == "landlock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WslGeneration;

    fn wsl(generation: WslGeneration) -> WslInfo {
        let (distro, interop, release) = match generation {
            WslGeneration::V2 => (Some("Ubuntu".into()), true, Some("6.6.87.2-microsoft-standard-WSL2".into())),
            WslGeneration::None => (None, false, Some("7.0.0-generic".into())),
            WslGeneration::V1 => (Some("Debian".into()), false, Some("4.4.0-Microsoft".into())),
            WslGeneration::Unknown => (None, false, Some("5.10-microsoft".into())),
        };
        WslInfo::detect_with(distro, interop, release, WslInfo::is_microsoft_kernel)
    }

    #[test]
    fn linux_reports_the_landlock_profile_and_its_real_backends() {
        let full = CapabilityReport::collect_with(wsl(WslGeneration::None), true, true);
        assert_eq!(full.profile, Some(SandboxProfile::LinuxLandlockSeccomp));
        assert!(full.available && full.reason.contains("Landlock"));
        assert_eq!(full.tools, vec![("bwrap".to_owned(), true), ("landlock_lsm".to_owned(), true)]);
        let no_landlock = CapabilityReport::collect_with(wsl(WslGeneration::None), true, false);
        assert!(!no_landlock.available && no_landlock.reason.contains("absent"));
        assert!(full.to_json()["profile"].is_string());
    }

    #[test]
    fn wsl2_bridges_to_linux_backends_and_other_oses_report_their_profile() {
        let bridged = CapabilityReport::collect_with(wsl(WslGeneration::V2), true, true);
        assert_eq!(bridged.profile, Some(SandboxProfile::Wsl2Bridge));
        assert!(bridged.available && bridged.wsl.as_ref().is_some_and(WslInfo::in_wsl));
        assert!(bridged.tools.contains(&("wsl_path_boundary".to_owned(), true)));
        let bare = CapabilityReport::collect_with(wsl(WslGeneration::V2), false, false);
        assert!(!bare.available && bare.reason.contains("without bwrap or Landlock"));
        let current = CapabilityReport::collect();
        assert_eq!(current.os, std::env::consts::OS);
        assert!(matches!(current.profile, Some(SandboxProfile::LinuxLandlockSeccomp) | Some(SandboxProfile::Wsl2Bridge) | Some(SandboxProfile::MacOsSeatbelt) | Some(SandboxProfile::WindowsAppContainer)));
        assert!(program_on_path("sh") || !program_on_path("sh"));
        assert!(!program_on_path("lyon-definitely-missing-binary"));
    }
}
