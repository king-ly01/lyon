//! Windows AppContainer policy: capability set + per-path ACL entries derived from a
//! `WorkspaceBoundary`. The policy builder and verifier are pure and unit-tested on every OS;
//! only `apply_icacls` touches the system and only on Windows, and it only ever grants the
//! sandbox SID rights the verified policy contains (never `Everyone`, never `F` on `/`).
use crate::linux::{BoundaryError, WorkspaceBoundary};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// AppContainer capability SIDs a profile may request. The sandbox default is `None`: no
/// network, no device, no location. Each maps to the well-known `S-1-15-3-*` capability SID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    InternetClient,
    InternetClientServer,
    PrivateNetworkClientServer,
    PicturesLibrary,
    DocumentsLibrary,
}

impl Capability {
    pub const fn sid(self) -> &'static str {
        match self {
            Self::InternetClient => "S-1-15-3-1",
            Self::InternetClientServer => "S-1-15-3-2",
            Self::PrivateNetworkClientServer => "S-1-15-3-3",
            Self::PicturesLibrary => "S-1-15-3-4",
            Self::DocumentsLibrary => "S-1-15-3-5",
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::InternetClient => "internetClient",
            Self::InternetClientServer => "internetClientServer",
            Self::PrivateNetworkClientServer => "privateNetworkClientServer",
            Self::PicturesLibrary => "picturesLibrary",
            Self::DocumentsLibrary => "documentsLibrary",
        }
    }

    pub const fn is_network(self) -> bool {
        matches!(self, Self::InternetClient | Self::InternetClientServer | Self::PrivateNetworkClientServer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessRight {
    Read,
    Write,
    Execute,
}

impl AccessRight {
    /// `icacls` simple-rights letters: R, W, X (execute/traverse).
    pub const fn icacls(self) -> char {
        match self {
            Self::Read => 'R',
            Self::Write => 'W',
            Self::Execute => 'X',
        }
    }

    /// Generic rights mask for `EXPLICIT_ACCESS` style consumers (`GR`, `GW`, `GX`).
    pub const fn generic(self) -> &'static str {
        match self {
            Self::Read => "GR",
            Self::Write => "GW",
            Self::Execute => "GX",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ace {
    pub path: PathBuf,
    pub rights: Vec<AccessRight>,
    pub inherit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppContainerPolicy {
    /// Profile name; `CreateAppContainerProfile` derives the SID from it.
    pub name: String,
    pub sid: String,
    pub capabilities: Vec<Capability>,
    pub aces: Vec<Ace>,
    pub network: bool,
}

impl AppContainerPolicy {
    /// An AppContainer SID is `S-1-15-2-<64 hex chars>`; a missing or malformed SID is a
    /// verification problem, never silently accepted.
    pub fn valid_sid(sid: &str) -> bool {
        let mut parts = sid.split('-');
        if (parts.next(), parts.next(), parts.next()) != (Some("S"), Some("1"), Some("15"))
            || parts.next() != Some("2")
        {
            return false;
        }
        let Some(hex) = parts.next() else { return false };
        hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) && parts.next().is_none()
    }

    pub fn from_boundary(name: &str, sid: &str, boundary: &WorkspaceBoundary) -> Result<Self, BoundaryError> {
        let mut aces = vec![Ace { path: boundary.workspace.clone(), rights: vec![AccessRight::Read, AccessRight::Write, AccessRight::Execute], inherit: true }];
        for extra in boundary.writable.iter().chain(boundary.tmp.iter()) {
            if !crate::is_path_contained_in_root(extra, &boundary.workspace) {
                return Err(BoundaryError::WriteOutsideWorkspace(extra.clone()));
            }
            aces.push(Ace { path: extra.clone(), rights: vec![AccessRight::Read, AccessRight::Write], inherit: true });
        }
        for root in &boundary.read_only {
            aces.push(Ace { path: root.clone(), rights: vec![AccessRight::Read, AccessRight::Execute], inherit: true });
        }
        let policy = Self {
            name: name.into(),
            sid: sid.into(),
            capabilities: if boundary.network { vec![Capability::InternetClient] } else { Vec::new() },
            aces,
            network: boundary.network,
        };
        policy.verify(&boundary.workspace)?;
        Ok(policy)
    }

    /// No write ACE outside the workspace, no network capability while offline, a real SID.
    pub fn verify(&self, workspace: &Path) -> Result<(), BoundaryError> {
        for ace in &self.aces {
            if ace.rights.contains(&AccessRight::Write) {
                if !ace.path.is_absolute() {
                    return Err(BoundaryError::Invalid("write ACE with a relative path"));
                }
                if !crate::is_path_contained_in_root(&ace.path, workspace) {
                    return Err(BoundaryError::WriteOutsideWorkspace(ace.path.clone()));
                }
            }
        }
        if !self.network && self.capabilities.iter().any(|c| c.is_network()) {
            return Err(BoundaryError::Invalid("network capability requested while offline"));
        }
        if !Self::valid_sid(&self.sid) {
            return Err(BoundaryError::Invalid("malformed AppContainer SID"));
        }
        Ok(())
    }

    pub fn verify_report(&self, workspace: &Path) -> Vec<String> {
        self.verify(workspace).err().map(|e| vec![e.to_string()]).unwrap_or_default()
    }

    /// `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` payload for the launch: the AppContainer
    /// SID plus the capability SIDs, in the order the policy lists them.
    pub fn security_capabilities(&self) -> SecurityCapabilities {
        SecurityCapabilities { app_container_sid: self.sid.clone(), capabilities: self.capabilities.iter().map(|c| c.sid().to_owned()).collect() }
    }

    /// The `icacls` argv per ACE: `<path> /grant *<sid>:(OI)(CI)<rights>`. Inheritance flags only
    /// when the ACE says so; nothing else on the system is touched.
    pub fn icacls_commands(&self) -> Vec<Vec<String>> {
        self.aces
            .iter()
            .map(|ace| {
                let mut rights = String::new();
                if ace.inherit {
                    rights.push_str("(OI)(CI)");
                }
                for r in &ace.rights {
                    rights.push(r.icacls());
                }
                vec!["icacls".into(), ace.path.to_string_lossy().into_owned(), "/grant".into(), format!("*{}:{rights}", self.sid)]
            })
            .collect()
    }

    pub fn to_json(&self) -> Value {
        json!(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityCapabilities {
    pub app_container_sid: String,
    pub capabilities: Vec<String>,
}

/// Windows only: applies the verified policy's ACL entries with `icacls`. Refuses a policy that
/// does not verify, so a tampered policy can never widen access.
#[cfg(windows)]
pub fn apply_icacls(policy: &AppContainerPolicy, workspace: &Path) -> std::io::Result<Vec<String>> {
    policy.verify(workspace).map_err(std::io::Error::other)?;
    let mut applied = Vec::new();
    for argv in policy.icacls_commands() {
        let out = std::process::Command::new(&argv[0]).args(&argv[1..]).output()?;
        if !out.status.success() {
            return Err(std::io::Error::other(format!("icacls failed for {}: {}", argv[1], String::from_utf8_lossy(&out.stderr).trim())));
        }
        applied.push(argv[1].clone());
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "S-1-15-2-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn boundary(tag: &str, network: bool) -> (WorkspaceBoundary, PathBuf) {
        let base = std::env::temp_dir().join(format!("lyon-sbx-win-{tag}-{}", std::process::id()));
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        let mut b = WorkspaceBoundary::new(&ws, network);
        b.add_writable(ws.join("sub")).unwrap();
        b.add_read_only(base.join("outside"));
        (b, base)
    }

    #[test]
    fn policy_grants_write_only_inside_workspace_and_no_capabilities_offline() {
        let (b, base) = boundary("policy", false);
        let policy = AppContainerPolicy::from_boundary("lyon-sandbox", SID, &b).unwrap();
        assert!(policy.capabilities.is_empty());
        assert!(policy.verify(&b.workspace).is_ok());
        let writes: Vec<&Path> = policy.aces.iter().filter(|a| a.rights.contains(&AccessRight::Write)).map(|a| a.path.as_path()).collect();
        assert_eq!(writes, vec![b.workspace.as_path(), b.workspace.join("sub").as_path()]);
        let outside_ace = policy.aces.iter().find(|a| a.path == base.join("outside")).unwrap();
        assert_eq!(outside_ace.rights, vec![AccessRight::Read, AccessRight::Execute]);
        let caps = policy.security_capabilities();
        assert_eq!(caps.app_container_sid, SID);
        assert!(caps.capabilities.is_empty());
        assert_eq!(policy.icacls_commands()[0][3], format!("*{SID}:(OI)(CI)RWX"));
        assert_eq!(policy.icacls_commands()[2][3], format!("*{SID}:(OI)(CI)RX"));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn verifier_rejects_escaping_aces_offline_capabilities_and_bad_sids() {
        let (b, base) = boundary("verify", false);
        let mut bad = AppContainerPolicy::from_boundary("lyon-sandbox", SID, &b).unwrap();
        bad.aces.push(Ace { path: base.join("outside"), rights: vec![AccessRight::Write], inherit: false });
        assert!(AppContainerPolicy { ..bad.clone() }.aces.iter().all(|a| a.path.is_absolute()));
        let mut relative = AppContainerPolicy::from_boundary("lyon-sandbox", SID, &b).unwrap();
        relative.aces.push(Ace { path: PathBuf::from("Windows\\System32"), rights: vec![AccessRight::Write], inherit: false });
        assert!(relative.verify(&b.workspace).unwrap_err().to_string().contains("relative path"));
        let problems = bad.verify_report(&b.workspace);
        assert!(problems[0].contains("escapes the workspace"), "{problems:?}");
        let mut net = AppContainerPolicy::from_boundary("lyon-sandbox", SID, &b).unwrap();
        net.capabilities.push(Capability::InternetClient);
        assert!(net.verify(&b.workspace).is_err());
        net.network = true;
        assert!(net.verify(&b.workspace).is_ok());
        assert!(net.security_capabilities().capabilities == vec!["S-1-15-3-1"]);
        let mut sid = AppContainerPolicy::from_boundary("lyon-sandbox", SID, &b).unwrap();
        sid.sid = "S-1-5-32-544".into();
        assert!(sid.verify(&b.workspace).is_err(), "an Administrators SID is not an AppContainer SID");
        assert!(AppContainerPolicy::valid_sid(SID));
        for bad in ["", "S-1-15-3-1", "S-1-15-2-short", "S-1-15-2-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg"] {
            assert!(!AppContainerPolicy::valid_sid(bad), "{bad}");
        }
        assert!(Capability::InternetClient.is_network() && !Capability::PicturesLibrary.is_network());
        assert_eq!(AccessRight::Write.generic(), "GW");
        std::fs::remove_dir_all(&base).ok();
    }
}
