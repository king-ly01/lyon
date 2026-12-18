//! Kernel policies shared by shell and background_run.
use crate::{
    Result,
    platform::{self, Dir},
};
use std::{path::Path, process::Command};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum SandboxPolicy {
    #[value(name = "off")]
    Off,
    #[default]
    #[value(name = "workspace-write")]
    WorkspaceWrite,
    #[value(name = "read-only")]
    ReadOnly,
}

type Root<'a> = (&'a Path, &'a Dir);

impl SandboxPolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::WorkspaceWrite => "workspace-write",
            Self::ReadOnly => "read-only",
        }
    }

    pub fn status(self) -> String {
        if self == Self::Off {
            return "off".into();
        }
        #[cfg(target_os = "linux")]
        return match linux::abi() {
            Ok(Some(_)) => format!("landlock ({})", self.label()),
            Ok(None) if linux::bwrap().is_some() => format!("bwrap ({})", self.label()),
            Ok(None) => crate::t!("{} 不可用", "landlock/bwrap"),
            Err(e) => format!("landlock: {e}"),
        };
        #[cfg(target_os = "macos")]
        return if Path::new(SANDBOX_EXEC).is_file() {
            format!("seatbelt ({})", self.label())
        } else {
            crate::t!("{} 不可用", "seatbelt")
        };
        #[cfg(windows)]
        return if windows_sandbox::available() {
            format!("windows-job-probe ({}; no fs acl)", self.label())
        } else {
            crate::t!("{} 不可用", "windows-restricted-token")
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        "off".into()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub fn landlock_available() -> bool {
        linux::abi().unwrap().is_some()
    }

    pub(crate) fn shell<'a>(
        self,
        text: &str,
        root: Root<'a>,
        extra: impl Iterator<Item = Root<'a>>,
    ) -> Result<Command> {
        if self != Self::Off {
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
                {
                    let abi = linux::abi()?;
                    if abi.is_none() && let Some(bin) = linux::bwrap() {
                        return linux::wrapped(bin, text, self, &roots);
                    }
                    return linux::shell(text, self, &roots, linux::required_abi(abi)?);
                }
                #[cfg(target_os = "macos")]
                return mac_shell(text, self, &roots);
            }
            #[cfg(windows)]
            {
                let _ = extra;
                if self == Self::ReadOnly {
                    return Err(crate::t!(
                        "Windows 只读文件系统沙箱暂不可用，拒绝执行。仅 sandbox: off 允许无沙箱运行。"
                    )
                    .into());
                }
                windows_sandbox::ensure_available()?;
                let mut command = platform::shell_command(text);
                command.current_dir(root.0);
                return Ok(command);
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
            {
                let _ = extra;
                return Err(
                    crate::t!("沙箱不可用，拒绝执行。仅 sandbox: off 允许无沙箱运行。").into(),
                );
            }
        }
        let mut command = platform::shell_command(text);
        command.current_dir(root.0);
        Ok(command)
    }
}

#[cfg(target_os = "macos")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

#[cfg(all(test, target_os = "macos"))]
#[test]
fn only_read_only_seatbelt_denies_network() {
    let path = std::env::current_dir().unwrap();
    let dir = Dir::open_absolute(&path).unwrap();
    for policy in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite] {
        let command = mac_shell("true", policy, &[(&path, &dir)]).unwrap();
        assert_eq!(
            command
                .get_args()
                .any(|arg| arg.to_string_lossy().contains("(deny network*)")),
            policy == SandboxPolicy::ReadOnly
        );
    }
}

#[cfg(target_os = "macos")]
fn mac_shell(text: &str, policy: SandboxPolicy, roots: &[Root<'_>]) -> Result<Command> {
    let mut command = Command::new(SANDBOX_EXEC);
    let mut profile = String::from(
        "(version 1)(allow default)(deny file-write*)(allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\")",
    );
    if policy == SandboxPolicy::WorkspaceWrite {
        profile.push_str(" (subpath \"/tmp\") (subpath \"/private/tmp\")");
        for (i, (path, _)) in roots.iter().enumerate() {
            // Parameters are data, never interpolated as Scheme source.
            let path = path.to_str().ok_or(crate::t!("沙箱路径必须是 UTF-8"))?;
            command.arg("-D").arg(format!("ROOT{i}={path}"));
            profile.push_str(&format!(" (subpath (param \"ROOT{i}\"))"));
        }
    }
    profile.push(')');
    if policy == SandboxPolicy::ReadOnly {
        profile.push_str("(deny network*)");
    }
    command
        .current_dir(roots[0].0)
        .args(["-p", &profile, "/bin/sh", "-c", text]);
    Ok(command)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{
        fs::{File, OpenOptions},
        io,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::{fs::OpenOptionsExt, process::CommandExt},
        },
    };

    pub(super) fn bwrap() -> Option<&'static str> {
        ["/usr/bin/bwrap", "/bin/bwrap"].into_iter().find(|p| Path::new(p).is_file())
    }

    pub(super) fn wrapped(bin: &str, text: &str, policy: SandboxPolicy, roots: &[Root<'_>]) -> Result<Command> {
        let mut cmd = Command::new(bin);
        cmd.args(["--die-with-parent", "--unshare-pid", "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev"]);
        if policy == SandboxPolicy::WorkspaceWrite {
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
        cmd.arg("--chdir").arg(roots[0].0).args(["--", "/bin/sh", "-c", text]);
        Ok(cmd)
    }

    #[test]
    fn bwrap_only_grants_pinned_workspace_writes() {
        let path = Path::new("/tmp");
        let dir = crate::platform::open_absolute_dir(path).unwrap();
        for mode in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite] {
            let cmd = wrapped("bwrap", "true", mode, &[(path, &dir)]).unwrap();
            let args: Vec<_> = cmd.get_args().collect();
            assert!(args.iter().any(|a| *a == "--ro-bind"));
            assert_eq!(args.iter().any(|a| *a == "--bind-fd"), mode == SandboxPolicy::WorkspaceWrite);
        }
    }

    const VERSION: u32 = 1;
    pub(super) fn required_abi(abi: Option<u32>) -> Result<u32> {
        abi.ok_or_else(|| {
            crate::t!("沙箱不可用，拒绝执行。仅 sandbox: off 允许无沙箱运行。").into()
        })
    }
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
        let mut private_tmp = None;
        if policy == SandboxPolicy::WorkspaceWrite {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp_dir = std::env::temp_dir().join(format!(
                "lyon-sandbox-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&tmp_dir)?;
            if let Ok(fd) = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(&tmp_dir)
            {
                allow(&fd, mask & !READ_EXEC)?;
                private_tmp = Some(tmp_dir);
            }
            for (_, dir) in roots {
                allow(dir.handle(), mask & !READ_EXEC)?;
            }
        }
        // Bind cwd and grants to the original handles, not replaceable pathnames.
        let cwd = roots[0].1.handle().try_clone()?;
        let mut command = platform::shell_command(text);
        if let Some(tmp_dir) = &private_tmp {
            command.env("TMPDIR", tmp_dir);
        }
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

    #[test]
    fn filesystem_bits_by_abi() {
        assert!(
            required_abi(None)
                .unwrap_err()
                .to_string()
                .contains("sandbox: off")
        );
        assert_eq!(required_abi(Some(4)).unwrap(), 4);
        assert_eq!(
            [1, 2, 3, 4, 5].map(handled),
            [0x1fff, 0x3fff, 0x7fff, 0x7fff, 0x7fff]
        );
    }
}

#[cfg(windows)]
mod windows_sandbox {
    use crate::Result;
    use std::ffi::c_void;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_DUPLICATE: u32 = 0x0002;
    const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
    const TOKEN_ADJUST_DEFAULT: u32 = 0x0080;
    const DISABLE_MAX_PRIVILEGE: u32 = 0x1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn CreateRestrictedToken(
            existing_token_handle: *mut c_void,
            flags: u32,
            disable_sid_count: u32,
            sids_to_disable: *const c_void,
            delete_privilege_count: u32,
            privileges_to_delete: *const c_void,
            restricted_sid_count: u32,
            sids_to_restrict: *const c_void,
            new_token_handle: *mut *mut c_void,
        ) -> i32;
    }

    pub(super) fn available() -> bool {
        let mut token: *mut c_void = std::ptr::null_mut();
        let mut restricted: *mut c_void = std::ptr::null_mut();
        unsafe {
            let ok_open = OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
                &mut token,
            );
            if ok_open == 0 || token.is_null() {
                return false;
            }
            let ok_restrict = CreateRestrictedToken(
                token,
                DISABLE_MAX_PRIVILEGE,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                &mut restricted,
            );
            if !restricted.is_null() {
                CloseHandle(restricted);
            }
            CloseHandle(token);
            ok_restrict != 0
        }
    }

    pub(super) fn ensure_available() -> Result<()> {
        if available() {
            Ok(())
        } else {
            Err(crate::t!(
                "Windows 受限令牌沙箱不可用，拒绝执行。仅 sandbox: off 允许无沙箱运行。"
            )
            .into())
        }
    }
}
