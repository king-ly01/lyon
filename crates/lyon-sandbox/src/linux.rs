//! Linux: one `WorkspaceBoundary` drives both the bubblewrap (`bwrap`) argv and the Landlock
//! access ruleset, so the two layers can never disagree about what is writable. Only the
//! workspace (and an explicit private tmp) is writable; every other root is read-only.
use crate::is_path_contained_in_root;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundaryError {
    WriteOutsideWorkspace(PathBuf),
    EmptyPath,
    Invalid(&'static str),
}

impl std::fmt::Display for BoundaryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WriteOutsideWorkspace(p) => write!(f, "writable path escapes the workspace: {}", p.display()),
            Self::EmptyPath => write!(f, "empty path"),
            Self::Invalid(what) => write!(f, "invalid policy: {what}"),
        }
    }
}
impl std::error::Error for BoundaryError {}

/// What a candidate path is allowed to do under the boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteVerdict {
    Allowed,
    Denied(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceBoundary {
    pub workspace: PathBuf,
    pub read_only: Vec<PathBuf>,
    pub writable: Vec<PathBuf>,
    pub tmp: Option<PathBuf>,
    pub network: bool,
}

impl WorkspaceBoundary {
    pub fn new(workspace: impl Into<PathBuf>, network: bool) -> Self {
        Self { workspace: workspace.into(), read_only: Vec::new(), writable: Vec::new(), tmp: None, network }
    }

    pub fn add_read_only(&mut self, path: impl Into<PathBuf>) {
        self.read_only.push(path.into());
    }

    /// A private tmp inside the boundary's write set (bwrap mounts a tmpfs there).
    pub fn with_tmp(mut self, tmp: impl Into<PathBuf>) -> Self {
        self.tmp = Some(tmp.into());
        self
    }

    /// Writable roots must resolve inside the workspace; a symlink or `..` that escapes is refused.
    pub fn add_writable(&mut self, path: impl AsRef<Path>) -> Result<(), BoundaryError> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(BoundaryError::EmptyPath);
        }
        if !is_path_contained_in_root(path, &self.workspace) {
            return Err(BoundaryError::WriteOutsideWorkspace(path.to_path_buf()));
        }
        self.writable.push(path.to_path_buf());
        Ok(())
    }

    fn is_within(&self, candidate: &Path, root: &Path) -> bool {
        candidate == root || candidate.starts_with(root)
    }

    /// Decides a write to `candidate` without touching the filesystem beyond symlink resolution:
    /// allowed only inside the workspace, an extra writable root, or the private tmp.
    pub fn permits_write(&self, candidate: &Path) -> WriteVerdict {
        if let Some(tmp) = &self.tmp
            && self.is_within(candidate, tmp)
        {
            return WriteVerdict::Allowed;
        }
        let roots: Vec<&Path> = std::iter::once(self.workspace.as_path())
            .chain(self.writable.iter().map(PathBuf::as_path))
            .collect();
        for root in roots {
            if is_path_contained_in_root(candidate, root) {
                return WriteVerdict::Allowed;
            }
        }
        if candidate.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return WriteVerdict::Denied("parent-directory traversal leaves the workspace");
        }
        WriteVerdict::Denied("path resolves outside every writable root")
    }

    pub fn permits_read(&self, _candidate: &Path) -> bool {
        true
    }

    /// System roots bwrap binds read-only; `-try` variants keep the argv valid on merged-usr and
    /// split-usr layouts alike.
    const SYSTEM_READ_ONLY: [&'static str; 7] = ["/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/run"];

    /// The complete `bwrap` argv (the program itself included) wrapping `command`.
    pub fn bwrap_args(&self, command: &[String]) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "bwrap".into(),
            "--die-with-parent".into(),
            "--new-session".into(),
            "--cap-drop".into(),
            "ALL".into(),
            "--unshare-pid".into(),
            "--unshare-ipc".into(),
            "--unshare-uts".into(),
            "--unshare-cgroup".into(),
        ];
        for root in Self::SYSTEM_READ_ONLY {
            let flag = if root == "/usr" || root == "/etc" { "--ro-bind" } else { "--ro-bind-try" };
            args.push(flag.into());
            args.push(root.into());
            args.push(root.into());
        }
        args.extend(["--proc".into(), "/proc".into(), "--dev".into(), "/dev".into()]);
        match &self.tmp {
            Some(tmp) if tmp != Path::new("/tmp") => {
                args.extend(["--tmpfs".into(), "/tmp".into(), "--bind".into(), tmp.to_string_lossy().into_owned(), tmp.to_string_lossy().into_owned()]);
            }
            _ => args.extend(["--tmpfs".into(), "/tmp".into()]),
        }
        for extra in &self.read_only {
            if !Self::SYSTEM_READ_ONLY.contains(&extra.to_str().unwrap_or_default()) {
                args.extend(["--ro-bind-try".into(), extra.to_string_lossy().into_owned(), extra.to_string_lossy().into_owned()]);
            }
        }
        let ws = self.workspace.to_string_lossy().into_owned();
        args.extend(["--bind".into(), ws.clone(), ws.clone(), "--chdir".into(), ws]);
        if !self.network {
            args.extend(["--unshare-net".into()]);
        }
        args.push("--".into());
        args.extend(command.iter().cloned());
        args
    }

    pub fn landlock_rules(&self) -> LandlockRuleset {
        let mut rules = LandlockRuleset::default();
        let write_access = LandlockRuleset::WRITE;
        rules.allow(self.workspace.clone(), write_access);
        for extra in &self.writable {
            rules.allow(extra.clone(), write_access);
        }
        if let Some(tmp) = &self.tmp {
            rules.allow(tmp.clone(), write_access);
        }
        let read_access = LandlockRuleset::READ;
        for root in &self.read_only {
            rules.allow(root.clone(), read_access);
        }
        rules
    }

    pub fn to_json(&self) -> Value {
        json!(self)
    }
}

/// A Landlock access ruleset: handled accesses are denied unless a rule grants them, so the
/// rule list alone is the whole write policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandlockRuleset {
    pub rules: Vec<AccessRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Access {
    #[serde(rename = "fs.execute")]
    Execute,
    #[serde(rename = "fs.write_file")]
    WriteFile,
    #[serde(rename = "fs.write_dir")]
    WriteDir,
    #[serde(rename = "fs.remove_dir")]
    RemoveDir,
    #[serde(rename = "fs.remove_file")]
    RemoveFile,
    #[serde(rename = "fs.make_dir")]
    MakeDir,
    #[serde(rename = "fs.make_reg")]
    MakeReg,
    #[serde(rename = "fs.make_sock")]
    MakeSock,
    #[serde(rename = "fs.make_fifo")]
    MakeFifo,
    #[serde(rename = "fs.make_block")]
    MakeBlock,
    #[serde(rename = "fs.read_file")]
    ReadFile,
    #[serde(rename = "fs.read_dir")]
    ReadDir,
}

impl Access {
    /// The Landlock UAPI bit name as `landlock_create_ruleset` expects it.
    pub const fn landlock(self) -> &'static str {
        match self {
            Self::Execute => "LANDLOCK_ACCESS_FS_EXECUTE",
            Self::WriteFile => "LANDLOCK_ACCESS_FS_WRITE_FILE",
            Self::WriteDir => "LANDLOCK_ACCESS_FS_REMOVE_DIR",
            Self::RemoveDir => "LANDLOCK_ACCESS_FS_REMOVE_DIR",
            Self::RemoveFile => "LANDLOCK_ACCESS_FS_REMOVE_FILE",
            Self::MakeDir => "LANDLOCK_ACCESS_FS_MAKE_DIR",
            Self::MakeReg => "LANDLOCK_ACCESS_FS_MAKE_REG",
            Self::MakeSock => "LANDLOCK_ACCESS_FS_MAKE_SOCK",
            Self::MakeFifo => "LANDLOCK_ACCESS_FS_MAKE_FIFO",
            Self::MakeBlock => "LANDLOCK_ACCESS_FS_MAKE_BLOCK",
            Self::ReadFile => "LANDLOCK_ACCESS_FS_READ_FILE",
            Self::ReadDir => "LANDLOCK_ACCESS_FS_READ_DIR",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRule {
    pub path: PathBuf,
    pub access: Vec<Access>,
}

impl LandlockRuleset {
    pub const WRITE: [Access; 9] = [
        Access::WriteFile,
        Access::WriteDir,
        Access::RemoveDir,
        Access::RemoveFile,
        Access::MakeDir,
        Access::MakeReg,
        Access::MakeSock,
        Access::MakeFifo,
        Access::MakeBlock,
    ];
    pub const READ: [Access; 2] = [Access::ReadFile, Access::ReadDir];
    pub const HANDLED: [Access; 12] = [
        Access::Execute,
        Access::WriteFile,
        Access::WriteDir,
        Access::RemoveDir,
        Access::RemoveFile,
        Access::MakeDir,
        Access::MakeReg,
        Access::MakeSock,
        Access::MakeFifo,
        Access::MakeBlock,
        Access::ReadFile,
        Access::ReadDir,
    ];

    /// The bit set passed as `handled_access_fs` when creating the ruleset.
    pub fn handled_bits(&self) -> Vec<&'static str> {
        Self::HANDLED.iter().map(|a| a.landlock()).collect()
    }

    pub fn allow(&mut self, path: PathBuf, access: impl IntoIterator<Item = Access>) {
        let access: Vec<Access> = access.into_iter().collect();
        self.rules.push(AccessRule { path, access });
    }

    /// True when some rule grants a write access to a path that resolves inside `root`.
    pub fn grants_write(&self, candidate: &Path, root: &Path) -> bool {
        if !is_path_contained_in_root(candidate, root) {
            return false;
        }
        self.rules.iter().any(|rule| {
            rule.path == root && rule.access.iter().any(|a| Self::WRITE.contains(a))
        })
    }

    /// Every write-granting rule must sit inside the workspace: a rule on `/` or `/tmp` is a bug.
    pub fn verify(&self, workspace: &Path) -> Result<(), BoundaryError> {
        for rule in &self.rules {
            if rule.access.iter().any(|a| Self::WRITE.contains(a))
                && !is_path_contained_in_root(&rule.path, workspace)
            {
                return Err(BoundaryError::WriteOutsideWorkspace(rule.path.clone()));
            }
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("lyon-sbx-linux-{tag}-{}", std::process::id()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim.txt"), b"victim").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, ws.join("escape")).unwrap();
        (ws, outside)
    }

    #[test]
    fn boundary_denies_outside_writes_and_symlink_escapes() {
        let (ws, outside) = fixture("boundary");
        let mut boundary = WorkspaceBoundary::new(&ws, false);
        boundary.add_writable(ws.join("sub")).unwrap();
        assert!(matches!(boundary.permits_write(&ws.join("a.txt")), WriteVerdict::Allowed));
        assert!(matches!(boundary.permits_write(&ws.join("sub/deep/b.txt")), WriteVerdict::Allowed));
        assert!(matches!(boundary.permits_write(&outside.join("victim.txt")), WriteVerdict::Denied(_)));
        assert!(matches!(boundary.permits_write(Path::new("/tmp/lyon-escape")), WriteVerdict::Denied(_)));
        assert!(matches!(boundary.permits_write(&ws.join("../outside/victim.txt")), WriteVerdict::Denied(_)));
        #[cfg(unix)]
        assert!(matches!(boundary.permits_write(&ws.join("escape/victim.txt")), WriteVerdict::Denied(_)), "symlink escape");
        assert!(matches!(boundary.permits_write(&ws.join("sub/../../outside/victim.txt")), WriteVerdict::Denied(_)));
        assert!(matches!(boundary.permits_write(Path::new("")), WriteVerdict::Denied(_)));
        let err = boundary.add_writable(&outside).unwrap_err();
        assert!(err.to_string().contains("escapes the workspace"));
        #[cfg(unix)]
        assert!(matches!(boundary.add_writable(ws.join("escape/victim.txt")), Err(BoundaryError::WriteOutsideWorkspace(_))));
        let private = ws.join(".tmp");
        let boundary = WorkspaceBoundary::new(&ws, false).with_tmp(&private);
        assert!(matches!(boundary.permits_write(&private.join("x")), WriteVerdict::Allowed));
        assert!(matches!(boundary.permits_write(Path::new("/tmp/x")), WriteVerdict::Denied(_)));
        std::fs::remove_dir_all(ws.parent().unwrap()).ok();
    }

    #[test]
    fn landlock_ruleset_only_grants_writes_inside_the_workspace() {
        let (ws, outside) = fixture("landlock");
        let mut boundary = WorkspaceBoundary::new(&ws, false);
        boundary.add_writable(ws.join("sub")).unwrap();
        boundary.add_read_only(&outside);
        let rules = boundary.landlock_rules();
        rules.verify(&ws).unwrap();
        assert!(rules.grants_write(&ws.join("sub/x"), &ws));
        assert!(!rules.grants_write(&outside.join("victim.txt"), &ws));
        assert!(!rules.grants_write(&ws.join("escape/victim.txt"), &ws));
        assert!(rules.rules.iter().filter(|r| r.access.iter().any(|a| LandlockRuleset::WRITE.contains(a))).all(|r| r.path.starts_with(&ws)));
        assert!(rules.rules.iter().any(|r| r.path == outside && r.access == LandlockRuleset::READ));
        let mut bad = LandlockRuleset::default();
        bad.allow(PathBuf::from("/"), LandlockRuleset::WRITE);
        assert!(bad.verify(&ws).is_err());
        assert_eq!(LandlockRuleset::HANDLED.len(), 12);
        assert_eq!(rules.handled_bits()[1], "LANDLOCK_ACCESS_FS_WRITE_FILE");
        assert_eq!(serde_json::to_value(&rules).unwrap()["rules"][0]["access"][0], "fs.write_file");
        std::fs::remove_dir_all(ws.parent().unwrap()).ok();
    }

    #[test]
    fn bwrap_argv_binds_workspace_rw_everything_else_ro_and_drops_network() {
        let (ws, _) = fixture("argv");
        let boundary = WorkspaceBoundary::new(&ws, false).with_tmp(ws.join(".tmp"));
        let args = boundary.bwrap_args(&["sh".into(), "-c".into(), "true".into()]);
        assert_eq!(args[0], "bwrap");
        let ws_str = ws.to_string_lossy().into_owned();
        let bind = args.windows(2).position(|w| w[0] == "--bind" && w[1] == ws_str).expect("workspace bound");
        assert_eq!(args[bind + 2], ws_str);
        assert!(args.contains(&"--unshare-net".into()));
        assert!(args.contains(&"--cap-drop".into()) && args.contains(&"ALL".into()));
        assert!(args.contains(&"--ro-bind".into()));
        assert_eq!(args.iter().filter(|a| *a == "--bind").count(), 2, "workspace + private tmp are the only writable binds");
        assert_eq!(args.iter().filter(|a| *a == "--tmpfs").count(), 1);
        assert_eq!(args.last().unwrap(), "true");
        assert_eq!(args.iter().position(|a| a == "--").unwrap(), args.len() - 4);
        let net = WorkspaceBoundary::new(&ws, true).bwrap_args(&["true".into()]);
        assert!(!net.contains(&"--unshare-net".into()));
        std::fs::remove_dir_all(ws.parent().unwrap()).ok();
    }

    /// Real bubblewrap run when the host has it: the in-workspace write lands, the outside
    /// write and the symlink escape are both refused.
    #[test]
    #[cfg(target_os = "linux")]
    fn bwrap_refuses_outside_write_and_symlink_escape() {
        let (ws, outside) = fixture("bwrap");
        if !crate::capability::program_on_path("bwrap") {
            eprintln!("skip: bwrap not on PATH");
            return;
        }
        let boundary = WorkspaceBoundary::new(&ws, false);
        let run = |script: &str| {
            let args = boundary.bwrap_args(&["sh".into(), "-c".into(), script.into()]);
            let out = std::process::Command::new(&args[0]).args(&args[1..]).output().expect("spawn bwrap");
            (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let (ok, err) = run("echo inside > inside.txt");
        if !ok {
            eprintln!("skip: bwrap unusable in this environment: {err}");
            std::fs::remove_dir_all(ws.parent().unwrap()).ok();
            return;
        }
        assert_eq!(std::fs::read_to_string(ws.join("inside.txt")).unwrap().trim(), "inside");
        let home = std::env::var("HOME").unwrap_or_default();
        let (ok, _) = run(&format!("echo x > {home}/.lyon-bwrap-escape-{}", std::process::id()));
        assert!(!ok, "write outside the workspace must fail under bwrap");
        let (ok, _) = run("echo x > escape/victim.txt");
        assert!(!ok, "symlink escape must fail under bwrap");
        assert_eq!(std::fs::read_to_string(outside.join("victim.txt")).unwrap(), "victim");
        assert!(!outside.join("inside.txt").exists());
        std::fs::remove_dir_all(ws.parent().unwrap()).ok();
    }
}
