//! Ultra-light 4-OS sandbox abstraction and fail-closed risk policy engine.
//!
//! Security invariants:
//! - Canonical/ancestor-resolved root containment (blocks `../` traversal and symlink escapes).
//! - Trusted executable path identity (blocks `./ls`, `../bin/git`, `/tmp/evil/ls` substitution).
//! - Argument-aware fail-closed classification (`git branch -D`, `find -delete`, `sed -i`, etc.).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

pub mod capability;
pub mod linux;
pub mod macos;
pub mod windows;
pub mod wsl2;

pub use capability::CapabilityReport;
pub use linux::{BoundaryError, LandlockRuleset, WorkspaceBoundary};
pub use macos::{SeatbeltProfile, SbplReport};
pub use windows::AppContainerPolicy;
pub use wsl2::{WslGeneration, WslInfo, WslPathBoundary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskTier {
    ReadOnly = 1,
    ReversibleWrite = 2,
    Network = 3,
    Destructive = 4,
}

impl RiskTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ReversibleWrite => "reversible_write",
            Self::Network => "network",
            Self::Destructive => "destructive",
        }
    }

    pub fn to_contract_level(self) -> lyon_protocol::desktop::RiskLevel {
        match self {
            Self::ReadOnly => lyon_protocol::desktop::RiskLevel::SafeRead,
            Self::ReversibleWrite => lyon_protocol::desktop::RiskLevel::ReversibleUi,
            Self::Network | Self::Destructive => lyon_protocol::desktop::RiskLevel::IrreversibleCommit,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Operation {
    Shell { argv: Vec<String> },
    ReadFile { path: PathBuf },
    WriteFile { path: PathBuf },
}

/// Resolves a bare or absolute executable strictly against trusted system binary directories
/// (NEVER consulting `PATH`), returning the canonical absolute executable path or `None`.
pub fn resolve_trusted_executable(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_sep = trimmed.contains('/') || trimmed.contains('\\');
    let check_regular_exec = |p: &Path| -> bool {
        let Ok(meta) = std::fs::metadata(p) else {
            return false;
        };
        if !meta.file_type().is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            (meta.permissions().mode() & 0o111) != 0 && (meta.permissions().mode() & 0o022) == 0
        }
        #[cfg(windows)]
        {
            true
        }
    };
    if !has_sep {
        #[cfg(unix)]
        let dirs: &[&str] = &["/usr/bin", "/bin", "/usr/local/bin", "/sbin", "/usr/sbin", "/opt/homebrew/bin"];
        #[cfg(windows)]
        let dirs: &[&str] = &[
            r"C:\Windows\System32",
            r"C:\Windows\SysWOW64",
            r"C:\Program Files\Git\cmd",
            r"C:\Program Files\Git\usr\bin",
        ];
        for dir in dirs {
            let candidate = Path::new(dir).join(trimmed);
            if let Ok(canon) = std::fs::canonicalize(&candidate)
                && canon.parent().is_some_and(is_trusted_system_bin_dir) && check_regular_exec(&canon) {
                    return Some(canon);
                }
        }
        return None;
    }
    let p = Path::new(trimmed);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let canon = std::fs::canonicalize(p).ok()?;
    if canon.parent().is_some_and(is_trusted_system_bin_dir) && check_regular_exec(&canon) {
        Some(canon)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExecutableIdentity {
    TrustedSystem { basename: String, resolved: PathBuf },
    Untrusted(String),
    Empty,
}

impl ExecutableIdentity {
    fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::Empty;
        }
        let Some(resolved) = resolve_trusted_executable(trimmed) else {
            return Self::Untrusted(trimmed.to_owned());
        };
        let basename = resolved
            .file_name()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if basename.is_empty() {
            Self::Untrusted(trimmed.to_owned())
        } else {
            Self::TrustedSystem { basename, resolved }
        }
    }

    fn trusted_name(&self) -> Option<&str> {
        match self {
            Self::TrustedSystem { basename, .. } => Some(basename.as_str()),
            Self::Untrusted(_) | Self::Empty => None,
        }
    }

    fn resolved_path(&self) -> Option<&Path> {
        match self {
            Self::TrustedSystem { resolved, .. } => Some(resolved.as_path()),
            Self::Untrusted(_) | Self::Empty => None,
        }
    }

    fn display_name(&self) -> &str {
        match self {
            Self::TrustedSystem { basename, .. } => basename.as_str(),
            Self::Untrusted(raw) => raw.as_str(),
            Self::Empty => "",
        }
    }
}

fn is_trusted_system_bin_dir(dir: &Path) -> bool {
    let s = dir.to_string_lossy();
    #[cfg(unix)]
    {
        matches!(
            s.as_ref(),
            "/bin" | "/usr/bin" | "/usr/local/bin" | "/sbin" | "/usr/sbin" | "/opt/homebrew/bin"
        ) || s.starts_with("/usr/lib/") || s.starts_with("/usr/libexec/")
    }
    #[cfg(windows)]
    {
        let lower = s.to_ascii_lowercase();
        lower == r"c:\windows\system32"
            || lower == r"c:\windows\syswow64"
            || lower.starts_with(r"c:\program files\git\")
    }
}

/// Resolves `path` safely against `root` so neither `..` traversal nor symlinks can escape `root`.
pub fn is_path_contained_in_root(path: &Path, root: &Path) -> bool {
    if path.as_os_str().is_empty() || root.as_os_str().is_empty() {
        return false;
    }
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return false;
    };
    let abs_candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        canon_root.join(path)
    };
    if abs_candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }
    if let Ok(canon_path) = std::fs::canonicalize(&abs_candidate) {
        return canon_path.starts_with(&canon_root);
    }
    let mut cur = abs_candidate.as_path();
    let mut tail = Vec::new();
    while !cur.exists() {
        if std::fs::symlink_metadata(cur).is_ok() {
            return false;
        }
        let Some(name) = cur.file_name() else {
            return false;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return false;
        };
        cur = parent;
    }
    let Ok(mut resolved) = std::fs::canonicalize(cur) else {
        return false;
    };
    if !resolved.starts_with(&canon_root) {
        return false;
    }
    for comp in tail.into_iter().rev() {
        resolved.push(comp);
    }
    resolved.starts_with(&canon_root)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskPolicy {
    pub max_tier: RiskTier,
    pub readable_roots: Vec<PathBuf>,
    pub writable_roots: Vec<PathBuf>,
    pub allowed_programs: Vec<String>,
    pub denied_programs: Vec<String>,
    pub allow_network: bool,
}

impl Default for RiskPolicy {
    fn default() -> Self {
        Self {
            max_tier: RiskTier::ReadOnly,
            readable_roots: Vec::new(),
            writable_roots: Vec::new(),
            allowed_programs: DEFAULT_READ_ONLY_PROGRAMS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            denied_programs: DEFAULT_DENIED_PROGRAMS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            allow_network: false,
        }
    }
}

const DEFAULT_READ_ONLY_PROGRAMS: &[&str] = &[
    "ls", "cat", "head", "tail", "wc", "rg", "grep", "find", "pwd", "echo", "stat", "git",
];
const DEFAULT_DENIED_PROGRAMS: &[&str] = &[
    "rm", "rmdir", "dd", "mkfs", "shutdown", "reboot", "sudo", "su", "chmod", "chown", "kill", "pkill",
];
const NETWORK_PROGRAMS: &[&str] = &["curl", "wget", "ssh", "scp", "rsync", "nc", "ncat", "telnet", "ftp"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub allowed: bool,
    pub tier: RiskTier,
    pub reason: String,
}

impl Decision {
    fn allow(tier: RiskTier) -> Self {
        Self {
            allowed: true,
            tier,
            reason: format!("allowed ({})", tier.as_str()),
        }
    }

    fn deny(tier: RiskTier, reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            tier,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RiskPolicyEngine {
    policy: RiskPolicy,
}

impl RiskPolicyEngine {
    pub fn new(policy: RiskPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &RiskPolicy {
        &self.policy
    }

    pub fn classify(op: &Operation) -> RiskTier {
        match op {
            Operation::ReadFile { .. } => RiskTier::ReadOnly,
            Operation::WriteFile { .. } => RiskTier::ReversibleWrite,
            Operation::Shell { argv } => {
                let raw = argv.first().map(String::as_str).unwrap_or("");
                let ident = ExecutableIdentity::parse(raw);
                let Some(program) = ident.trusted_name() else {
                    return RiskTier::Destructive;
                };
                if DEFAULT_DENIED_PROGRAMS.contains(&program) {
                    return RiskTier::Destructive;
                }
                if NETWORK_PROGRAMS.contains(&program) {
                    return RiskTier::Network;
                }
                if argv.iter().any(|a| a.contains('>') || a.starts_with('|') || a.contains("&&") || a.contains(';')) {
                    return RiskTier::ReversibleWrite;
                }
                match program {
                    "git" => Self::classify_git(argv),
                    "find" => Self::classify_find(argv),
                    "sed" => {
                        if argv.iter().skip(1).any(|a| a == "-i" || a.starts_with("-i") || a == "--in-place") {
                            RiskTier::ReversibleWrite
                        } else {
                            RiskTier::ReadOnly
                        }
                    }
                    p if DEFAULT_READ_ONLY_PROGRAMS.contains(&p) => RiskTier::ReadOnly,
                    _ => RiskTier::ReversibleWrite,
                }
            }
        }
    }

    fn classify_find(argv: &[String]) -> RiskTier {
        for arg in argv.iter().skip(1) {
            if matches!(
                arg.as_str(),
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fls" | "-fprint" | "-fprint0" | "-fprintf"
            ) {
                return RiskTier::Destructive;
            }
        }
        RiskTier::ReadOnly
    }

    fn classify_git(argv: &[String]) -> RiskTier {
        let mut idx = 1usize;
        while idx < argv.len() {
            let a = argv[idx].as_str();
            if a == "-C" || a == "--git-dir" || a == "--work-tree" {
                idx += 2;
                continue;
            }
            if a.starts_with("-C") || a.starts_with("--git-dir=") || a.starts_with("--work-tree=") {
                idx += 1;
                continue;
            }
            if a.starts_with('-') {
                return RiskTier::Destructive;
            }
            break;
        }
        let sub = argv.get(idx).map(String::as_str);
        let rest = if idx < argv.len() { &argv[idx + 1..] } else { &[] };
        match sub {
            Some("status" | "log" | "diff" | "show" | "rev-parse" | "ls-files") => {
                if rest.iter().any(|a| a.starts_with("--output")) {
                    RiskTier::ReversibleWrite
                } else {
                    RiskTier::ReadOnly
                }
            }
            Some("branch") => Self::classify_git_branch(rest),
            Some("tag") => {
                if rest.is_empty() || rest.iter().all(|a| matches!(a.as_str(), "-l" | "--list")) {
                    RiskTier::ReadOnly
                } else if rest.iter().any(|a| matches!(a.as_str(), "-d" | "--delete" | "-f" | "--force")) {
                    RiskTier::Destructive
                } else {
                    RiskTier::ReversibleWrite
                }
            }
            Some("clone" | "fetch" | "pull" | "push" | "remote" | "ls-remote") => RiskTier::Network,
            Some("reset" | "clean" | "checkout" | "restore" | "rebase" | "filter-branch" | "gc" | "prune") => {
                RiskTier::Destructive
            }
            None => RiskTier::ReadOnly,
            _ => RiskTier::ReversibleWrite,
        }
    }

    fn classify_git_branch(args: &[String]) -> RiskTier {
        if args.is_empty() {
            return RiskTier::ReadOnly;
        }
        let mut saw_list_only = true;
        for a in args {
            match a.as_str() {
                "-D" | "-d" | "--delete" | "-f" | "--force" => return RiskTier::Destructive,
                "-m" | "-M" | "--move" | "-c" | "-C" | "--copy" | "-u" | "--set-upstream-to" | "--unset-upstream" => {
                    return RiskTier::ReversibleWrite;
                }
                s if s.starts_with("--set-upstream-to=") => return RiskTier::ReversibleWrite,
                "-l" | "--list" | "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose"
                | "--show-current" | "--merged" | "--no-merged" | "--contains" | "--no-contains" => {}
                _ => {
                    saw_list_only = false;
                }
            }
        }
        if saw_list_only {
            RiskTier::ReadOnly
        } else {
            RiskTier::ReversibleWrite
        }
    }

    pub fn decide(&self, op: &Operation) -> Decision {
        let tier = Self::classify(op);
        if let Operation::Shell { argv } = op {
            let raw = argv.first().map(String::as_str).unwrap_or("");
            let ident = ExecutableIdentity::parse(raw);
            let Some(program) = ident.trusted_name() else {
                return Decision::deny(
                    RiskTier::Destructive,
                    format!("untrusted executable path: {}", ident.display_name()),
                );
            };
            if self.policy.denied_programs.iter().any(|p| p == program) {
                return Decision::deny(tier, format!("{program} is a denied program"));
            }
        }
        if tier > self.policy.max_tier {
            return Decision::deny(
                tier,
                format!("tier {} exceeds policy max {}", tier.as_str(), self.policy.max_tier.as_str()),
            );
        }
        match op {
            Operation::ReadFile { path } => self.check_read(path, tier),
            Operation::WriteFile { path } => self.check_write(path, tier),
            Operation::Shell { argv } => self.check_shell(argv, tier),
        }
    }

    fn check_read(&self, path: &Path, tier: RiskTier) -> Decision {
        if self.policy.readable_roots.is_empty() {
            return Decision::deny(tier, "no readable roots configured (fail-closed)");
        }
        if self
            .policy
            .readable_roots
            .iter()
            .any(|r| is_path_contained_in_root(path, r))
        {
            Decision::allow(tier)
        } else {
            Decision::deny(tier, format!("{} is outside readable roots", path.display()))
        }
    }

    fn check_write(&self, path: &Path, tier: RiskTier) -> Decision {
        if self
            .policy
            .writable_roots
            .iter()
            .any(|r| is_path_contained_in_root(path, r))
        {
            Decision::allow(tier)
        } else {
            Decision::deny(tier, format!("{} is outside writable roots", path.display()))
        }
    }

    fn check_shell(&self, argv: &[String], tier: RiskTier) -> Decision {
        let raw = argv.first().map(String::as_str).unwrap_or("");
        let ident = ExecutableIdentity::parse(raw);
        let Some(program) = ident.trusted_name() else {
            return Decision::deny(
                RiskTier::Destructive,
                format!("untrusted executable path: {}", ident.display_name()),
            );
        };
        if tier == RiskTier::Network && !self.policy.allow_network {
            return Decision::deny(tier, "network egress is disabled");
        }
        if self.policy.allowed_programs.iter().any(|p| p == program) {
            Decision::allow(tier)
        } else {
            Decision::deny(tier, format!("{program} is not an allowed program"))
        }
    }

    pub fn is_allowed(&self, op: &Operation) -> bool {
        self.decide(op).allowed
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub can_exec: bool,
    pub can_read_file: bool,
    pub can_write_file: bool,
    pub supports_network_isolation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    Denied(Decision),
    Io(String),
    Unsupported(String),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(d) => write!(f, "denied by sandbox policy ({}): {}", d.tier.as_str(), d.reason),
            Self::Io(msg) => write!(f, "backend i/o error: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported operation: {msg}"),
        }
    }
}

impl std::error::Error for BackendError {}

pub trait ExecutionBackend: Send + Sync {
    fn exec(&self, argv: &[String], cwd: &Path) -> Result<ExecOutcome, BackendError>;
    fn read_file(&self, path: &Path) -> Result<Vec<u8>, BackendError>;
    fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<(), BackendError>;
    fn capabilities(&self) -> Capabilities;
}

pub struct GatedBackend<B> {
    inner: B,
    engine: RiskPolicyEngine,
}

impl<B: ExecutionBackend> GatedBackend<B> {
    pub fn new(inner: B, engine: RiskPolicyEngine) -> Self {
        Self { inner, engine }
    }

    pub fn engine(&self) -> &RiskPolicyEngine {
        &self.engine
    }

    pub fn exec(&self, argv: &[String], cwd: &Path) -> Result<ExecOutcome, BackendError> {
        let decision = self.engine.decide(&Operation::Shell { argv: argv.to_vec() });
        if !decision.allowed {
            return Err(BackendError::Denied(decision));
        }
        let mut resolved_argv = argv.to_vec();
        if let Some(first) = resolved_argv.first_mut() {
            let ident = ExecutableIdentity::parse(first);
            let Some(abs) = ident.resolved_path() else {
                return Err(BackendError::Denied(Decision {
                    allowed: false,
                    tier: RiskTier::Destructive,
                    reason: format!("executable '{first}' could not be resolved inside trusted system directories"),
                }));
            };
            *first = abs.to_string_lossy().into_owned();
        }
        self.inner.exec(&resolved_argv, cwd)
    }

    pub fn read_file(&self, path: &Path) -> Result<Vec<u8>, BackendError> {
        let decision = self.engine.decide(&Operation::ReadFile { path: path.to_path_buf() });
        if !decision.allowed {
            return Err(BackendError::Denied(decision));
        }
        self.inner.read_file(path)
    }

    pub fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<(), BackendError> {
        let decision = self.engine.decide(&Operation::WriteFile { path: path.to_path_buf() });
        if !decision.allowed {
            return Err(BackendError::Denied(decision));
        }
        self.inner.write_file(path, bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProfile {
    LinuxLandlockSeccomp,
    MacOsSeatbelt,
    WindowsAppContainer,
    Wsl2Bridge,
}

impl SandboxProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinuxLandlockSeccomp => "linux_landlock_seccomp",
            Self::MacOsSeatbelt => "macos_seatbelt",
            Self::WindowsAppContainer => "windows_appcontainer",
            Self::Wsl2Bridge => "wsl2_bridge",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSandboxSpec {
    pub profile: SandboxProfile,
    pub workdir: PathBuf,
    pub read_only_paths: Vec<PathBuf>,
    pub writable_paths: Vec<PathBuf>,
    pub network_enabled: bool,
    pub env_allowlist: Vec<String>,
}

impl LocalSandboxSpec {
    pub fn select(os: &str, in_wsl: bool) -> Option<SandboxProfile> {
        match os {
            "linux" if in_wsl => Some(SandboxProfile::Wsl2Bridge),
            "linux" => Some(SandboxProfile::LinuxLandlockSeccomp),
            "macos" => Some(SandboxProfile::MacOsSeatbelt),
            "windows" => Some(SandboxProfile::WindowsAppContainer),
            _ => None,
        }
    }

    pub fn for_current_os() -> Option<SandboxProfile> {
        let in_wsl = std::env::var_os("WSL_DISTRO_NAME").is_some()
            || std::env::var_os("WSL_INTEROP").is_some();
        Self::select(std::env::consts::OS, in_wsl)
    }

    pub fn build(profile: SandboxProfile, workdir: impl Into<PathBuf>) -> Self {
        let workdir = workdir.into();
        Self {
            profile,
            read_only_paths: vec![workdir.clone()],
            writable_paths: Vec::new(),
            workdir,
            network_enabled: false,
            env_allowlist: vec!["PATH".into(), "HOME".into(), "LANG".into(), "TERM".into()],
        }
    }

    pub fn to_json(&self) -> Value {
        json!(self)
    }

    pub fn profile_table() -> BTreeMap<&'static str, &'static str> {
        BTreeMap::from([
            ("linux", SandboxProfile::LinuxLandlockSeccomp.as_str()),
            ("wsl2", SandboxProfile::Wsl2Bridge.as_str()),
            ("macos", SandboxProfile::MacOsSeatbelt.as_str()),
            ("windows", SandboxProfile::WindowsAppContainer.as_str()),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SpyBackend {
        calls: AtomicUsize,
    }

    impl ExecutionBackend for SpyBackend {
        fn exec(&self, _argv: &[String], _cwd: &Path) -> Result<ExecOutcome, BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ExecOutcome { exit_code: 0, stdout: "ok".into(), stderr: String::new() })
        }
        fn read_file(&self, _path: &Path) -> Result<Vec<u8>, BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(b"hi".to_vec())
        }
        fn write_file(&self, _path: &Path, _bytes: &[u8]) -> Result<(), BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities { can_exec: true, can_read_file: true, can_write_file: true, supports_network_isolation: true }
        }
    }

    fn mk_tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "lyon-sb-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn classify_tiers_and_argument_aware_git_find_sed() {
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["ls".into(), "-la".into()] }), RiskTier::ReadOnly);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["git".into(), "status".into()] }), RiskTier::ReadOnly);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["git".into(), "branch".into(), "--show-current".into()] }), RiskTier::ReadOnly);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["git".into(), "branch".into(), "-D".into(), "main".into()] }), RiskTier::Destructive);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["git".into(), "branch".into(), "new-feature".into()] }), RiskTier::ReversibleWrite);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["git".into(), "push".into()] }), RiskTier::Network);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["find".into(), ".".into(), "-delete".into()] }), RiskTier::Destructive);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["sed".into(), "-i".into(), "s/a/b/".into(), "f".into()] }), RiskTier::ReversibleWrite);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["./ls".into()] }), RiskTier::Destructive);
        assert_eq!(RiskPolicyEngine::classify(&Operation::Shell { argv: vec!["/tmp/evil/git".into(), "status".into()] }), RiskTier::Destructive);
    }

    #[test]
    fn policy_blocks_traversal_symlinks_and_untrusted_binaries() {
        let base = mk_tmp("contain");
        let work = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let inside_file = work.join("a.txt");
        let secret_file = outside.join("secret.txt");
        std::fs::write(&inside_file, "ok").unwrap();
        std::fs::write(&secret_file, "topsecret").unwrap();

        let eng = RiskPolicyEngine::new(RiskPolicy {
            max_tier: RiskTier::ReversibleWrite,
            readable_roots: vec![work.clone()],
            writable_roots: vec![work.clone()],
            ..RiskPolicy::default()
        });

        assert!(eng.is_allowed(&Operation::ReadFile { path: inside_file.clone() }));
        assert!(eng.is_allowed(&Operation::WriteFile { path: work.join("new.txt") }));

        // `../` traversal must be denied for both read and write.
        assert!(!eng.is_allowed(&Operation::ReadFile { path: work.join("../outside/secret.txt") }));
        assert!(!eng.is_allowed(&Operation::WriteFile { path: work.join("../outside/pwn.txt") }));

        // Symlink inside work pointing outside must be denied.
        #[cfg(unix)]
        {
            let link = work.join("escape_link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(!eng.is_allowed(&Operation::ReadFile { path: link.join("secret.txt") }));
            assert!(!eng.is_allowed(&Operation::WriteFile { path: link.join("new_outside.txt") }));
        }

        // Substituted executable path & git branch -D must be denied.
        assert!(!eng.is_allowed(&Operation::Shell { argv: vec!["./ls".into()] }));
        assert!(!eng.is_allowed(&Operation::Shell { argv: vec!["/tmp/fake/ls".into()] }));
        assert!(!eng.is_allowed(&Operation::Shell { argv: vec!["git".into(), "branch".into(), "-D".into(), "main".into()] }));
        assert!(eng.is_allowed(&Operation::Shell { argv: vec!["git".into(), "branch".into(), "--list".into()] }));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gated_backend_enforces_policy_before_touching_inner() {
        let base = mk_tmp("gated");
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ok_file = work.join("f.txt");
        std::fs::write(&ok_file, "data").unwrap();

        let spy = SpyBackend { calls: AtomicUsize::new(0) };
        let gated = GatedBackend::new(
            spy,
            RiskPolicyEngine::new(RiskPolicy {
                max_tier: RiskTier::ReadOnly,
                readable_roots: vec![work.clone()],
                ..RiskPolicy::default()
            }),
        );
        assert!(matches!(gated.exec(&["rm".into(), "-rf".into(), "/".into()], &work), Err(BackendError::Denied(_))));
        assert!(matches!(gated.write_file(&work.join("x"), b"1"), Err(BackendError::Denied(_))));
        assert!(matches!(gated.read_file(&work.join("../etc/passwd")), Err(BackendError::Denied(_))));
        assert_eq!(gated.inner.calls.load(Ordering::SeqCst), 0);

        assert!(gated.read_file(&ok_file).is_ok());
        assert_eq!(gated.inner.calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn os_profile_selection_covers_four_profiles() {
        assert_eq!(LocalSandboxSpec::select("linux", false), Some(SandboxProfile::LinuxLandlockSeccomp));
        assert_eq!(LocalSandboxSpec::select("linux", true), Some(SandboxProfile::Wsl2Bridge));
        assert_eq!(LocalSandboxSpec::select("macos", false), Some(SandboxProfile::MacOsSeatbelt));
        assert_eq!(LocalSandboxSpec::select("windows", false), Some(SandboxProfile::WindowsAppContainer));
        assert_eq!(LocalSandboxSpec::select("plan9", false), None);
    }

    struct CaptureBackend {
        last_argv: std::sync::Mutex<Vec<String>>,
    }
    impl ExecutionBackend for CaptureBackend {
        fn exec(&self, argv: &[String], _cwd: &Path) -> Result<ExecOutcome, BackendError> {
            *self.last_argv.lock().unwrap() = argv.to_vec();
            Ok(ExecOutcome { exit_code: 0, stdout: "ok".into(), stderr: String::new() })
        }
        fn read_file(&self, _path: &Path) -> Result<Vec<u8>, BackendError> { Ok(Vec::new()) }
        fn write_file(&self, _path: &Path, _bytes: &[u8]) -> Result<(), BackendError> { Ok(()) }
        fn capabilities(&self) -> Capabilities {
            Capabilities { can_exec: true, can_read_file: true, can_write_file: true, supports_network_isolation: true }
        }
    }

    #[test]
    fn gated_backend_resolves_bare_executable_to_absolute_trusted_path() {
        let base = mk_tmp("resolve");
        let cap = CaptureBackend { last_argv: std::sync::Mutex::new(Vec::new()) };
        let gated = GatedBackend::new(cap, RiskPolicyEngine::new(RiskPolicy::default()));
        gated.exec(&["ls".into(), "-la".into()], &base).unwrap();
        let dispatched = gated.inner.last_argv.lock().unwrap().clone();
        assert_eq!(dispatched.len(), 2);
        let p = Path::new(&dispatched[0]);
        assert!(p.is_absolute(), "expected absolute resolved path, got {}", dispatched[0]);
        assert!(p.parent().is_some_and(is_trusted_system_bin_dir));
        assert!(gated.exec(&["totally_nonexistent_cmd_999".into()], &base).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

}
