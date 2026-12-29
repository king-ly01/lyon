//! macOS Seatbelt: an SBPL (Sandbox Profile Language) generator for workspace-write isolation
//! plus an independent verifier that re-reads a profile and refuses anything the generator
//! would never emit (global `file-write*`, network when offline, writes outside the roots).
use crate::linux::{BoundaryError, WorkspaceBoundary};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatbeltProfile {
    pub version: u8,
    pub workspace: PathBuf,
    pub writable: Vec<PathBuf>,
    pub read_only: Vec<PathBuf>,
    pub tmp: Option<PathBuf>,
    pub network: bool,
}

impl SeatbeltProfile {
    pub fn from_boundary(boundary: &WorkspaceBoundary) -> Self {
        Self {
            version: 1,
            workspace: boundary.workspace.clone(),
            writable: boundary.writable.clone(),
            read_only: boundary.read_only.clone(),
            tmp: boundary.tmp.clone(),
            network: boundary.network,
        }
    }

    /// Every writable root and its `/private` alias: `/tmp` and `/var` are symlinks on macOS and
    /// Seatbelt matches the resolved vnode path, so `/tmp/x` must also be granted as
    /// `/private/tmp/x`.
    fn writable_subpaths(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = std::iter::once(self.workspace.clone()).chain(self.writable.iter().cloned()).collect();
        if let Some(tmp) = &self.tmp {
            roots.push(tmp.clone());
        }
        for root in roots.clone() {
            if let Some(rest) = root.strip_prefix("/tmp").ok().or_else(|| root.strip_prefix("/var").ok()) {
                let mut private = PathBuf::from("/private");
                if root.starts_with("/tmp") {
                    private.push("tmp");
                } else {
                    private.push("var");
                }
                if !rest.as_os_str().is_empty() {
                    private.push(rest);
                }
                roots.push(private);
            }
        }
        roots
    }

    /// Canonical, newline-separated SBPL; `(deny default)` first so anything not allowed is refused.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("(version {})\n", self.version));
        out.push_str("(deny default)\n");
        out.push_str("(allow process*)\n");
        out.push_str("(allow sysctl-read)\n");
        out.push_str("(allow mach-lookup)\n");
        out.push_str("(allow ipc-posix*)\n");
        out.push_str("(allow signal (target self))\n");
        out.push_str("(allow file-read*)\n");
        for root in self.writable_subpaths() {
            out.push_str(&format!("(allow file-write* (subpath \"{}\"))\n", escape(&root.to_string_lossy())));
        }
        for root in &self.read_only {
            out.push_str(&format!("(deny file-write* (subpath \"{}\"))\n", escape(&root.to_string_lossy())));
        }
        out.push_str(if self.network { "(allow network*)\n" } else { "(deny network*)\n" });
        out.push_str("(deny file-write* (literal \"/\"))\n");
        out
    }
}

fn escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SbplReport {
    pub version: u8,
    pub deny_default: bool,
    pub network: bool,
    pub writable_subpaths: Vec<PathBuf>,
    pub problems: Vec<String>,
}

impl SbplReport {
    pub fn is_sound(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Re-parses an SBPL profile line by line and reports every rule that would grant more than
/// `boundary` allows. A profile with any problem is unsound and must not be applied.
pub fn verify_sbpl(src: &str, boundary: &WorkspaceBoundary) -> SbplReport {
    let allowed = SeatbeltProfile::from_boundary(boundary).writable_subpaths();
    let mut report = SbplReport { version: 0, deny_default: false, network: false, writable_subpaths: Vec::new(), problems: Vec::new() };
    for raw in src.lines() {
        let line = raw.trim();
        if let Some(v) = line.strip_prefix("(version ").and_then(|r| r.strip_suffix(')')).map(str::trim) {
            report.version = v.parse().unwrap_or(0);
            if report.version != 1 {
                report.problems.push(format!("unsupported profile version {v:?}"));
            }
        } else if line == "(deny default)" {
            report.deny_default = true;
        } else if line.starts_with("(allow network") {
            report.network = true;
        } else if line.starts_with("(allow file-write*") {
            match subpath_of(line) {
                None => report.problems.push(format!("unscoped write grant: {line}")),
                Some(path) => {
                    if !allowed.contains(&path) {
                        report.problems.push(format!("write granted outside the workspace: {}", path.display()));
                    }
                    report.writable_subpaths.push(path);
                }
            }
        }
    }
    if !report.deny_default {
        report.problems.push("missing (deny default)".into());
    }
    if report.network && !boundary.network {
        report.problems.push("network allowed while the boundary is offline".into());
    }
    report
}

fn subpath_of(line: &str) -> Option<PathBuf> {
    let start = line.find("(subpath \"")? + "(subpath \"".len();
    let end = line[start..].find('"')? + start;
    Some(PathBuf::from(line[start..end].replace("\\\"", "\"").replace("\\\\", "\\")))
}

/// Builds and verifies in one step; the profile is only returned when it re-parses as sound.
pub fn generate(boundary: &WorkspaceBoundary) -> Result<String, BoundaryError> {
    let rendered = SeatbeltProfile::from_boundary(boundary).render();
    let report = verify_sbpl(&rendered, boundary);
    if !report.is_sound() {
        return Err(BoundaryError::Invalid("generated Seatbelt profile failed verification"));
    }
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boundary(tag: &str, network: bool) -> (WorkspaceBoundary, PathBuf) {
        let base = std::env::temp_dir().join(format!("lyon-sbx-macos-{tag}-{}", std::process::id()));
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        let mut b = WorkspaceBoundary::new(&ws, network);
        b.add_writable(ws.join("sub")).unwrap();
        b.add_read_only(base.join("outside"));
        (b, base)
    }

    #[test]
    fn generated_profile_is_offline_deny_by_default_and_workspace_write_only() {
        let (b, base) = boundary("gen", false);
        let text = generate(&b).unwrap();
        assert!(text.starts_with("(version 1)\n(deny default)\n"));
        assert!(text.contains("(deny network*)"));
        assert!(text.contains(&format!("(allow file-write* (subpath \"{}\"))", b.workspace.display())));
        assert!(text.contains(&format!("(allow file-write* (subpath \"{}\"))", b.workspace.join("sub").display())));
        assert!(text.contains(&format!("(deny file-write* (subpath \"{}\"))", base.join("outside").display())));
        assert!(!text.contains("(allow file-write*)\n"));
        let report = verify_sbpl(&text, &b);
        assert!(report.is_sound(), "{report:?}");
        assert_eq!(report.version, 1);
        assert!(!report.network);
        let expected = SeatbeltProfile::from_boundary(&b).writable_subpaths();
        assert_eq!(report.writable_subpaths.len(), expected.len(), "workspace, writable roots and their /private aliases");
        assert!(expected.iter().all(|p| p == &b.workspace || p == &b.workspace.join("sub") || p.to_string_lossy().starts_with("/private")));
        let with_tmp = generate(&b.clone().with_tmp(std::env::temp_dir().join("lyon-private-tmp"))).unwrap();
        assert!(with_tmp.contains(&format!("(allow file-write* (subpath \"{}\"))", std::env::temp_dir().join("lyon-private-tmp").display())));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn private_tmp_alias_is_granted_for_both_spellings() {
        let (b, _) = boundary("tmp", false);
        let tmp_boundary = b.clone().with_tmp("/tmp/lyon-sbx");
        let profile = SeatbeltProfile::from_boundary(&tmp_boundary);
        let roots = profile.writable_subpaths();
        assert!(roots.contains(&PathBuf::from("/tmp/lyon-sbx")));
        assert!(roots.contains(&PathBuf::from("/private/tmp/lyon-sbx")));
        let profile = SeatbeltProfile { tmp: Some("/var/folders/x".into()), ..profile };
        assert!(profile.writable_subpaths().contains(&PathBuf::from("/private/var/folders/x")));
        assert!(generate(&tmp_boundary).unwrap().contains("/private/tmp/lyon-sbx"));
    }

    #[test]
    fn verifier_rejects_tampered_profiles() {
        let (b, base) = boundary("tamper", false);
        let good = generate(&b).unwrap();
        let global = good.replace("(allow file-read*)", "(allow file-write*)");
        let report = verify_sbpl(&global, &b);
        assert!(report.problems.iter().any(|p| p.contains("unscoped write grant")), "{report:?}");
        let outside = format!("{good}(allow file-write* (subpath \"/Users\"))\n");
        let report = verify_sbpl(&outside, &b);
        assert!(report.problems.iter().any(|p| p.contains("outside the workspace")), "{report:?}");
        let online = good.replace("(deny network*)", "(allow network*)");
        assert!(verify_sbpl(&online, &b).problems.iter().any(|p| p.contains("network allowed")));
        let no_default = good.replace("(deny default)\n", "");
        assert!(verify_sbpl(&no_default, &b).problems.iter().any(|p| p.contains("deny default")));
        let v2 = good.replace("(version 1)", "(version 2)");
        assert!(verify_sbpl(&v2, &b).problems.iter().any(|p| p.contains("version")));
        assert!(generate(&b.clone().with_tmp("/tmp")).is_ok());
        let (online_boundary, base2) = boundary("online", true);
        assert!(generate(&online_boundary).unwrap().contains("(allow network*)"));
        assert!(!verify_sbpl(&online, &online_boundary).is_sound(), "a profile rendered for another workspace is never sound");
        assert!(!verify_sbpl(&outside, &online_boundary).is_sound());
        assert_eq!(generate(&b).unwrap(), good);
        std::fs::remove_dir_all(&base).ok();
        std::fs::remove_dir_all(&base2).ok();
    }
}
