//! `lyon-sandbox`: fail-closed risk policy for tool side effects and the native sandbox profile
//! each OS gives us. Backends implement [`ExecutionBackend`]; [`RiskPolicyEngine`] decides what a
//! requested operation may do before any backend is touched.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How much damage an operation can do; ordered from harmless to irreversible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskTier {
    ReadOnly,
    ReversibleWrite,
    Network,
    Destructive,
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

    /// Fold into the shared desktop contract's three `RiskLevel`s (network counts as reversible UI).
    pub fn to_contract_level(self) -> lyon_protocol::desktop::RiskLevel {
        match self {
            Self::ReadOnly => lyon_protocol::desktop::RiskLevel::SafeRead,
            Self::ReversibleWrite | Self::Network => lyon_protocol::desktop::RiskLevel::ReversibleUi,
            Self::Destructive => lyon_protocol::desktop::RiskLevel::IrreversibleCommit,
        }
    }
}

/// The operation a tool wants to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    /// A shell command line (argv[0] plus args).
    Shell { argv: Vec<String> },
    ReadFile { path: PathBuf },
    WriteFile { path: PathBuf },
}

impl Operation {
    /// Canonical lower-cased program name for shell operations.
    fn program(&self) -> Option<String> {
        match self {
            Self::Shell { argv } => argv.first().map(|p| {
                Path::new(p)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_else(|| p.to_ascii_lowercase())
            }),
            _ => None,
        }
    }
}

/// Fail-closed policy: everything not explicitly allowed is denied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskPolicy {
    /// Highest tier the policy admits.
    #[serde(default = "default_max_tier")]
    pub max_tier: RiskTier,
    /// Shell programs that may run at all; empty list means "no shell".
    #[serde(default)]
    pub allowed_programs: Vec<String>,
    /// Shell programs never allowed regardless of tier (e.g. `rm -rf`, `mkfs`, `dd` to devices).
    #[serde(default)]
    pub denied_programs: Vec<String>,
    /// Roots a backend may write to.
    #[serde(default)]
    pub writable_roots: Vec<PathBuf>,
    /// Roots a backend may read from (empty = anywhere readable).
    #[serde(default)]
    pub readable_roots: Vec<PathBuf>,
    /// Network egress allowed (only meaningful when `max_tier >= Network`).
    #[serde(default)]
    pub allow_network: bool,
}

fn default_max_tier() -> RiskTier {
    RiskTier::ReadOnly
}

impl Default for RiskPolicy {
    fn default() -> Self {
        Self {
            max_tier: RiskTier::ReadOnly,
            allowed_programs: Vec::new(),
            denied_programs: DEFAULT_DENIED_PROGRAMS.iter().map(|s| s.to_string()).collect(),
            writable_roots: Vec::new(),
            readable_roots: Vec::new(),
            allow_network: false,
        }
    }
}

/// Programs whose default behaviour is irreversible data loss.
pub const DEFAULT_DENIED_PROGRAMS: &[&str] = &[
    "rm", "rmdir", "shred", "mkfs", "mkfs.ext4", "mkfs.vfat", "dd", "fdisk", "parted", "wipefs",
    "chmod", "chown", "sudo", "su", "doas", "shutdown", "reboot", "poweroff", "halt", "init",
    "truncate", "blkdiscard", "format", "diskpart",
];

/// Programs with no side effects beyond reading.
pub const DEFAULT_READ_ONLY_PROGRAMS: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "rg", "find", "wc", "stat", "file", "echo", "pwd", "which", "env", "date", "basename", "dirname",
];

/// Programs that reach the network.
pub const NETWORK_PROGRAMS: &[&str] = &["curl", "wget", "ssh", "scp", "nc", "netcat", "http", "pip", "npm", "cargo", "apt", "dnf", "brew"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub allowed: bool,
    pub tier: RiskTier,
    pub reason: String,
}

impl Decision {
    fn allow(tier: RiskTier) -> Self {
        Self { allowed: true, tier, reason: String::new() }
    }

    fn deny(tier: RiskTier, reason: impl Into<String>) -> Self {
        Self { allowed: false, tier, reason: reason.into() }
    }
}

/// Classifies operations into [`RiskTier`]s and enforces a [`RiskPolicy`] fail-closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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

    /// Static classification of an operation (independent of any policy).
    pub fn classify(op: &Operation) -> RiskTier {
        match op {
            Operation::ReadFile { .. } => RiskTier::ReadOnly,
            Operation::WriteFile { .. } => RiskTier::ReversibleWrite,
            Operation::Shell { argv } => {
                let program = op.program().unwrap_or_default();
                if program == "git" {
                    return Self::classify_git(argv);
                }
                if DEFAULT_DENIED_PROGRAMS.contains(&program.as_str()) {
                    return RiskTier::Destructive;
                }
                let joined = argv.join(" ");
                if joined.contains("rm -rf") || joined.contains("rm -r") || joined.contains("> /dev/sd") || joined.contains("mkfs") {
                    return RiskTier::Destructive;
                }
                if NETWORK_PROGRAMS.contains(&program.as_str()) {
                    return RiskTier::Network;
                }
                if argv.iter().any(|a| a.contains(">") || a.starts_with("|")) {
                    return RiskTier::ReversibleWrite;
                }
                if DEFAULT_READ_ONLY_PROGRAMS.contains(&program.as_str()) {
                    return RiskTier::ReadOnly;
                }
                RiskTier::ReversibleWrite
            }
        }
    }

    fn classify_git(argv: &[String]) -> RiskTier {
        match argv.get(1).map(String::as_str) {
            Some("status") | Some("log") | Some("diff") | Some("show") | Some("branch") | Some("rev-parse") | None => RiskTier::ReadOnly,
            Some("clone") | Some("fetch") | Some("pull") | Some("push") | Some("remote") => RiskTier::Network,
            Some("reset") | Some("clean") | Some("checkout") | Some("restore") | Some("rebase") => RiskTier::Destructive,
            _ => RiskTier::ReversibleWrite,
        }
    }

    /// Decide an operation against the policy. Deny-by-default.
    pub fn decide(&self, op: &Operation) -> Decision {
        let tier = Self::classify(op);
        if let Operation::Shell { .. } = op {
            let program = op.program().unwrap_or_default();
            if self.policy.denied_programs.iter().any(|p| p == &program) {
                return Decision::deny(tier, format!("{program} is a denied program"));
            }
        }
        if tier > self.policy.max_tier {
            return Decision::deny(tier, format!("tier {} exceeds policy max {}", tier.as_str(), self.policy.max_tier.as_str()));
        }
        match op {
            Operation::ReadFile { path } => self.check_read(path, tier),
            Operation::WriteFile { path } => self.check_write(path, tier),
            Operation::Shell { argv } => self.check_shell(argv, tier),
        }
    }

    fn check_read(&self, path: &Path, tier: RiskTier) -> Decision {
        if self.policy.readable_roots.is_empty() {
            return Decision::allow(tier);
        }
        if self.policy.readable_roots.iter().any(|r| path.starts_with(r)) {
            Decision::allow(tier)
        } else {
            Decision::deny(tier, format!("{} is outside readable roots", path.display()))
        }
    }

    fn check_write(&self, path: &Path, tier: RiskTier) -> Decision {
        if self.policy.writable_roots.iter().any(|r| path.starts_with(r)) {
            Decision::allow(tier)
        } else {
            Decision::deny(tier, format!("{} is outside writable roots", path.display()))
        }
    }

    fn check_shell(&self, argv: &[String], tier: RiskTier) -> Decision {
        let program = Operation::Shell { argv: argv.to_vec() }.program().unwrap_or_default();
        if tier == RiskTier::Network && !self.policy.allow_network {
            return Decision::deny(tier, "network egress is disabled");
        }
        if self.policy.allowed_programs.iter().any(|p| p == &program) {
            Decision::allow(tier)
        } else {
            Decision::deny(tier, format!("{program} is not an allowed program"))
        }
    }

    /// Convenience: `true` only when [`Self::decide`] allows.
    pub fn is_allowed(&self, op: &Operation) -> bool {
        self.decide(op).allowed
    }
}

// --------------------------------------------------------------------------- backend

/// What a sandboxed backend can do; capabilities are reported by the backend, never assumed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub can_exec: bool,
    pub can_read_file: bool,
    pub can_write_file: bool,
    pub network: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Error surfaced by a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    Denied(String),
    NotFound(PathBuf),
    Io(String),
    TimedOut,
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(r) => write!(f, "denied: {r}"),
            Self::NotFound(p) => write!(f, "not found: {}", p.display()),
            Self::Io(m) => write!(f, "io: {m}"),
            Self::TimedOut => write!(f, "timed out"),
        }
    }
}

impl std::error::Error for BackendError {}

/// Minimal backend contract: exec, read_file, write_file, capabilities. Sync on purpose so a
/// `tokio` wrapper or a raw `std` implementation both fit without boxing futures.
pub trait ExecutionBackend: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn exec(&self, argv: &[String], cwd: &Path) -> Result<ExecOutcome, BackendError>;
    fn read_file(&self, path: &Path) -> Result<Vec<u8>, BackendError>;
    fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<(), BackendError>;
}

/// A backend that refuses everything; useful as a safe default and in tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopBackend;

impl ExecutionBackend for NoopBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    fn exec(&self, _: &[String], _: &Path) -> Result<ExecOutcome, BackendError> {
        Err(BackendError::Denied("no backend".into()))
    }
    fn read_file(&self, _: &Path) -> Result<Vec<u8>, BackendError> {
        Err(BackendError::Denied("no backend".into()))
    }
    fn write_file(&self, _: &Path, _: &[u8]) -> Result<(), BackendError> {
        Err(BackendError::Denied("no backend".into()))
    }
}

/// A policy-gated decorator around any [`ExecutionBackend`]; the only way tools reach a backend.
pub struct GatedBackend<B: ExecutionBackend> {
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
        let d = self.engine.decide(&Operation::Shell { argv: argv.to_vec() });
        if !d.allowed {
            return Err(BackendError::Denied(d.reason));
        }
        if !self.inner.capabilities().can_exec {
            return Err(BackendError::Denied("backend cannot exec".into()));
        }
        self.inner.exec(argv, cwd)
    }

    pub fn read_file(&self, path: &Path) -> Result<Vec<u8>, BackendError> {
        let d = self.engine.decide(&Operation::ReadFile { path: path.to_path_buf() });
        if !d.allowed {
            return Err(BackendError::Denied(d.reason));
        }
        self.inner.read_file(path)
    }

    pub fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<(), BackendError> {
        let d = self.engine.decide(&Operation::WriteFile { path: path.to_path_buf() });
        if !d.allowed {
            return Err(BackendError::Denied(d.reason));
        }
        self.inner.write_file(path, bytes)
    }
}

// --------------------------------------------------------------------------- OS profiles

/// Native sandbox profile per OS; `select` is the only way to pick one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum SandboxProfile {
    LinuxLandlockSeccomp,
    MacOsSeatbelt,
    WindowsAppContainer,
    Wsl2Bridge,
}

impl SandboxProfile {
    pub const ALL: [SandboxProfile; 4] =
        [Self::LinuxLandlockSeccomp, Self::MacOsSeatbelt, Self::WindowsAppContainer, Self::Wsl2Bridge];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinuxLandlockSeccomp => "linux_landlock_seccomp",
            Self::MacOsSeatbelt => "macos_seatbelt",
            Self::WindowsAppContainer => "windows_app_container",
            Self::Wsl2Bridge => "wsl2_bridge",
        }
    }
}

/// Everything needed to confine a backend on one OS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSandboxSpec {
    pub profile: SandboxProfile,
    /// Working directory the confined process starts in.
    pub workdir: PathBuf,
    /// Roots writable inside the sandbox.
    pub writable_roots: Vec<PathBuf>,
    /// Roots readable inside the sandbox (empty = inherit).
    pub readable_roots: Vec<PathBuf>,
    /// Network egress permitted.
    pub network: bool,
    /// Extra argv prefixed to the command (e.g. `sandbox-exec -p`), empty when the kernel does it.
    pub launcher: Vec<String>,
}

impl LocalSandboxSpec {
    /// Pick the native profile for the given (`os`, `in_wsl`) pair. Unknown OSes fail closed to
    /// `None` so callers never silently run unconfined.
    pub fn select(os: &str, in_wsl: bool) -> Option<SandboxProfile> {
        match (os, in_wsl) {
            ("linux", false) => Some(SandboxProfile::LinuxLandlockSeccomp),
            ("linux", true) => Some(SandboxProfile::Wsl2Bridge),
            ("macos", _) => Some(SandboxProfile::MacOsSeatbelt),
            ("windows", _) => Some(SandboxProfile::WindowsAppContainer),
            _ => None,
        }
    }

    /// Profile for the compile target, or `None` on an unsupported target.
    pub fn for_current_os() -> Option<SandboxProfile> {
        let in_wsl = cfg!(target_os = "linux")
            && std::env::var_os("WSL_DISTRO_NAME").is_some()
            && Path::new("/proc/sys/kernel/osrelease").exists()
            && std::fs::read_to_string("/proc/sys/kernel/osrelease").map(|s| s.to_ascii_lowercase().contains("microsoft")).unwrap_or(false);
        Self::select(std::env::consts::OS, in_wsl)
    }

    /// Build a spec for `profile` around `workdir`.
    pub fn build(profile: SandboxProfile, workdir: impl Into<PathBuf>) -> Self {
        let workdir = workdir.into();
        let (writable_roots, launcher, network) = match profile {
            SandboxProfile::LinuxLandlockSeccomp => (vec![workdir.clone(), std::env::temp_dir()], Vec::new(), false),
            SandboxProfile::MacOsSeatbelt => (vec![workdir.clone(), std::env::temp_dir()], Vec::new(), false),
            SandboxProfile::WindowsAppContainer => (vec![workdir.clone()], Vec::new(), false),
            SandboxProfile::Wsl2Bridge => (vec![workdir.clone(), std::env::temp_dir()], vec!["wsl.exe".to_string()], true),
        };
        Self { profile, workdir, writable_roots, readable_roots: Vec::new(), network, launcher }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("LocalSandboxSpec serializes")
    }

    /// Deterministic profile table for diagnostics (sorted by name).
    pub fn profile_table() -> BTreeMap<&'static str, &'static str> {
        SandboxProfile::ALL.iter().map(|p| (p.as_str(), p.launcher_name())).collect()
    }
}

impl SandboxProfile {
    fn launcher_name(self) -> &'static str {
        match self {
            Self::LinuxLandlockSeccomp => "landlock+seccomp",
            Self::MacOsSeatbelt => "sandbox-exec",
            Self::WindowsAppContainer => "AppContainer",
            Self::Wsl2Bridge => "wsl.exe",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shell(line: &str) -> Operation {
        Operation::Shell { argv: line.split_whitespace().map(str::to_string).collect() }
    }

    fn engine(max: RiskTier, allowed: &[&str], network: bool) -> RiskPolicyEngine {
        RiskPolicyEngine::new(RiskPolicy {
            max_tier: max,
            allowed_programs: allowed.iter().map(|s| s.to_string()).collect(),
            writable_roots: vec![PathBuf::from("/tmp/work")],
            allow_network: network,
            ..RiskPolicy::default()
        })
    }

    #[test]
    fn classify_tiers() {
        assert_eq!(RiskPolicyEngine::classify(&Operation::ReadFile { path: "/etc/hosts".into() }), RiskTier::ReadOnly);
        assert_eq!(RiskPolicyEngine::classify(&Operation::WriteFile { path: "/tmp/x".into() }), RiskTier::ReversibleWrite);
        assert_eq!(RiskPolicyEngine::classify(&shell("cat foo.rs")), RiskTier::ReadOnly);
        assert_eq!(RiskPolicyEngine::classify(&shell("echo hi > out.txt")), RiskTier::ReversibleWrite, "redirection upgrades read-only programs");
        assert_eq!(RiskPolicyEngine::classify(&shell("/usr/bin/grep -n foo foo.rs")), RiskTier::ReadOnly);
        assert_eq!(RiskPolicyEngine::classify(&shell("curl https://example.com")), RiskTier::Network);
        assert_eq!(RiskPolicyEngine::classify(&shell("cargo build")), RiskTier::Network);
        assert_eq!(RiskPolicyEngine::classify(&shell("rm -rf /")), RiskTier::Destructive);
        assert_eq!(RiskPolicyEngine::classify(&shell("/bin/dd if=/dev/zero of=/dev/sda")), RiskTier::Destructive);
        assert_eq!(RiskPolicyEngine::classify(&shell("mkfs.ext4 /dev/sda1")), RiskTier::Destructive);
        assert_eq!(RiskPolicyEngine::classify(&shell("sudo rm x")), RiskTier::Destructive);
        assert_eq!(RiskPolicyEngine::classify(&shell("git status")), RiskTier::ReadOnly);
        assert_eq!(RiskPolicyEngine::classify(&shell("git clone https://x")), RiskTier::Network);
        assert_eq!(RiskPolicyEngine::classify(&shell("git reset --hard HEAD~1")), RiskTier::Destructive);
        assert!(RiskTier::ReadOnly < RiskTier::ReversibleWrite);
        assert!(RiskTier::ReversibleWrite < RiskTier::Network);
        assert!(RiskTier::Network < RiskTier::Destructive);
        assert_eq!(RiskTier::Network.as_str(), "network");
        use lyon_protocol::desktop::RiskLevel as RL;
        assert_eq!(RiskTier::ReadOnly.to_contract_level(), RL::SafeRead);
        assert_eq!(RiskTier::ReversibleWrite.to_contract_level(), RL::ReversibleUi);
        assert_eq!(RiskTier::Network.to_contract_level(), RL::ReversibleUi);
        assert_eq!(RiskTier::Destructive.to_contract_level(), RL::IrreversibleCommit);
    }

    #[test]
    fn policy_fails_closed() {
        let read_only = RiskPolicyEngine::default();
        assert!(read_only.is_allowed(&Operation::ReadFile { path: "/etc/hosts".into() }));
        assert!(!read_only.is_allowed(&Operation::WriteFile { path: "/tmp/work/x".into() }));
        assert!(!read_only.is_allowed(&shell("ls")), "no allowed programs => no shell");
        assert!(read_only.decide(&shell("ls")).reason.contains("not an allowed program"));
        assert!(read_only.decide(&shell("touch x")).reason.contains("exceeds policy max"), "reversible write exceeds read-only max");

        let e = engine(RiskTier::Network, &["ls", "cat", "curl", "git"], false);
        assert!(e.is_allowed(&shell("ls -la")));
        assert!(e.is_allowed(&shell("/bin/cat /tmp/work/a")), "program resolved via basename");
        assert!(!e.is_allowed(&shell("curl https://x")), "network classified but egress disabled");
        assert!(!e.is_allowed(&shell("git clone https://x")), "git clone is network and egress is off");
        assert!(e.is_allowed(&shell("git status")));
        assert!(!e.is_allowed(&shell("git reset --hard")), "git reset is destructive");
        assert!(!e.is_allowed(&shell("vim a")), "not in allowed list");
        assert!(!e.is_allowed(&shell("rm a")), "denied program even though tier is allowed");
        assert!(e.decide(&shell("rm a")).reason.contains("denied program"));
        assert!(!e.is_allowed(&Operation::WriteFile { path: "/etc/passwd".into() }), "outside writable roots");
        assert!(e.is_allowed(&Operation::WriteFile { path: "/tmp/work/a.rs".into() }));

        let net = engine(RiskTier::Network, &["curl"], true);
        assert!(net.is_allowed(&shell("curl https://example.com")));
        let destructive = engine(RiskTier::Destructive, &["rm", "dd"], false);
        assert!(!destructive.is_allowed(&shell("rm -rf /tmp/work")), "explicit deny list beats max_tier");
        assert!(destructive.decide(&shell("rm -rf /tmp/work")).reason.contains("denied program"));
        let tier_gate = engine(RiskTier::ReadOnly, &["rm"], false);
        assert!(tier_gate.decide(&shell("rm a")).reason.contains("denied program"), "deny list is checked before the tier gate");
        assert!(tier_gate.decide(&shell("touch a")).reason.contains("exceeds policy max"));
    }

    #[test]
    fn gated_backend_enforces_policy_before_touching_inner() {
        let gated = GatedBackend::new(NoopBackend, engine(RiskTier::ReadOnly, &["ls"], false));
        assert_eq!(gated.read_file(Path::new("/x")).unwrap_err(), BackendError::Denied("no backend".into()));
        assert!(matches!(gated.write_file(Path::new("/tmp/work/x"), b""), Err(BackendError::Denied(_))));
        assert!(matches!(gated.exec(&["ls".into()], Path::new("/tmp")), Err(BackendError::Denied(_))));
    }

    #[test]
    fn os_profile_selection_covers_four_profiles() {
        let all: Vec<_> = SandboxProfile::ALL.iter().map(|p| p.as_str()).collect();
        assert_eq!(all, ["linux_landlock_seccomp", "macos_seatbelt", "windows_app_container", "wsl2_bridge"]);
        assert_eq!(LocalSandboxSpec::select("linux", false), Some(SandboxProfile::LinuxLandlockSeccomp));
        assert_eq!(LocalSandboxSpec::select("linux", true), Some(SandboxProfile::Wsl2Bridge));
        assert_eq!(LocalSandboxSpec::select("macos", false), Some(SandboxProfile::MacOsSeatbelt));
        assert_eq!(LocalSandboxSpec::select("windows", false), Some(SandboxProfile::WindowsAppContainer));
        assert_eq!(LocalSandboxSpec::select("windows", true), Some(SandboxProfile::WindowsAppContainer));
        assert_eq!(LocalSandboxSpec::select("freebsd", false), None, "unknown OS fails closed");
        for p in SandboxProfile::ALL {
            let spec = LocalSandboxSpec::build(p, "/home/me/proj");
            assert_eq!(spec.profile, p);
            assert_eq!(spec.workdir, PathBuf::from("/home/me/proj"));
            assert!(spec.writable_roots.iter().any(|r| r == &spec.workdir));
            let v = spec.to_json();
            assert_eq!(v["profile"], json!(p));
            let back: LocalSandboxSpec = serde_json::from_value(v).unwrap();
            assert_eq!(back, spec);
        }
        let wsl = LocalSandboxSpec::build(SandboxProfile::Wsl2Bridge, "/mnt/c/work");
        assert_eq!(wsl.launcher, vec!["wsl.exe".to_string()]);
        assert!(wsl.network);
        assert!(!LocalSandboxSpec::build(SandboxProfile::LinuxLandlockSeccomp, "/w").network);
        assert_eq!(LocalSandboxSpec::profile_table().len(), 4);
        let current = LocalSandboxSpec::for_current_os();
        assert!(current.is_some(), "tests run on a supported OS");
    }
}
