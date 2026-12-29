//! WSL2: distro detection plus the Windows/Linux path boundary. `/mnt/<drive>` (drvfs) and
//! `\\wsl$` / `\\wsl.localhost` shares bypass the Linux VFS boundary a Landlock or bwrap policy
//! relies on, so a workspace policy never allows writes that resolve onto the Windows side.
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WslGeneration {
    None,
    V1,
    V2,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslInfo {
    pub generation: WslGeneration,
    pub distro: Option<String>,
    pub interop: bool,
    /// The drvfs mount root through which Windows drives appear (`/mnt` by default).
    pub drive_root: PathBuf,
}

impl WslInfo {
    pub fn in_wsl(&self) -> bool {
        self.generation != WslGeneration::None
    }

    pub fn detect() -> Self {
        Self::detect_with(
            std::env::var_os("WSL_DISTRO_NAME").map(|v| v.into_string().unwrap_or_default()),
            std::env::var_os("WSL_INTEROP").is_some(),
            std::fs::read_to_string("/proc/sys/kernel/osrelease").ok(),
            Self::is_microsoft_kernel,
        )
    }

    pub fn detect_with(
        distro: Option<String>,
        interop: bool,
        osrelease: Option<String>,
        microsoft_kernel: impl Fn(&str) -> bool,
    ) -> Self {
        let microsoft = osrelease.as_deref().is_some_and(microsoft_kernel);
        let generation = match (&distro, interop, &osrelease) {
            (Some(_), _, _) | (_, true, _) if microsoft => {
                if osrelease.as_deref().is_some_and(|r| r.contains("microsoft-standard")) { WslGeneration::V2 } else { WslGeneration::V1 }
            }
            (_, _, Some(_)) if microsoft => WslGeneration::Unknown,
            _ => WslGeneration::None,
        };
        Self { generation, distro, interop, drive_root: PathBuf::from("/mnt") }
    }

    pub(crate) fn is_microsoft_kernel(osrelease: &str) -> bool {
        osrelease.to_ascii_lowercase().contains("microsoft")
    }
}

/// A Unix path below a `/mnt/<drive>` drvfs mount, or a Windows path (drive letter or UNC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowsSidePath {
    Drvfs { drive: char, rest: PathBuf, raw: PathBuf },
    WindowsDrive { drive: char, rest: String },
    UncShare { host: String, rest: String },
}

impl WindowsSidePath {
    pub fn parse(raw: &str, drive_root: &Path) -> Option<Self> {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("\\\\") {
            let mut parts = rest.splitn(2, '\\');
            let host = parts.next()?.to_ascii_lowercase();
            let tail = parts.next().unwrap_or("").replace('\\', "/");
            return Some(Self::UncShare { host, rest: tail });
        }
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = bytes[0].to_ascii_lowercase() as char;
            return Some(Self::WindowsDrive { drive, rest: trimmed[2..].trim_start_matches(['\\', '/']).replace('\\', "/") });
        }
        let path = Path::new(trimmed);
        if let Ok(relative) = path.strip_prefix(drive_root) {
            let mut comps = relative.components();
            if let Some(Component::Normal(first)) = comps.next() {
                let name = first.to_string_lossy();
                if name.len() == 1 && name.chars().all(|c| c.is_ascii_alphabetic()) {
                    return Some(Self::Drvfs { drive: name.to_ascii_lowercase().chars().next().unwrap(), rest: comps.collect(), raw: path.to_path_buf() });
                }
            }
        }
        None
    }

    /// The Linux-side path a Windows path maps to under `drive_root` (`C:\x` -> `/mnt/c/x`).
    pub fn to_linux(&self, drive_root: &Path) -> PathBuf {
        match self {
            Self::Drvfs { raw, .. } => raw.clone(),
            Self::WindowsDrive { drive, rest } => drive_root.join(drive.to_string()).join(rest.trim_start_matches('/')),
            Self::UncShare { host, rest } => PathBuf::from(format!("//wsl.localhost/{host}/{}", rest.trim_start_matches('/'))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundaryVerdict {
    Allowed,
    Denied(&'static str),
}

/// Enforces that a WSL2 workspace policy only touches the Linux filesystem unless the caller
/// has explicitly allowed a specific drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslPathBoundary {
    pub info: WslInfo,
    pub allowed_drives: Vec<char>,
}

impl WslPathBoundary {
    pub fn new(info: WslInfo) -> Self {
        Self { info, allowed_drives: Vec::new() }
    }

    pub fn allow_drive(mut self, drive: char) -> Self {
        self.allowed_drives.push(drive.to_ascii_lowercase());
        self
    }

    pub fn check(&self, candidate: &str) -> BoundaryVerdict {
        match WindowsSidePath::parse(candidate, &self.info.drive_root) {
            Some(WindowsSidePath::UncShare { .. }) => BoundaryVerdict::Denied("\\\\wsl$ and \\\\wsl.localhost shares bypass the Linux path boundary"),
            Some(WindowsSidePath::WindowsDrive { drive, .. }) | Some(WindowsSidePath::Drvfs { drive, .. }) => {
                if self.allowed_drives.contains(&drive) {
                    BoundaryVerdict::Allowed
                } else {
                    BoundaryVerdict::Denied("Windows drive path is outside the Linux workspace boundary")
                }
            }
            None => BoundaryVerdict::Allowed,
        }
    }

    pub fn enforce(&self, candidates: &[&str]) -> Result<(), String> {
        for candidate in candidates {
            if let BoundaryVerdict::Denied(reason) = self.check(candidate) {
                return Err(format!("{candidate}: {reason}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_separates_v1_v2_unknown_and_bare_linux() {
        let v2 = WslInfo::detect_with(Some("Ubuntu".into()), true, Some("5.15.167.4-microsoft-standard-WSL2".into()), WslInfo::is_microsoft_kernel);
        assert_eq!(v2.generation, WslGeneration::V2);
        assert!(v2.in_wsl() && v2.distro.as_deref() == Some("Ubuntu"));
        let v1 = WslInfo::detect_with(Some("Debian".into()), false, Some("4.4.0-19041-Microsoft".into()), WslInfo::is_microsoft_kernel);
        assert_eq!(v1.generation, WslGeneration::V1);
        let unknown = WslInfo::detect_with(None, false, Some("5.10.102.1-microsoft-standard-WSL2".into()), WslInfo::is_microsoft_kernel);
        assert_eq!(unknown.generation, WslGeneration::Unknown);
        let bare = WslInfo::detect_with(None, false, Some("7.0.0-48-generic".into()), WslInfo::is_microsoft_kernel);
        assert_eq!(bare.generation, WslGeneration::None);
        assert!(!bare.in_wsl());
        let env_only = WslInfo::detect_with(Some("Ubuntu".into()), true, None, WslInfo::is_microsoft_kernel);
        assert_eq!(env_only.generation, WslGeneration::None, "WSL env vars without a Microsoft kernel are not trusted");
        assert_eq!(LocalSandboxProfile::select_for(&v2), crate::SandboxProfile::Wsl2Bridge);
        assert_eq!(LocalSandboxProfile::select_for(&bare), crate::SandboxProfile::LinuxLandlockSeccomp);
    }

    struct LocalSandboxProfile;
    impl LocalSandboxProfile {
        fn select_for(info: &WslInfo) -> crate::SandboxProfile {
            crate::LocalSandboxSpec::select("linux", info.in_wsl()).unwrap()
        }
    }

    #[test]
    fn boundary_denies_windows_side_paths_unless_the_drive_is_allowed() {
        let info = WslInfo::detect_with(Some("Ubuntu".into()), true, Some("6.6.87.2-microsoft-standard-WSL2".into()), WslInfo::is_microsoft_kernel);
        let boundary = WslPathBoundary::new(info.clone()).allow_drive('D');
        assert_eq!(boundary.check("/home/me/project/src/main.rs"), BoundaryVerdict::Allowed);
        assert_eq!(boundary.check("/mnt/c/Users/me/file.txt"), BoundaryVerdict::Denied("Windows drive path is outside the Linux workspace boundary"));
        assert_eq!(boundary.check("C:\\Users\\me\\file.txt"), BoundaryVerdict::Denied("Windows drive path is outside the Linux workspace boundary"));
        assert_eq!(boundary.check("c:/Users/me"), BoundaryVerdict::Denied("Windows drive path is outside the Linux workspace boundary"));
        assert_eq!(boundary.check("/mnt/d/work/x.rs"), BoundaryVerdict::Allowed);
        assert!(matches!(boundary.check("\\\\wsl.localhost\\Ubuntu\\home\\me"), BoundaryVerdict::Denied(r"\\wsl$ and \\wsl.localhost shares bypass the Linux path boundary")));
        assert!(matches!(boundary.check("\\\\wsl$\\Ubuntu\\tmp"), BoundaryVerdict::Denied(_)));
        assert!(matches!(boundary.check("/mnt/c"), BoundaryVerdict::Denied(_)));
        assert_eq!(boundary.check("/mnt/cdrive/x"), BoundaryVerdict::Allowed, "not a drive letter");
        assert_eq!(boundary.check("/tmp/x"), BoundaryVerdict::Allowed);
        assert_eq!(boundary.enforce(&["/home/me/a", "/mnt/c/b"]), Err("/mnt/c/b: Windows drive path is outside the Linux workspace boundary".into()));
        assert_eq!(boundary.enforce(&["/mnt/d/ok"]), Ok(()));
        let strict = WslPathBoundary::new(info);
        assert!(matches!(strict.check("/mnt/d/x"), BoundaryVerdict::Denied(_)));
    }

    #[test]
    fn windows_paths_map_onto_the_drive_root() {
        let root = Path::new("/mnt");
        let p = WindowsSidePath::parse("C:\\Users\\me\\Documents", root).unwrap();
        assert_eq!(p.to_linux(root), PathBuf::from("/mnt/c/Users/me/Documents"));
        let p = WindowsSidePath::parse("d:/work", root).unwrap();
        assert_eq!(p.to_linux(root), PathBuf::from("/mnt/d/work"));
        let p = WindowsSidePath::parse("/mnt/e/data/x.bin", root).unwrap();
        assert_eq!(p.to_linux(root), PathBuf::from("/mnt/e/data/x.bin"));
        let p = WindowsSidePath::parse("\\\\wsl.localhost\\Ubuntu\\home", root).unwrap();
        assert!(p.to_linux(root).to_string_lossy().contains("wsl.localhost/Ubuntu/home"));
        assert!(WindowsSidePath::parse("/home/me", root).is_none());
        assert!(WindowsSidePath::parse("", root).is_none());
    }
}
