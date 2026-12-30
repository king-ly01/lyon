//! Kernel policies shared by shell and background_run.
//!
//! A non-off policy is enforced by exactly one backend chosen per host: Landlock on
//! kernels with ABI 3 or newer, bubblewrap where Landlock is missing or too old, Seatbelt
//! on macOS. Windows has no backend that confines reads or writes to a directory, so
//! `workspace-write` and `read-only` refuse to run there; `dev-restricted` is the honest
//! Windows policy: the environment is restricted, the filesystem is not isolated.
//! [`SandboxPolicy::backend`] names the decision [`SandboxPolicy::shell`] acts on, so a
//! status line never reports a backend that will not be used.
use crate::{
    Result,
    platform::{self, Dir},
};
use std::{path::Path, process::Command};

#[cfg(target_os = "linux")]
pub(crate) mod seccomp;
#[cfg(windows)]
pub(crate) mod trial;
#[cfg(any(windows, test))]
mod apply;
#[cfg(any(windows, test))]
mod boundary;
#[cfg(any(windows, test))]
pub(crate) use boundary::is_short_segment;
#[cfg(any(windows, test))]
mod approval;

/// Expand and normalize a path supplied to an ordinary tool permission check, using the
/// same short-name and boundary rules as the sandbox trial worker.
#[cfg(windows)]
pub(crate) fn normalize_permission_path(path: &Path) -> Result<std::path::PathBuf> {
    boundary::guard(path)
}

/// Normalize a trusted root (workspace, attached directory or configuration directory).
#[cfg(windows)]
pub(crate) fn normalize_permission_root(path: &Path) -> Result<std::path::PathBuf> {
    boundary::trusted(path)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum SandboxPolicy {
    #[value(name = "off")]
    Off,
    #[default]
    #[value(name = "workspace-write")]
    WorkspaceWrite,
    #[value(name = "read-only")]
    ReadOnly,
    /// Environment only: basics after `env_clear`, workspace and system `PATH`, caches in
    /// the session temp directory. No filesystem isolation, and it never claims one.
    #[value(name = "dev-restricted")]
    DevRestricted,
}

type Root<'a> = (&'a Path, &'a Dir);

/// What `dev-restricted` is and is not, for `/doctor` and the status line.
const DEV_RESTRICTED_NOTICE: &str = "环境受限：env 清空为基础变量、PATH 限于工作区与系统目录、构建缓存指向会话临时目录；没有目录隔离后端，文件系统不隔离，workspace-write/read-only 在此主机被拒绝";

/// Why nothing is enforced on Windows: a restricted token drops privileges but leaves
/// every directory the user can write reachable, so it is not directory isolation and is
/// neither probed nor applied.
#[cfg(windows)]
const WINDOWS_REASON: &str = "Windows workspace isolation unavailable";

impl SandboxPolicy {
    pub(crate) fn preflight(self) -> Option<&'static str> {
        match Self::network_policy() {
            "invalid" => Some("LYON_SHELL_NETWORK must be deny, allow or empty"),
            "deny" if !cfg!(any(target_os = "linux", target_os = "macos")) =>
                Some("LYON_SHELL_NETWORK=deny: network isolation unavailable; no command executed"),
            _ if self.backend() == "unavailable" => Some(if cfg!(windows) && self == Self::WorkspaceWrite {
                "filesystem sandbox backend unavailable; approval cannot enable isolation. Use permitted workspace file tools or /permissions trial for a disposable Windows snapshot; no command executed"
            } else {
                "filesystem sandbox backend unavailable; approval cannot enable isolation. Check /doctor or use permitted workspace file tools; no command executed"
            }),
            _ => None,
        }
    }

    pub(crate) fn network_policy() -> &'static str {
        match std::env::var("LYON_SHELL_NETWORK").as_deref().map(str::trim) {
            Err(std::env::VarError::NotPresent) | Ok("") => "default",
            Ok(s) if s.eq_ignore_ascii_case("allow") => "allow",
            Ok(s) if s.eq_ignore_ascii_case("deny") => "deny",
            _ => "invalid",
        }
    }
    /// The network rule this policy actually applies. Read-only refuses the network even
    /// when the environment asks to allow it; an unreadable setting stays invalid so
    /// reports never hide the configuration error.
    pub(crate) fn effective_network(self) -> &'static str {
        self.effective_network_from(Self::network_policy())
    }
    fn effective_network_from(self, network: &'static str) -> &'static str {
        if network == "invalid" {
            network
        } else if self == Self::ReadOnly || network == "deny" {
            "deny"
        } else {
            network
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::WorkspaceWrite => "workspace-write",
            Self::ReadOnly => "read-only",
            Self::DevRestricted => "dev-restricted",
        }
    }

    /// The backend enforcing this policy on this host: `off`, `unavailable`, `seatbelt`,
    /// `landlock` or `bwrap`. A stable name for runtime diagnostics, never a translated
    /// string, and the same decision [`Self::shell`] makes.
    pub fn backend(self) -> &'static str {
        self.enforced_by().unwrap_or("unavailable")
    }

    pub(crate) fn backend_error(self) -> Option<String> {
        self.enforced_by().err().map(|error| error.to_string())
    }

    pub fn status(self) -> String {
        if self == Self::DevRestricted {
            return format!("dev-restricted · {DEV_RESTRICTED_NOTICE}");
        }
        let backend = match self.enforced_by() {
            Ok(backend) => backend,
            Err(_) => return format!("{} · /doctor", crate::t!("{} 不可用", self.label())),
        };
        if backend == "off" {
            return "off".into();
        }
        #[cfg(target_os = "linux")]
        if backend == "landlock" {
            return match linux::abi() {
                Ok(Some(abi)) => format!("landlock ({}), ABI {abi}", self.label()),
                _ => format!("landlock ({})", self.label()),
            };
        }
        let summary = format!("{backend} ({})", self.label());
        #[cfg(target_os = "macos")]
        let summary = format!("{summary} · {MACOS_SEATBELT_NOTICE}");
        summary
    }

    /// The backend that enforces this policy, or the refusal that replaces it.
    fn enforced_by(self) -> Result<&'static str> {
        if self == Self::Off {
            return Ok("off");
        }
        if self == Self::DevRestricted {
            return Ok("dev-restricted");
        }
        #[cfg(target_os = "linux")]
        return Ok(linux::select().map_err(Self::refusal)?.backend());
        #[cfg(target_os = "macos")]
        return if Path::new(SANDBOX_EXEC).is_file() {
            Ok("seatbelt")
        } else {
            Err(Self::refusal("sandbox-exec is not installed"))
        };
        #[cfg(windows)]
        return Err(Self::refusal(WINDOWS_REASON));
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        Err(Self::refusal("no filesystem sandbox backend exists on this platform"))
    }

    /// The one refusal every non-off policy without a backend returns.
    fn refusal(reason: impl std::fmt::Display) -> Box<dyn std::error::Error + Send + Sync> {
        format!("{} ({reason}) · /doctor", crate::t!("{} 不可用", "sandbox")).into()
    }

    /// Whether Landlock ABI [`linux::MIN_ABI`] or newer is what enforces policies here.
    #[cfg(all(test, target_os = "linux"))]
    pub fn landlock_available() -> bool {
        matches!(linux::select(), Ok(linux::Selected::Landlock(_)))
    }

    pub(crate) fn shell<'a>(
        self,
        text: &str,
        root: Root<'a>,
        extra: impl Iterator<Item = Root<'a>>,
        shell_type: platform::ShellType,
    ) -> Result<Command> {
        let network = Self::network_policy();
        if network == "invalid" {
            return Err("LYON_SHELL_NETWORK must be deny, allow or empty".into());
        }
        let deny_network = self.effective_network_from(network) == "deny";
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        if deny_network && self == Self::Off {
            return Err("LYON_SHELL_NETWORK=deny: network isolation unavailable".into());
        }
        self.filesystem_shell(text, root, extra, deny_network, shell_type)
    }

    /// Whether a workspace-write shell on this host writes temporary files into a private
    /// namespace `/tmp` rather than a directory inside the workspace.
    pub(crate) fn private_tmp_namespace(self) -> bool {
        self == Self::WorkspaceWrite && self.backend() == "bwrap"
    }

    fn filesystem_shell<'a>(
        self,
        text: &str,
        root: Root<'a>,
        extra: impl Iterator<Item = Root<'a>>,
        _deny_network: bool,
        shell_type: platform::ShellType,
    ) -> Result<Command> {
        if matches!(self, Self::Off | Self::DevRestricted) {
            #[cfg(target_os = "macos")]
            if _deny_network {
                let mut command = Command::new(SANDBOX_EXEC);
                command.current_dir(root.0).args(["-p", "(version 1)(allow default)(deny network*)"]);
                wrapped_shell(&mut command, text);
                return Ok(command);
            }
            let mut command = platform::shell_command_typed(text, shell_type)?;
            command.current_dir(root.0);
            #[cfg(target_os = "linux")]
            if _deny_network {
                return seccomp::restrict(command);
            }
            return Ok(command);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::fs::MetadataExt;
            let roots: Vec<_> = std::iter::once(root).chain(extra).collect();
            for &(path, dir) in &roots {
                let current = std::fs::symlink_metadata(path)?;
                let pinned = dir.handle().metadata()?;
                if !current.is_dir()
                    || (current.dev(), current.ino()) != (pinned.dev(), pinned.ino())
                {
                    return Err(crate::t!("沙箱目录已更换").into());
                }
            }
            #[cfg(target_os = "linux")]
            return match linux::select().map_err(Self::refusal)? {
                linux::Selected::Landlock(abi) => {
                    let command = linux::shell(text, self, &roots, abi)?;
                    if _deny_network { seccomp::restrict(command) } else { Ok(command) }
                }
                linux::Selected::Bwrap(bin) => linux::wrapped(bin, text, self, &roots, _deny_network),
            };
            #[cfg(target_os = "macos")]
            {
                self.enforced_by()?;
                return mac_shell(text, self, &roots, _deny_network);
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (root, extra);
            self.enforced_by()
                .map(|_| unreachable!("only Off runs without a backend on this platform"))
        }
    }
}

#[cfg(target_os = "macos")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_descendant_network() {
    use std::net::TcpListener;
    let path = std::env::current_dir().unwrap();
    let dir = Dir::open_absolute(&path).unwrap();
    for deny in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let text = format!("echo ran; /bin/sh -c '/usr/bin/nc -z -w 2 127.0.0.1 {port}'");
        let output = mac_shell(&text, SandboxPolicy::WorkspaceWrite, &[(&path, &dir)], deny)
            .unwrap().output().unwrap();
        assert_eq!(output.stdout, b"ran\n", "{output:?}");
        assert_eq!(output.status.success(), !deny, "{output:?}");
        listener.set_nonblocking(true).unwrap();
        match listener.accept() {
            Ok(_) => assert!(!deny),
            Err(err) => assert!(deny && err.kind() == std::io::ErrorKind::WouldBlock, "{err}"),
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_denies_network_for_read_only_or_explicit_deny() {
    let path = std::env::current_dir().unwrap();
    let dir = Dir::open_absolute(&path).unwrap();
    for policy in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite] {
        let command = mac_shell("true", policy, &[(&path, &dir)], false).unwrap();
        let denied = mac_shell("true", policy, &[(&path, &dir)], true).unwrap();
        assert!(denied.get_args().any(|arg| arg.to_string_lossy().contains("(deny network*)")));
        assert_eq!(
            command
                .get_args()
                .any(|arg| arg.to_string_lossy().contains("(deny network*)")),
            policy == SandboxPolicy::ReadOnly
        );
    }
}

#[cfg(target_os = "macos")]
fn mac_shell(text: &str, policy: SandboxPolicy, roots: &[Root<'_>], deny_network: bool) -> Result<Command> {
    let mut command = Command::new(SANDBOX_EXEC);
    if policy == SandboxPolicy::WorkspaceWrite {
        for (i, (path, _)) in roots.iter().enumerate() {
            // Parameters are data, never interpolated as Scheme source.
            let path = path.to_str().ok_or(crate::t!("沙箱路径必须是 UTF-8"))?;
            command.arg("-D").arg(format!("ROOT{i}={path}"));
        }
    }
    let owned: Vec<&Path> = roots.iter().map(|(path, _)| *path).collect();
    command.current_dir(roots[0].0).args(["-p", &seatbelt_profile(policy, &owned, deny_network)]);
    wrapped_shell(&mut command, text);
    Ok(command)
}

/// What the Seatbelt profile on macOS enforces, spelled out for `/doctor` and the sandbox
/// prompt: PTYs stay open for read, write and ioctl, `TIOCSTI` key injection is refused by
/// ioctl number while `TIOCGWINSZ`/`TIOCSWINSZ` stay allowed, jobs and Apple events are
/// refused, and the twelve credential locations are refused for both read and write.
#[cfg(any(target_os = "macos", test))]
pub(crate) const MACOS_SEATBELT_NOTICE: &str = "Seatbelt: PTY 读写与 ioctl 已放行；TIOCSTI 注入按 ioctl 号拒绝（TIOCGWINSZ/TIOCSWINSZ 保留）；job-creation、appleevent-send 拒绝；SSH/AWS/GnuPG/kube/Docker/.netrc/.npmrc/git-credentials/password-store/gcloud/gh/Keychain 凭据读写一律拒绝";

/// The credential locations every policy refuses to read and write, as Seatbelt regexes.
#[cfg(any(target_os = "macos", test))]
const CREDENTIAL_DENIES: [&str; 12] = [
    "/\\.ssh(/|$)",
    "/\\.aws(/|$)",
    "/\\.gnupg(/|$)",
    "/\\.kube(/|$)",
    "/\\.docker/config\\.json$",
    "/\\.netrc$",
    "/\\.npmrc$",
    "/\\.git-credentials$",
    "/\\.password-store(/|$)",
    "/\\.config/gcloud(/|$)",
    "/\\.config/gh/hosts\\.yml$",
    "/Library/Keychains(/|$)",
];

/// The Seatbelt profile for `policy`: `allow default`, the write refusal with the
/// pseudo-terminals an interactive shell needs open (workspace-write only), the writable
/// roots (`ROOT{i}` parameters, data never Scheme source), then the refusals that must win
/// over every allow: `TIOCSTI` by ioctl number, job creation, Apple events, the credential
/// locations, and the network refusal of read-only or `LYON_SHELL_NETWORK=deny`. Seatbelt
/// lets the last matching rule win, so each refusal follows the allow it bounds.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn seatbelt_profile(policy: SandboxPolicy, roots: &[&Path], deny_network: bool) -> String {
    const PTY: &str = "(literal \"/dev/ptmx\") (regex #\"^/dev/ttys[0-9]+$\")";
    let mut profile = String::from(
        "(version 1)(allow default)(deny file-write*)(allow file-write* (literal \"/dev/null\"))",
    );
    if policy == SandboxPolicy::WorkspaceWrite {
        for operation in ["file-read*", "file-write*", "file-ioctl"] {
            profile.push_str(&format!("(allow {operation} {PTY})"));
        }
        profile.push_str("(allow file-write* (subpath \"/tmp\") (subpath \"/private/tmp\")");
        for i in 0..roots.len() {
            profile.push_str(&format!(" (subpath (param \"ROOT{i}\"))"));
        }
        profile.push(')');
    }
    profile.push_str("(deny file-ioctl (ioctl-command 0x80017472))(deny job-creation)(deny appleevent-send)");
    for operation in ["file-read*", "file-write*"] {
        profile.push_str(&format!("(deny {operation}"));
        for pattern in CREDENTIAL_DENIES {
            profile.push_str(&format!(" (regex #\"{pattern}\")"));
        }
        profile.push(')');
    }
    if policy == SandboxPolicy::ReadOnly || deny_network {
        profile.push_str("(deny network*)");
    }
    profile
}

#[cfg(test)]
#[test]
fn macos_seatbelt() {
    let profile = seatbelt_profile(SandboxPolicy::WorkspaceWrite, &[Path::new("/w")], false);
    assert!(profile.starts_with("(version 1)(allow default)(deny file-write*)"));
    assert!(profile.contains("(subpath (param \"ROOT0\"))") && !profile.contains("/w"));
    for operation in ["file-read*", "file-write*", "file-ioctl"] {
        let rule = format!("(allow {operation} (literal \"/dev/ptmx\") (regex #\"^/dev/ttys[0-9]+$\")");
        assert!(profile.contains(&rule), "{operation}");
    }
    assert!(!profile.contains("network*"), "workspace-write keeps the network");
    for (policy, deny_network) in
        [(SandboxPolicy::ReadOnly, false), (SandboxPolicy::WorkspaceWrite, false), (SandboxPolicy::WorkspaceWrite, true)]
    {
        let profile = seatbelt_profile(policy, &[], deny_network);
        assert!(profile.contains("(deny file-ioctl (ioctl-command 0x80017472))(deny job-creation)(deny appleevent-send)"));
        for operation in ["file-read*", "file-write*"] {
            let deny = rule(&profile, &format!("(deny {operation} "));
            for pattern in CREDENTIAL_DENIES {
                assert!(deny.contains(&format!("(regex #\"{pattern}\")")), "{operation} {pattern}");
            }
            let allow = profile.find("(allow file-write* (subpath").unwrap_or(0);
            assert!(profile.find(&format!("(deny {operation} ")).unwrap() > allow, "refusal must follow the allow");
        }
        assert_eq!(profile.ends_with("(deny network*)"), policy == SandboxPolicy::ReadOnly || deny_network);
        assert_eq!(profile.contains("ptmx"), policy == SandboxPolicy::WorkspaceWrite);
        assert!(!profile.contains("ROOT"));
    }
}

/// The single top-level rule of `profile` that starts with `prefix`, ending at its
/// matching `)` so a `(/|$)` inside a regex never ends the rule early.
#[cfg(test)]
fn rule<'a>(profile: &'a str, prefix: &str) -> &'a str {
    let start = profile.find(prefix).unwrap();
    let (mut depth, mut quoted) = (0usize, false);
    for (offset, c) in profile[start..].char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return &profile[start..start + offset + 1];
                }
            }
            _ => {}
        }
    }
    unreachable!("unbalanced rule")
}

#[cfg(test)]
#[test]
fn macos_sandbox_prompt() {
    assert!(MACOS_SEATBELT_NOTICE.contains("TIOCSTI") && MACOS_SEATBELT_NOTICE.contains("PTY"));
    // Only a host that really runs Seatbelt promises it; elsewhere the status stays silent.
    assert_eq!(SandboxPolicy::WorkspaceWrite.status().contains("TIOCSTI"), cfg!(target_os = "macos"));
}

#[cfg(test)]
#[test]
fn dev_restricted() {
    use clap::ValueEnum;
    let policy = SandboxPolicy::from_str("dev-restricted", false).unwrap();
    assert_eq!(policy, SandboxPolicy::DevRestricted);
    assert_eq!(policy.label(), "dev-restricted");
    assert_eq!(policy.backend(), "dev-restricted", "never reported as a filesystem backend");
    assert_eq!(policy.effective_network_from("default"), "default");
    let status = policy.status();
    assert!(status.contains("dev-restricted") && status.contains("不隔离"), "{status}");
    assert!(policy.preflight().is_none(), "{status}");
    // The restricted policies stay honestly refused on Windows.
    assert_eq!(
        SandboxPolicy::WorkspaceWrite.backend() == "unavailable",
        cfg!(windows),
        "workspace-write must not claim a backend it lacks"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn wrapped_shell(wrapper: &mut Command, text: &str) {
    let shell = platform::shell_command(text);
    wrapper.arg(shell.get_program()).arg("-c").arg(format!(
        "umask 022; {}", shell.get_args().last().unwrap().to_string_lossy()
    ));
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{
        fs::{File, OpenOptions},
        io,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::{
                fs::{MetadataExt, OpenOptionsExt},
                process::CommandExt,
            },
        },
        sync::OnceLock,
    };

    /// The lowest Landlock ABI treated as complete write protection: REFER (ABI 2)
    /// closes rename and link across directories and TRUNCATE (ABI 3) closes
    /// truncate(2) and O_TRUNC. Below it a policy would be reported as enforced while
    /// those writes stay open, so bubblewrap is used instead or the command refused.
    pub(super) const MIN_ABI: u32 = 3;

    const BWRAP_PATHS: [&str; 2] = ["/usr/bin/bwrap", "/bin/bwrap"];

    /// What enforces a non-off policy on this kernel.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Selected {
        Landlock(u32),
        Bwrap(&'static str),
    }

    impl Selected {
        pub(super) fn backend(&self) -> &'static str {
            match self {
                Self::Landlock(_) => "landlock",
                Self::Bwrap(_) => "bwrap",
            }
        }
    }

    /// One decision for `backend()`, `status()` and `shell()`.
    pub(super) fn select() -> std::result::Result<Selected, String> {
        if private_tmp()? {
            return bwrap().map(Selected::Bwrap).ok_or_else(||
                "LYON_PRIVATE_TMP=1 requires bubblewrap; cannot create a private /tmp namespace".into());
        }
        choose(abi(), bwrap)
    }

    fn private_tmp() -> std::result::Result<bool, String> {
        match std::env::var("LYON_PRIVATE_TMP").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("0" | "") => Ok(false),
            Ok("1") => Ok(true),
            _ => Err("LYON_PRIVATE_TMP must be 0 or 1".into()),
        }
    }

    /// Landlock when the kernel has every access the policy handles, else a bubblewrap
    /// that can really build the namespace, else a refusal naming both gaps.
    fn choose(
        landlock: io::Result<Option<u32>>,
        bwrap: impl FnOnce() -> Option<&'static str>,
    ) -> std::result::Result<Selected, String> {
        const NO_BWRAP: &str = ", and bubblewrap cannot build its namespace here";
        match landlock {
            Ok(Some(version)) if version >= MIN_ABI => Ok(Selected::Landlock(version)),
            Ok(Some(version)) => bwrap().map(Selected::Bwrap).ok_or_else(|| {
                format!("landlock ABI {version} < {MIN_ABI} would leave truncate and refer unconfined{NO_BWRAP}")
            }),
            Ok(None) => bwrap()
                .map(Selected::Bwrap)
                .ok_or_else(|| format!("landlock is not enabled on this kernel{NO_BWRAP}")),
            Err(error) => bwrap()
                .map(Selected::Bwrap)
                .ok_or_else(|| format!("landlock: {error}{NO_BWRAP}")),
        }
    }

    /// A bubblewrap that can build the namespace here, or None. The binary existing
    /// proves nothing: unprivileged user namespaces may be refused (AppArmor on Ubuntu
    /// 24.04, containers) and bwrap then exits before running anything. The probe runs
    /// the argv a read-only shell gets, so its answer is the shell's. The answer cannot
    /// change within a process and is made once.
    pub(super) fn bwrap() -> Option<&'static str> {
        static USABLE: OnceLock<Option<&'static str>> = OnceLock::new();
        *USABLE.get_or_init(|| {
            let bin = BWRAP_PATHS.into_iter().find(|path| {
                std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
            })?;
            let root = platform::open_absolute_dir(Path::new("/")).ok()?;
            let mut probe = wrapped(bin, "exit 0", SandboxPolicy::ReadOnly, &[(Path::new("/"), &root)], false).ok()?;
            probe.output().ok()?.status.success().then_some(bin)
        })
    }

    pub(super) fn wrapped(bin: &str, text: &str, policy: SandboxPolicy, roots: &[Root<'_>], deny_network: bool) -> Result<Command> {
        let mut cmd = Command::new(bin);
        // Register close_range before re-enabling only the pinned --bind-fd handles.
        if deny_network {
            cmd = seccomp::restrict(cmd)?;
        }
        // LNX-P0-5: no privilege may be gained past this exec, whatever bwrap, the shell or a
        // set-id descendant would otherwise be allowed. The probe and the real shell take the
        // same hook, so a backend that answers here is a backend that answers in a session.
        // SAFETY: prctl is async-signal-safe and changes only the child's own credentials.
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.args(["--die-with-parent", "--unshare-pid", "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev"]);
        if policy == SandboxPolicy::WorkspaceWrite {
            // A private tmpfs mounted before the pinned workspace binds keeps temporary
            // files out of host /tmp and out of the workspace. Host /tmp is never bound
            // writable: any root covering /tmp conflicts with the mount.
            if roots.iter().any(|(path, _)| Path::new("/tmp").starts_with(path)) {
                return Err("private /tmp conflicts with a writable root covering /tmp".into());
            }
            cmd.args(["--tmpfs", "/tmp"]);
            for &(path, dir) in roots {
                // Keep the validated inode pinned until bwrap consumes the descriptor.
                let file = dir.handle().try_clone()?;
                cmd.arg("--bind-fd").arg(file.as_raw_fd().to_string()).arg(path);
                // SAFETY: fcntl is async-signal-safe and changes only the child's copy.
                unsafe {
                    cmd.pre_exec(move || {
                        if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
        }
        cmd.arg("--chdir").arg(roots[0].0).arg("--");
        wrapped_shell(&mut cmd, text);
        Ok(cmd)
    }

    #[test]
    fn bwrap_only_grants_pinned_workspace_writes() {
        let (path, dir) = tests::temp_root("bwrap-args");
        for mode in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite] {
            let cmd = wrapped("bwrap", "true", mode, &[(&path, &dir)], false).unwrap();
            let args: Vec<_> = cmd.get_args().collect();
            assert!(args.iter().any(|a| *a == "--ro-bind"));
            assert_eq!(args.iter().any(|a| *a == "--bind-fd"), mode == SandboxPolicy::WorkspaceWrite);
            let tmpfs = args.iter().position(|a| *a == "--tmpfs");
            assert_eq!(tmpfs.is_some(), mode == SandboxPolicy::WorkspaceWrite);
            if let Some(tmpfs) = tmpfs {
                assert_eq!(args[tmpfs + 1], "/tmp");
                let bind = args.iter().position(|a| *a == "--bind-fd").unwrap();
                assert!(tmpfs < bind, "tmpfs must be mounted before workspace binds");
            }
        }
        let root = platform::open_absolute_dir(Path::new("/")).unwrap();
        assert!(wrapped("bwrap", "true", SandboxPolicy::WorkspaceWrite, &[(Path::new("/"), &root)], false).is_err());
        let tmp = platform::open_absolute_dir(Path::new("/tmp")).unwrap();
        assert!(wrapped("bwrap", "true", SandboxPolicy::WorkspaceWrite, &[(Path::new("/tmp"), &tmp)], false).is_err());
        let _ = std::fs::remove_dir_all(path);
    }

    /// LNX-P0-5: the bwrap command, probe and session alike, enters with
    /// `PR_SET_NO_NEW_PRIVS`, so a set-id binary inside the namespace cannot lift
    /// privileges even when the filesystem carries one.
    #[test]
    fn lnx_p0_5_rust_bwrap_probe() {
        let Some(bin) = bwrap() else {
            eprintln!("bwrap unavailable here; nothing to probe");
            return;
        };
        let root = platform::open_absolute_dir(Path::new("/")).unwrap();
        let roots = [(Path::new("/"), &root)];
        // The same constructor serves the probe ("exit 0") and every read-only shell.
        let mut probe = wrapped(bin, "exit 0", SandboxPolicy::ReadOnly, &roots, false).unwrap();
        let (ok, _) = tests::run(&mut probe);
        assert!(ok, "probe no longer passes once NO_NEW_PRIVS is set");
        let mut status = wrapped(bin, "grep NoNewPrivs /proc/self/status", SandboxPolicy::ReadOnly, &roots, false).unwrap();
        let (ok, text) = tests::run(&mut status);
        assert!(ok, "{text}");
        assert!(text.lines().any(|line| line.trim() == "NoNewPrivs:\t1"), "{text}");
        // The flag is read from a child that the shell started: it is inherited across
        // the exec chain bwrap -> sh -> grep, which is what NO_NEW_PRIVS guarantees.
        let (path, dir) = tests::temp_root("lnx-p0-5");
        let out = path.join("status");
        let text = format!("sh -c 'grep -E \"^(NoNewPrivs|Uid):\" /proc/self/status' > {}", out.display());
        let mut command = wrapped(bin, &text, SandboxPolicy::WorkspaceWrite, &[(path.as_path(), &dir)], false).unwrap();
        let (_, output) = tests::run(&mut command);
        let written = std::fs::read_to_string(&out).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&path);
        assert!(written.contains("NoNewPrivs:\t1"), "probe={output:?} written={written:?}");
        let real_uid = unsafe { libc::getuid() };
        let uid_line = written.lines().find(|line| line.starts_with("Uid:")).unwrap_or_default();
        let fields: Vec<&str> = uid_line.split_whitespace().collect();
        assert!(fields.len() >= 2 && fields[1].parse::<u32>() == Ok(real_uid), "{written:?}");
    }

    const VERSION: u32 = 1;
    const PATH_BENEATH: u32 = 1;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_EXEC: u64 = (1 << 0) | (1 << 2) | (1 << 3);

    // ABI 1 covers bits 0..=12. REFER arrived in 2, TRUNCATE in 3;
    // ABI 4 only adds network controls, which we do not request.
    fn handled(abi: u32) -> u64 {
        (1 << (12 + abi.min(3))) - 1
    }

    #[repr(C, packed)]
    struct PathBeneath {
        allowed_access: u64,
        parent_fd: i32,
    }

    pub(super) fn abi() -> io::Result<Option<u32>> {
        // SAFETY: VERSION requires a null attribute and size zero.
        let value = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<u64>(),
                0usize,
                VERSION,
            )
        };
        match value {
            1.. => Ok(Some(value as u32)),
            -1 => {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EPERM | libc::EACCES) => Ok(None),
                    _ => Err(e),
                }
            }
            _ => Err(io::Error::other("invalid Landlock ABI")),
        }
    }

    pub(super) fn shell(
        text: &str,
        policy: SandboxPolicy,
        roots: &[Root<'_>],
        abi: u32,
    ) -> Result<Command> {
        let mask = handled(abi);
        // SAFETY: the original ruleset attribute is a single u64 handled_access_fs.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &mask,
                size_of::<u64>(),
                0u32,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: creation returned a new close-on-exec fd, owned only here.
        let rules = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        let allow = |file: &File, allowed_access| -> io::Result<()> {
            let attr = PathBeneath {
                allowed_access,
                parent_fd: file.as_raw_fd(),
            };
            // SAFETY: both descriptors and the packed UAPI struct live through the call.
            if unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    rules.as_raw_fd(),
                    PATH_BENEATH,
                    &attr,
                    0u32,
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        };
        let open = |path: &str, flags| {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | flags)
                .open(path)
        };
        allow(&open("/", libc::O_DIRECTORY)?, READ_EXEC)?;
        for device in ["/dev/null", "/dev/zero", "/dev/tty"] {
            match open(device, 0) {
                Ok(file) => allow(&file, WRITE_FILE)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        if policy == SandboxPolicy::WorkspaceWrite {
            for (_, dir) in roots {
                allow(dir.handle(), mask & !READ_EXEC)?;
            }
        }
        // Bind cwd and grants to the original handles, not replaceable pathnames.
        let cwd = roots[0].1.handle().try_clone()?;
        let mut command = platform::shell_command(text);
        // SAFETY: no allocation or locks between fork and exec; both fds are captured.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(cwd.as_raw_fd()) < 0
                    || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) < 0
                    || libc::syscall(libc::SYS_landlock_restrict_self, rules.as_raw_fd(), 0u32) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(command)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{
            path::PathBuf,
            sync::atomic::{AtomicU64, Ordering},
        };

        /// A fresh directory below the system temp directory, opened the way the shell
        /// tool opens a workspace.
        pub(super) fn temp_root(tag: &str) -> (PathBuf, Dir) {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lyon-sbx-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            let dir = platform::open_absolute_dir(&path).unwrap();
            (path, dir)
        }

        /// Runs the child in the C locale: bash and coreutils translate `Permission denied`
        /// under a zh_CN environment, and the assertions below read that text.
        pub(super) fn run(command: &mut Command) -> (bool, String) {
            let output = command.env("LC_ALL", "C").output().unwrap();
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            (output.status.success(), text)
        }

        #[test]
        fn backend_by_landlock_abi_and_bwrap() {
            let enosys = || Err(io::Error::from_raw_os_error(libc::ENOSYS));
            let bwrap = || Some("/usr/bin/bwrap");
            assert_eq!(choose(Ok(Some(3)), bwrap), Ok(Selected::Landlock(3)));
            assert_eq!(choose(Ok(Some(4)), bwrap), Ok(Selected::Landlock(4)));
            assert_eq!(choose(Ok(Some(2)), bwrap), Ok(Selected::Bwrap("/usr/bin/bwrap")));
            assert_eq!(choose(Ok(None), bwrap), Ok(Selected::Bwrap("/usr/bin/bwrap")));
            assert_eq!(choose(enosys(), bwrap), Ok(Selected::Bwrap("/usr/bin/bwrap")));
            // Landlock below ABI 3, disabled or broken, with no usable bubblewrap: refused.
            for (landlock, gap) in [
                (Ok(Some(1u32)), "landlock ABI 1 < 3"),
                (Ok(Some(2u32)), "landlock ABI 2 < 3"),
                (Ok(None), "landlock is not enabled"),
                (enosys(), "landlock: "),
            ] {
                let refusal = choose(landlock, || None).unwrap_err();
                assert!(
                    refusal.contains(gap) && refusal.contains("bubblewrap"),
                    "{refusal}"
                );
            }
            assert_eq!(
                [1, 2, 3, 4, 5].map(handled),
                [0x1fff, 0x3fff, 0x7fff, 0x7fff, 0x7fff]
            );
        }

        #[test]
        fn refusal_names_the_way_out_and_the_gap() {
            let text = SandboxPolicy::refusal("landlock ABI 2 < 3").to_string();
            assert!(
                text.contains("/doctor") && text.contains("landlock ABI 2 < 3"),
                "{text}"
            );
            assert_eq!(SandboxPolicy::Off.backend(), "off");
            assert_eq!(SandboxPolicy::Off.status(), "off");
        }

        /// `backend()`, `status()` and `shell()` are three views of one decision.
        #[test]
        fn backend_status_and_shell_agree_on_this_kernel() {
            for policy in [SandboxPolicy::WorkspaceWrite, SandboxPolicy::ReadOnly] {
                let (path, dir) = temp_root("agree");
                let result = policy.shell("exit 0", (&path, &dir), std::iter::empty(), crate::platform::ShellType::Auto);
                match policy.backend() {
                    "landlock" | "bwrap" => assert!(result.is_ok(), "{policy:?}: {result:?}"),
                    "unavailable" => {
                        let error = result.expect_err("refused without a backend");
                        assert!(error.to_string().contains("/doctor"), "{error}");
                    }
                    other => panic!("unexpected backend {other}"),
                }
                let status = policy.status();
                assert!(status.contains(policy.label()), "{status}");
                if policy.backend() == "landlock" {
                    assert!(status.contains("ABI "), "{status}");
                }
                let _ = std::fs::remove_dir_all(path);
            }
        }

        /// The kernel enforces the policy for real: writes inside the workspace and
        /// the extra roots succeed, nothing else is writable, and truncate and rename
        /// across the boundary (the accesses ABI 3 and 2 added) are denied too.
        #[test]
        fn landlock_boundary_on_this_kernel() {
            if !SandboxPolicy::landlock_available() {
                eprintln!("skipping: Landlock ABI {MIN_ABI} does not enforce policies here");
                return;
            }
            let (ws, ws_dir) = temp_root("ll-ws");
            let (outside, _) = temp_root("ll-outside");
            let (extra, extra_dir) = temp_root("ll-extra");
            let shell = |policy: SandboxPolicy, text: String| {
                let mut command = policy
                    .shell(&text, (&ws, &ws_dir), std::iter::empty(), crate::platform::ShellType::Auto)
                    .unwrap();
                run(&mut command)
            };
            let outside_file = |name: &str| outside.join(name).display().to_string();

            let (ok, output) = shell(SandboxPolicy::WorkspaceWrite, "echo ok > inside.txt".into());
            assert!(ok, "{output}");
            assert_eq!(std::fs::read_to_string(ws.join("inside.txt")).unwrap(), "ok\n");

            let (ok, output) = shell(
                SandboxPolicy::WorkspaceWrite,
                format!("echo pwn > {}", outside_file("pwn.txt")),
            );
            assert!(!ok && output.contains("Permission denied"), "{output}");
            assert!(!outside.join("pwn.txt").exists());

            let seed = outside.join("seed.txt");
            std::fs::write(&seed, "keep\n").unwrap();
            let (ok, output) = shell(
                SandboxPolicy::WorkspaceWrite,
                format!("truncate -s 0 {}", seed.display()),
            );
            assert!(!ok && output.contains("Permission denied"), "{output}");
            assert_eq!(std::fs::read_to_string(&seed).unwrap(), "keep\n");
            let (ok, _) = shell(
                SandboxPolicy::WorkspaceWrite,
                format!("mv {} {}", seed.display(), ws.join("stolen.txt").display()),
            );
            assert!(!ok);
            assert!(seed.exists() && !ws.join("stolen.txt").exists());

            let mut command = SandboxPolicy::WorkspaceWrite
                .shell(
                    &format!(
                        "echo ok > '{}'",
                        extra.join("extra.txt").to_str().unwrap().replace('\'', "'\\''")
                    ),
                    (&ws, &ws_dir),
                    Some((extra.as_path(), &extra_dir)).into_iter(),
                    crate::platform::ShellType::Auto,
                )
                .unwrap();
            let (ok, output) = run(&mut command);
            assert!(ok, "{output}");
            assert!(extra.join("extra.txt").exists());

            let (ok, output) = shell(SandboxPolicy::ReadOnly, "echo pwn > inside.txt".into());
            assert!(!ok && output.contains("Permission denied"), "{output}");
            assert_eq!(std::fs::read_to_string(ws.join("inside.txt")).unwrap(), "ok\n");
            let (ok, output) = shell(SandboxPolicy::ReadOnly, "cat inside.txt".into());
            assert!(ok && output.contains("ok"), "{output}");

            let (ok, output) = shell(SandboxPolicy::Off, format!("echo ok > {}", outside_file("off.txt")));
            assert!(ok, "{output}");
            assert!(outside.join("off.txt").exists());

            for path in [ws, outside, extra] {
                let _ = std::fs::remove_dir_all(path);
            }
        }

        #[test]
        fn network_deny_preserves_pinned_bwrap_directory() {
            let (ws, dir) = temp_root("bind-fd");
            let probe = ws.join("probe");
            let mut file = OpenOptions::new().create_new(true).write(true).mode(0o700).open(&probe).unwrap();
            use std::io::Write;
            file.write_all(br#"#!/usr/bin/python3 -I
import os, socket, sys
args = sys.argv
i = args.index('--bind-fd')
assert os.path.samestat(os.fstat(int(args[i+1])), os.stat(args[i+2]))
try: socket.socket()
except PermissionError: pass
else: raise AssertionError('network enabled')
"#).unwrap();
            drop(file);
            for background in [false, true] {
                let mut cmd = wrapped(probe.to_str().unwrap(), "true", SandboxPolicy::WorkspaceWrite, &[(&ws, &dir)], true).unwrap();
                if background { seccomp::keep_task_session(&mut cmd).unwrap(); }
                let out = cmd.output().unwrap();
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            }
            std::fs::remove_dir_all(ws).unwrap();
        }

        /// Require real namespaces when LYON_RUST_REQUIRE_BWRAP is set.
        #[test]
        fn bwrap_boundary_when_namespaces_are_allowed() {
            let Some(bin) = bwrap() else {
                if std::env::var_os("LYON_RUST_REQUIRE_BWRAP").is_some() {
                    panic!("bubblewrap cannot build its namespace here and CI requires it");
                }
                eprintln!("skipping: no bubblewrap can build its namespace on this host");
                return;
            };
            let (ws, ws_dir) = temp_root("bwrap-ws");
            let (outside, _) = temp_root("bwrap-outside");
            let roots = [(ws.as_path(), &ws_dir)];
            let shell = |policy: SandboxPolicy, text: String| {
                run(&mut wrapped(bin, &text, policy, &roots, false).unwrap())
            };

            let (ok, output) = shell(SandboxPolicy::WorkspaceWrite, "echo ok > inside.txt".into());
            assert!(ok, "{output}");
            assert!(ws.join("inside.txt").exists());
            // Workspace-write always gets a private tmpfs at /tmp; the host directory
            // is untouched and a later launch sees none of the earlier files.
            let lock = format!("/tmp/.lyon-X{}-lock", std::process::id());
            assert!(!Path::new(&lock).exists());
            let (ok, output) = shell(SandboxPolicy::WorkspaceWrite,
                format!("test ! -e {outside} && echo lock > {lock} && test -s {lock}", outside=outside.display()));
            assert!(ok, "{output}");
            assert!(!Path::new(&lock).exists());
            assert!(shell(SandboxPolicy::WorkspaceWrite, format!("test ! -e {lock}")).0);
            let (ok, _) = shell(SandboxPolicy::ReadOnly, format!("touch {lock}"));
            assert!(!ok);
            assert!(!Path::new(&lock).exists());
            let (ok, output) = run(&mut wrapped(bin, "echo ok > offline.txt", SandboxPolicy::WorkspaceWrite, &roots, true).unwrap());
            assert!(ok && ws.join("offline.txt").exists(), "{output}");
            let (ok, _) = shell(
                SandboxPolicy::WorkspaceWrite,
                format!("echo pwn > {}", outside.join("pwn.txt").display()),
            );
            assert!(!ok);
            assert!(!outside.join("pwn.txt").exists());
            let (ok, _) = shell(SandboxPolicy::ReadOnly, "echo pwn > ro.txt".into());
            assert!(!ok);
            assert!(!ws.join("ro.txt").exists());

            let _ = std::fs::remove_dir_all(ws);
            let _ = std::fs::remove_dir_all(outside);
        }

        /// Loopback TCP, UDP and Unix listeners prove the boundary from both sides:
        /// the allowed child reaches them, the denied children reach none and their
        /// internal socketpair still works.
        #[test]
        fn network_boundary_allows_workspace_and_denies_readonly_and_explicit_deny() {
            use std::io::Read;
            use std::net::{TcpListener, UdpSocket};
            use std::os::unix::net::UnixListener;
            if SandboxPolicy::WorkspaceWrite.backend() == "unavailable" {
                return;
            }
            let (ws, ws_dir) = temp_root("net");
            let socket_path = ws.join("listener.sock");
            let probe = ws.join("probe.py");
            std::fs::write(
                &probe,
                r#"import socket, sys
mode = sys.argv[1]
tcp_port = int(sys.argv[2])
udp_port = int(sys.argv[3])
path = sys.argv[4]
if mode == "allow":
    s = socket.create_connection(("127.0.0.1", tcp_port), 2)
    s.sendall(b"t")
    s.close()
    u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    u.sendto(b"u", ("127.0.0.1", udp_port))
    u.close()
    v = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    v.connect(path)
    v.sendall(b"x")
    v.close()
else:
    for family, kind, target in [
        (socket.AF_INET, socket.SOCK_STREAM, ("127.0.0.1", tcp_port)),
        (socket.AF_INET, socket.SOCK_DGRAM, ("127.0.0.1", udp_port)),
        (socket.AF_UNIX, socket.SOCK_STREAM, path),
    ]:
        s = None
        try:
            s = socket.socket(family, kind)
            if kind == socket.SOCK_STREAM:
                s.settimeout(2)
                s.connect(target)
            else:
                s.sendto(b"u", target)
        except PermissionError:
            pass
        else:
            raise AssertionError(("connected under deny", family, kind))
        finally:
            if s is not None:
                s.close()
a, b = socket.socketpair()
a.sendall(b"p")
assert b.recv(1) == b"p"
a.close()
b.close()
"#,
            )
            .unwrap();
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let tcp_port = tcp.local_addr().unwrap().port();
            tcp.set_nonblocking(true).unwrap();
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let udp_port = udp.local_addr().unwrap().port();
            udp.set_nonblocking(true).unwrap();
            let unix = UnixListener::bind(&socket_path).unwrap();
            unix.set_nonblocking(true).unwrap();
            let command = |mode: &str| {
                format!("python3 {} {mode} {tcp_port} {udp_port} {}", probe.display(), socket_path.display())
            };
            let (ok, text) = run(
                &mut SandboxPolicy::WorkspaceWrite
                    .shell(&command("allow"), (&ws, &ws_dir), std::iter::empty(), crate::platform::ShellType::Auto)
                    .unwrap(),
            );
            assert!(ok, "allowed workspace cannot reach listeners: {text}");
            let (mut stream, _) = tcp.accept().expect("tcp listener received nothing");
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).unwrap();
            assert_eq!(&byte, b"t");
            let mut buffer = [0u8; 1];
            let _ = udp.recv_from(&mut buffer).expect("udp listener received nothing");
            assert_eq!(&buffer, b"u");
            let (mut ustream, _) = unix.accept().expect("unix listener received nothing");
            ustream.read_exact(&mut byte).unwrap();
            assert_eq!(&byte, b"x");
            let (ok, text) = run(
                &mut SandboxPolicy::ReadOnly
                    .shell(&command("deny"), (&ws, &ws_dir), std::iter::empty(), crate::platform::ShellType::Auto)
                    .unwrap(),
            );
            assert!(ok, "read-only did not deny every network path: {text}");
            let _ = std::fs::remove_dir_all(ws);
        }

        #[test]
        fn effective_network_reports_readonly_denial() {
            let from = |policy: SandboxPolicy, raw| policy.effective_network_from(raw);
            for raw in ["default", "allow"] {
                assert_eq!(from(SandboxPolicy::ReadOnly, raw), "deny");
                assert_eq!(from(SandboxPolicy::WorkspaceWrite, raw), raw);
                assert_eq!(from(SandboxPolicy::Off, raw), raw);
            }
            assert_eq!(from(SandboxPolicy::WorkspaceWrite, "deny"), "deny");
            assert_eq!(from(SandboxPolicy::Off, "deny"), "deny");
            assert_eq!(from(SandboxPolicy::ReadOnly, "invalid"), "invalid");
        }

        #[test]
        fn network_explicit_deny_selects_policy_enforcement() {
            use std::net::{TcpListener, UdpSocket};
            use std::os::unix::net::UnixListener;
            if SandboxPolicy::WorkspaceWrite.backend() == "unavailable" {
                return;
            }
            let marker = "LYON_TEST_NETWORK_DENY_CHILD";
            if std::env::var_os(marker).is_none() {
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "sandbox::linux::tests::network_explicit_deny_selects_policy_enforcement"])
                    .env("LYON_SHELL_NETWORK", "deny")
                    .env(marker, "1")
                    .status()
                    .unwrap();
                assert!(status.success());
                return;
            }
            assert_eq!(SandboxPolicy::network_policy(), "deny");
            let (ws, ws_dir) = temp_root("net-explicit-deny");
            let socket_path = ws.join("listener.sock");
            let probe = ws.join("probe.py");
            std::fs::write(
                &probe,
                r#"import socket, sys
tcp_port, udp_port, path = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
for family, kind, target in [
    (socket.AF_INET, socket.SOCK_STREAM, ("127.0.0.1", tcp_port)),
    (socket.AF_INET, socket.SOCK_DGRAM, ("127.0.0.1", udp_port)),
    (socket.AF_UNIX, socket.SOCK_STREAM, path),
]:
    s = None
    try:
        s = socket.socket(family, kind)
        if kind == socket.SOCK_STREAM:
            s.settimeout(2)
            s.connect(target)
        else:
            s.sendto(b"u", target)
    except PermissionError:
        pass
    else:
        raise AssertionError(("connected under deny", family, kind))
    finally:
        if s is not None:
            s.close()
a, b = socket.socketpair()
a.sendall(b"p")
assert b.recv(1) == b"p"
a.close()
b.close()
"#,
            )
            .unwrap();
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let unix = UnixListener::bind(&socket_path).unwrap();
            tcp.set_nonblocking(true).unwrap();
            udp.set_nonblocking(true).unwrap();
            unix.set_nonblocking(true).unwrap();
            let text = format!(
                "python3 {} {} {} {}",
                probe.display(),
                tcp.local_addr().unwrap().port(),
                udp.local_addr().unwrap().port(),
                socket_path.display()
            );
            let mut command = SandboxPolicy::WorkspaceWrite
                .shell(&text, (&ws, &ws_dir), std::iter::empty(), crate::platform::ShellType::Auto)
                .unwrap();
            let (ok, output) = run(&mut command);
            assert!(ok, "explicit deny did not deny every network path: {output}");
            let mut buffer = [0u8; 1];
            assert!(matches!(tcp.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));
            assert!(matches!(udp.recv_from(&mut buffer), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));
            assert!(matches!(unix.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));
            let _ = std::fs::remove_dir_all(ws);
        }
    }
}

/// Windows refuses every restricted policy before anything is spawned; only `off`
/// launches the plain shell.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn restricted_policies_are_refused_and_off_runs() {
        let path = std::env::temp_dir().join(format!("lyon-sbx-win-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let root = platform::open_absolute_dir(&path).unwrap();
        for policy in [SandboxPolicy::WorkspaceWrite, SandboxPolicy::ReadOnly] {
            assert_eq!(policy.backend(), "unavailable");
            let error = policy
                .shell("echo ran> marker.txt", (&path, &root), std::iter::empty(), crate::platform::ShellType::Auto)
                .err()
                .expect("refused");
            let error = error.to_string();
            assert!(
                error.contains("/doctor") && error.contains("Windows"),
                "{error}"
            );
            assert!(!path.join("marker.txt").exists(), "{policy:?} started a command");
        }
        let mut command = SandboxPolicy::Off
            .shell("echo ran> marker.txt", (&path, &root), std::iter::empty(), crate::platform::ShellType::Auto)
            .unwrap();
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(std::fs::read_to_string(path.join("marker.txt")).unwrap().trim(), "ran");
        let _ = std::fs::remove_dir_all(&path);
    }
}


/// Returns the canonical 4-OS native sandbox profile from `lyon-sandbox`.
#[allow(dead_code)]
pub fn native_os_profile() -> Option<lyon_sandbox::SandboxProfile> {
    lyon_sandbox::LocalSandboxSpec::for_current_os()
}

/// Classifies a shell command into the canonical `lyon-sandbox` risk tier.
#[allow(dead_code)]
pub fn classify_command_risk(command: &str) -> lyon_sandbox::RiskTier {
    let argv: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
    lyon_sandbox::RiskPolicyEngine::classify(&lyon_sandbox::Operation::Shell { argv })
}
