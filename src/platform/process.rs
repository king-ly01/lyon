// Part process of `platform.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

/// `session` reduced to the characters a directory name takes, within 32; the process id
/// when nothing is left.
fn session_id(session: &str) -> String {
    let id: String = session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    if id.is_empty() {
        format!("p{}", std::process::id())
    } else {
        id
    }
}

/// `<workspace>/.lyon-tmp/<session>`: where a session keeps temporary files when the
/// system takes none.
pub fn session_tmp_dir(workspace: &Path, session: &str) -> PathBuf {
    workspace.join(".lyon-tmp").join(session_id(session))
}

#[cfg(target_os = "linux")]
mod session_tmp {
    use super::*;
    use rustix::fs::{RenameFlags, ResolveFlags, openat2, renameat_with};
    use std::{
        collections::HashMap,
        fs::Metadata,
        io::Read,
        sync::{LazyLock, Mutex},
        time::{Duration, SystemTime},
    };

    const WEEK: Duration = Duration::from_secs(7 * 86_400);
    const LIMIT: usize = 64;

    // A reused inode alone must never let an old receipt authorize a new directory.
    fn identity(meta: &Metadata) -> Result<String> {
        let birth = meta.created()?.duration_since(SystemTime::UNIX_EPOCH)?;
        Ok(format!(
            "{}.{}.{}",
            meta.dev(),
            meta.ino(),
            birth.as_nanos()
        ))
    }

    fn owned(meta: &Metadata) -> bool {
        meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o077 == 0
    }

    struct Store {
        dir: Dir,
        scope: String,
    }

    impl Store {
        fn open(config: &Path, workspace: &Path, root: &Dir, parent: &Dir) -> Result<Self> {
            if config.starts_with(workspace) {
                return Err("session receipts must be outside the workspace".into());
            }
            let root_meta = root.file.metadata()?;
            let key = identity(&root_meta)?;
            let scope = format!(
                "lyon-session-v1 {key} {}",
                identity(&parent.file.metadata()?)?
            );
            // Tests have their own private trust root below the sandbox's TMPDIR.
            #[cfg(test)]
            let (mut dir, parts) = (
                open_absolute_dir(config.parent().ok_or("no fixture")?)?,
                vec!["config".to_owned()],
            );
            #[cfg(not(test))]
            let (mut dir, parts) = (root_dir()?, absolute(config)?);
            // Do not chmod existing configuration or accept a planted receipt directory.
            let first_private = parts.len();
            for (index, part) in parts
                .into_iter()
                .chain(["session-tmp-v1".to_owned(), key])
                .enumerate()
            {
                dir = match dir.child(&part) {
                    Ok(child) => child,
                    Err(e) if missing(e.as_ref()) => {
                        mkdirat(&dir.file, &part, Mode::RWXU)?;
                        dir.child(&part)?
                    }
                    Err(e) => return Err(e),
                };
                let meta = dir.file.metadata()?;
                if (meta.dev(), meta.ino()) == (root_meta.dev(), root_meta.ino())
                    || (index >= first_private && !owned(&meta))
                    || (meta.uid() != 0 && meta.uid() != rustix::process::geteuid().as_raw())
                    || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
                {
                    return Err(format!("untrusted config directory: {part}").into());
                }
            }
            let meta = dir.file.metadata()?;
            if meta.dev() != parent.file.metadata()?.dev() {
                return Err("cannot privately stage session directories".into());
            }
            Ok(Self { dir, scope })
        }

        fn proof(&self, name: &str, child: &Metadata, file: &File) -> Result<String> {
            Ok(format!(
                "{} {name} {} {}\n",
                self.scope,
                identity(child)?,
                identity(&file.metadata()?)?
            ))
        }

        fn register(&self, id: &str, child: &Dir) -> Result<Receipt> {
            let meta = child.file.metadata()?;
            let pid = std::process::id();
            let name = format!("{id}.{pid}.{}", meta.ino());
            let dir = self.dir.reopen()?;
            let file = self.dir.create_exclusive(&name)?;
            let receipt = Receipt { dir, name, file };
            receipt.file.try_lock()?;
            (&receipt.file)
                .write_all(self.proof(&receipt.name, &meta, &receipt.file)?.as_bytes())?;
            Ok(receipt)
        }

        // mkdirat doesn't return an fd. Open the new directory in private before
        // publishing it, so a racing workspace replacement can never get a receipt.
        fn publish(&self, parent: &Dir, id: &str) -> Result<Dir> {
            let tmp = temporary_name();
            mkdirat(&self.dir.file, tmp.as_str(), Mode::RWXU)?;
            let result = self.dir.child(&tmp).and_then(|child| {
                move_new(&self.dir, &tmp, parent, id)?;
                Ok(child)
            });
            if result.is_err() {
                let _ = self.dir.rmdir(&tmp);
            }
            result
        }

        fn sweep(&self, parent: &Dir, now: SystemTime) -> Result<()> {
            for entry in RawDir::read_from(&self.dir.file)?.take(LIMIT) {
                let entry = entry?;
                if entry.file_type() == FileType::RegularFile
                    && let Ok(name) = entry.file_name().to_str()
                {
                    let _ = self.reap(parent, name, now);
                }
            }
            Ok(())
        }

        fn reap(&self, parent: &Dir, name: &str, now: SystemTime) -> Result<()> {
            let mut parts = name.split('.');
            let id = parts.next().ok_or("missing session")?;
            let pid: u32 = parts.next().ok_or("missing pid")?.parse()?;
            if id != session_id(id) || !(1..=4_194_304).contains(&pid) {
                return Ok(());
            }
            let Some((mut file, _)) = self.dir.open_file(name)? else {
                return Ok(());
            };
            file.try_lock()?;
            let meta = file.metadata()?;
            let expired = |m: &Metadata| -> Result<bool> {
                Ok(owned(m) && now.duration_since(m.created()?.max(m.modified()?))? >= WEEK)
            };
            if meta.len() > 512 || !expired(&meta)? {
                return Ok(());
            }
            let child = subdir(parent, OsStr::new(id))?;
            let meta = child.file.metadata()?;
            if !expired(&meta)? || name != format!("{id}.{pid}.{}", meta.ino()) {
                return Ok(());
            }
            let mut text = String::new();
            Read::by_ref(&mut file)
                .take(513)
                .read_to_string(&mut text)?;
            if text != self.proof(name, &meta, &file)?
                || rustix::process::test_kill_process(Pid::from_raw(pid as i32).unwrap())
                    != Err(Errno::SRCH)
            {
                return Ok(());
            }
            // A session owns the directory, not arbitrary children left in it.
            for entry in RawDir::read_from(&child.file)?.take(3) {
                if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
                    return Ok(());
                }
            }
            // Linux has no unlink-if-same-inode. Claim the name without overwriting
            // anything, then compare against the still-open fd in private before rmdir.
            if !same(parent, id, &child.file) || !same(&self.dir, name, &file) {
                return Ok(());
            }
            let tmp = temporary_name();
            move_new(parent, id, &self.dir, &tmp)?;
            if same(&self.dir, &tmp, &child.file) && self.dir.rmdir(&tmp).is_ok() {
                if same(&self.dir, name, &file) {
                    self.dir.remove(name)?;
                }
            } else {
                move_new(&self.dir, &tmp, parent, id)?;
            }
            Ok(())
        }
    }

    fn move_new(from: &Dir, old: &str, to: &Dir, new: &str) -> Result<()> {
        Ok(renameat_with(
            &from.file,
            old,
            &to.file,
            new,
            RenameFlags::NOREPLACE,
        )?)
    }

    fn subdir(parent: &Dir, name: &OsStr) -> Result<Dir> {
        let fd = openat2(
            &parent.file,
            name,
            dir_flags(),
            Mode::empty(),
            ResolveFlags::NO_XDEV,
        )?;
        Ok(Dir { file: fd.into() })
    }

    fn same(parent: &Dir, name: &str, file: &File) -> bool {
        let Ok(stat) = statat(&parent.file, name, AtFlags::SYMLINK_NOFOLLOW) else {
            return false;
        };
        file.metadata()
            .is_ok_and(|m| m.dev() == stat.st_dev && m.ino() == stat.st_ino)
    }

    struct Receipt {
        dir: Dir,
        name: String,
        file: File,
    }

    impl Drop for Receipt {
        fn drop(&mut self) {
            if same(&self.dir, &self.name, &self.file) {
                let _ = self.dir.remove(&self.name);
            }
        }
    }

    struct Active {
        child: Dir,
        receipt: Option<Receipt>,
    }

    // SessionTmp in tools keeps only a path. Pin the original inode until its Drop,
    // even when private storage, birth times or cross-directory renames are unavailable.
    static ACTIVE: LazyLock<Mutex<HashMap<PathBuf, Active>>> = LazyLock::new(Mutex::default);

    #[cfg(test)]
    thread_local! {
        // Never consult the user's config from unit tests, including tools' Drop tests.
        pub(super) static FIXTURE: std::cell::RefCell<Option<(PathBuf, SystemTime)>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn create(root: &Dir, parent: &Dir, id: &str, path: &Path) -> Result<()> {
        #[cfg(not(test))]
        let (config, now) = (config_root().ok(), SystemTime::now());
        #[cfg(test)]
        let (config, now) = FIXTURE.with_borrow(|f| match f {
            Some((config, now)) => (Some(config.clone()), *now),
            None => (None, SystemTime::now()),
        });
        let store = config
            .and_then(|config| Store::open(&config, path.parent()?.parent()?, root, parent).ok());
        if let Some(store) = &store
            && same(root, ".lyon-tmp", &parent.file)
        {
            let _ = store.sweep(parent, now);
        }
        let active = if let Some(store) = store
            && let Ok(child) = store.publish(parent, id)
        {
            let receipt = store.register(id, &child).ok();
            Active { child, receipt }
        } else {
            mkdirat(&parent.file, id, Mode::RWXU)?;
            Active {
                child: parent.child(id)?,
                receipt: None,
            }
        };
        ACTIVE.lock().unwrap().insert(path.to_owned(), active);
        Ok(())
    }

    pub(super) fn finish(path: &Path) {
        let Some(active) = ACTIVE.lock().unwrap().remove(path) else {
            return;
        };
        drop(active.receipt);
        let id = path.file_name().unwrap().to_str().unwrap();
        if let Ok(parent) = open_absolute_dir(path.parent().unwrap())
            && same(&parent, id, &active.child.file)
            && empty_live(&active.child, 0).is_ok()
            && same(&parent, id, &active.child.file)
        {
            let _ = parent.rmdir(id);
        }
    }

    // Only normal Drop clears the contents of its own live session. Never cross a mount.
    fn empty_live(dir: &Dir, depth: usize) -> Result<()> {
        if depth >= 64 {
            return Err("session directory too deep".into());
        }
        for entry in RawDir::read_from(&dir.file)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            match unlinkat(&dir.file, name, AtFlags::empty()) {
                Err(Errno::ISDIR) => {
                    let child = subdir(dir, OsStr::from_bytes(name.to_bytes()))?;
                    empty_live(&child, depth + 1)?;
                    unlinkat(&dir.file, name, AtFlags::REMOVEDIR)?;
                }
                other => other?,
            }
        }
        Ok(())
    }
}

/// Creates the session's directory below the workspace and returns it.
pub fn create_session_tmp(workspace: &Path, session: &str) -> Result<PathBuf> {
    let dir = session_tmp_dir(workspace, session);
    let root = open_absolute_dir(workspace)?;
    let parent = root.child_or_create(".lyon-tmp")?;
    #[cfg(target_os = "linux")]
    session_tmp::create(&root, &parent, &session_id(session), &dir)?;
    #[cfg(all(unix, not(target_os = "linux")))]
    mkdirat(&parent.file, session_id(session).as_str(), Mode::RWXU)?;
    #[cfg(windows)]
    parent.mkdir(&session_id(session))?;
    Ok(dir)
}

/// Removes the session's directory below the workspace, for the end of a run whether it
/// reached its limit or was interrupted. Nothing happens when the directory is gone.
pub fn cleanup_session_tmp(workspace: &Path, session: &str) {
    #[cfg(target_os = "linux")]
    session_tmp::finish(&session_tmp_dir(workspace, session));
    #[cfg(not(target_os = "linux"))]
    if open_absolute_dir(workspace)
        .and_then(|root| root.child(".lyon-tmp"))
        .is_ok()
    {
        let _ = std::fs::remove_dir_all(session_tmp_dir(workspace, session));
    }
}

/// The variables a Unix child gets after `env_clear`: `HOME` and `USER` (from the password
/// database when unset or empty), `LANG` (`C.UTF-8` when empty), a `PATH` built by
/// [`extended_path`], `TMPDIR` pointing at the first directory that takes a file —
/// `tmp_fallback` when neither `$TMPDIR` nor `/tmp` does — and `PLAYWRIGHT_BROWSERS_PATH`
/// when `~/.cache/ms-playwright` exists.
#[cfg(unix)]
fn unix_child_env(
    parent: &ParentVars,
    passwd: Option<(OsString, PathBuf)>,
    tmp_fallback: Option<&Path>,
) -> Vec<(&'static str, OsString)> {
    let mut env = Vec::new();
    let home = parent
        .home
        .clone()
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| passwd.as_ref().map(|(_, home)| home.clone()));
    if let Some(home) = &home {
        env.push(("HOME", home.as_os_str().to_owned()));
    }
    if let Some(user) = parent
        .user
        .clone()
        .filter(|user| !user.is_empty())
        .or_else(|| passwd.as_ref().map(|(name, _)| name.clone()))
    {
        env.push(("USER", user));
    }
    env.push((
        "LANG",
        parent
            .lang
            .clone()
            .filter(|lang| !lang.is_empty())
            .unwrap_or_else(|| "C.UTF-8".into()),
    ));
    env.push(("PATH", extended_path(parent.path.as_deref(), home.as_deref())));
    let tmp = parent
        .tmpdir
        .clone()
        .or_else(|| tmp_fallback.filter(|dir| takes_a_file(dir)).map(PathBuf::from));
    if let Some(tmp) = tmp {
        env.push(("TMPDIR", tmp.into_os_string()));
    }
    if let Some(home) = &home {
        let browsers = home.join(".cache/ms-playwright");
        if browsers.is_dir() {
            env.push(("PLAYWRIGHT_BROWSERS_PATH", browsers.into_os_string()));
        }
    }
    env
}

/// Keeps the variables a Unix child needs after `env_clear`: see [`unix_child_env`]. The
/// tokio twin of [`keep_basics_std`] for a caller that builds its command with tokio.
/// Both then add the active profile's `env` and `tmpdir`, as the Windows pair does.
#[cfg(unix)]
#[allow(dead_code)]
pub fn keep_basics(command: &mut tokio::process::Command, tmp_fallback: Option<&Path>) {
    for (name, value) in unix_child_env(&ParentVars::current(), current_passwd_entry(), tmp_fallback) {
        command.env(name, value);
    }
    apply_extra_env(command.as_std_mut());
}

#[cfg(unix)]
pub fn keep_basics_std(command: &mut std::process::Command, tmp_fallback: Option<&Path>) {
    for (name, value) in unix_child_env(&ParentVars::current(), current_passwd_entry(), tmp_fallback) {
        command.env(name, value);
    }
    apply_extra_env(command);
}

/// Keeps the variables a Windows program needs to start and locate user/system tools
/// after `env_clear`, while still excluding API keys and secrets. Also configures Python
/// UTF-8 stdio so piped Chinese output is not mojibake under CP936/GBK.
#[cfg(any(windows, test))]
const WINDOWS_BASIC_ENVS: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "COMPUTERNAME",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "LOGONSERVER",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATH",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];

/// Writable build caches a sandboxed shell redirects into the session temp directory, so
/// no host `~/.cargo`, `GOMODCACHE` or global temp folder needs write access.
pub const SESSION_CACHE_ENVS: [(&str, &str); 5] = [
    ("GOCACHE", "go-build"),
    ("CARGO_TARGET_DIR", "cargo-target"),
    ("NPM_CONFIG_CACHE", "npm-cache"),
    ("PIP_CACHE_DIR", "pip-cache"),
    ("TMPDIR", ""),
];

/// The cache variables for a session temp directory `tmp` (its own `TMPDIR`).
pub fn session_cache_env(tmp: &Path) -> Vec<(&'static str, OsString)> {
    SESSION_CACHE_ENVS
        .iter()
        .map(|(name, dir)| {
            let path = if dir.is_empty() { tmp.to_path_buf() } else { tmp.join(dir) };
            (*name, path.into_os_string())
        })
        .collect()
}

#[cfg(test)]
mod session_env_tests {
    use super::*;

    #[test]
    fn windows_basic_envs() {
        let mut sorted = WINDOWS_BASIC_ENVS.to_vec();
        let original = sorted.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, original, "sorted, so a duplicate shows");
        assert!(WINDOWS_BASIC_ENVS.iter().all(|name| name.to_uppercase() == *name));
        for needed in ["PATH", "PATHEXT", "COMSPEC", "SYSTEMROOT", "TEMP", "TMP", "HOMEDRIVE", "HOMEPATH", "USERNAME", "WINDIR", "PROGRAMW6432", "COMMONPROGRAMW6432"] {
            assert!(WINDOWS_BASIC_ENVS.contains(&needed), "{needed}");
        }
        assert!(!WINDOWS_BASIC_ENVS.contains(&"USERPROFILE".to_string().as_str()) || WINDOWS_BASIC_ENVS.len() > 20);
        for secret in ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"] {
            assert!(!WINDOWS_BASIC_ENVS.iter().any(|name| name.contains(secret)), "{secret}");
        }
    }

    #[test]
    fn session_cache() {
        let tmp = Path::new("/session/.lyon-tmp");
        let env = session_cache_env(tmp);
        let names: Vec<_> = env.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["GOCACHE", "CARGO_TARGET_DIR", "NPM_CONFIG_CACHE", "PIP_CACHE_DIR", "TMPDIR"]);
        let value = |key: &str| env.iter().find(|(name, _)| *name == key).map(|(_, v)| v.to_string_lossy().into_owned()).unwrap();
        assert_eq!(value("TMPDIR"), "/session/.lyon-tmp");
        assert_eq!(value("CARGO_TARGET_DIR"), "/session/.lyon-tmp/cargo-target");
        assert_eq!(value("GOCACHE"), "/session/.lyon-tmp/go-build");
        assert!(env.iter().all(|(_, v)| !v.to_string_lossy().contains(".cargo") && !v.to_string_lossy().contains("GOMODCACHE")));
        assert!(!names.contains(&"CARGO_HOME") && !names.contains(&"GOMODCACHE"));
    }
}

#[cfg(windows)]
pub fn keep_basics(command: &mut tokio::process::Command) {
    for name in WINDOWS_BASIC_ENVS {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("PYTHONUTF8", "1");
    command.env("PYTHONIOENCODING", "utf-8");
    apply_extra_env(command.as_std_mut());
}

#[cfg(windows)]
pub fn keep_basics_std(command: &mut std::process::Command) {
    for name in WINDOWS_BASIC_ENVS {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("PYTHONUTF8", "1");
    command.env("PYTHONIOENCODING", "utf-8");
    apply_extra_env(command);
}

/// The configured `env` and `tmpdir` of the active profile (`profiles.rs`), on every
/// platform; after the basics, so a configured temp directory replaces the inherited one.
/// A child that gets no basics, a hook or an MCP server, calls it alone.
pub(crate) fn apply_extra_env(command: &mut std::process::Command) {
    for (name, value) in crate::profiles::extra_env() {
        command.env(name, value);
    }
}

/// Gives the file at `temporary` its final name `path` only when nothing of that name
/// exists, so a file another process published meanwhile is never replaced. The caller
/// removes the temporary name when it is left behind.
pub fn publish_new(temporary: &Path, path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        match rustix::fs::renameat_with(
            rustix::fs::CWD,
            temporary,
            rustix::fs::CWD,
            path,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) | Err(Errno::EXIST) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(not(unix))]
    {
        // Same non-overwriting move as staged publication: the caller's cleanup removes
        // the temporary name on either outcome, leaving one complete destination.
        match move_no_replace(temporary, path) {
            Ok(()) => Ok(()),
            Err(error) if already_exists(&error) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// A destination collision is a real result, never a transient scanner hold.
#[cfg(any(windows, test))]
fn already_exists(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::AlreadyExists
        || matches!(error.raw_os_error(), Some(80 | 183))
}

#[cfg(windows)]
pub(crate) fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<u16>>()
    };
    let (from, to) = (wide(from), wide(to));
    retry_transient(|| {
        // SAFETY: both paths are nul-terminated and live for the call.
        if unsafe { raw::move_file(from.as_ptr(), to.as_ptr()) } == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
}

/// The tree a child started through [`own_group`] leads, ended with everything in it
/// when dropped. On Unix it is the child's process group. On Windows it is the job
/// object the suspended child was assigned to before being resumed, closed here so that
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` ends the tree.
#[derive(Debug)]
pub struct Group {
    #[cfg(unix)]
    pid: Pid,
    #[cfg(windows)]
    job: OwnedHandle,
    armed: bool,
}

impl Group {
    /// The tree `child` leads; `None` when the child has no id or (on Windows) when
    /// creating/assigning the job object or resuming the child fails.
    pub fn of(child: &tokio::process::Child) -> Option<Self> {
        #[cfg(unix)]
        {
            Pid::from_raw(child.id()? as i32).map(|pid| Self { pid, armed: true })
        }
        #[cfg(windows)]
        {
            child.id()?;
            let job = raw::job(child)?;
            Some(Self { job, armed: true })
        }
    }

    /// Releases the guard after a normal exit so detached GUI apps launched by the command
    /// survive instead of being terminated on drop. Timeouts and cancellations leave the guard
    /// armed so runaway trees are still killed.
    pub fn disarm(&mut self) -> std::io::Result<()> {
        #[cfg(windows)]
        if !raw::clear_kill_on_close(&self.job) {
            return Err(std::io::Error::last_os_error());
        }
        self.armed = false;
        Ok(())
    }

    /// Ends every process in the tree now.
    pub fn kill(&self) {
        #[cfg(unix)]
        let _ = kill_process_group(self.pid, Signal::KILL);
        #[cfg(windows)]
        raw::terminate(&self.job);
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.armed {
            self.kill();
        }
    }
}

/// How long `taskkill.exe` may take to end a process tree before the helper itself
/// is killed and the operation reported as failed.
#[cfg(windows)]
const TASKKILL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Exact executable and arguments for ending a Windows process tree. Portable so
/// the argument order and fail-closed PID validation are unit-tested on Linux.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct TaskkillInvocation {
    exe: std::path::PathBuf,
    args: Vec<String>,
}

#[cfg(any(windows, test))]
fn taskkill_invocation(
    system_dir: &std::path::Path,
    pid: u32,
) -> std::result::Result<TaskkillInvocation, String> {
    if pid == 0 {
        return Err("refusing to terminate pid 0".into());
    }
    if !system_dir.is_absolute() {
        return Err(format!(
            "system directory is not absolute: {}",
            system_dir.display()
        ));
    }
    Ok(TaskkillInvocation {
        exe: system_dir.join("taskkill.exe"),
        args: vec!["/PID".into(), pid.to_string(), "/T".into(), "/F".into()],
    })
}

#[cfg(any(windows, test))]
fn build_taskkill_invocation(
    resolve_system_dir: impl FnOnce() -> std::result::Result<std::path::PathBuf, String>,
    pid: u32,
) -> std::result::Result<TaskkillInvocation, String> {
    if pid == 0 {
        return Err("refusing to terminate pid 0".into());
    }
    let system_dir = resolve_system_dir()?;
    taskkill_invocation(&system_dir, pid)
}

/// Waits for a bounded helper process, killing it on timeout, and reports a
/// nonzero exit as a helper failure distinct from a successful termination.
#[cfg(any(windows, test))]
fn wait_taskkill_child(
    mut child: std::process::Child,
    timeout: std::time::Duration,
) -> std::result::Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("taskkill helper failed (exit status {status})"));
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                let cleanup = terminate_taskkill_child(&mut child, deadline, timeout);
                let mut message = format!(
                    "taskkill helper timed out after {} ms",
                    timeout.as_millis()
                );
                if let Err(error) = cleanup {
                    message.push_str(&format!("; {error}"));
                }
                return Err(message);
            }
            Err(error) => {
                let cleanup = terminate_taskkill_child(&mut child, deadline, timeout);
                let mut message = format!("taskkill helper wait failed: {error}");
                if let Err(cleanup_error) = cleanup {
                    message.push_str(&format!("; {cleanup_error}"));
                }
                return Err(message);
            }
        }
    }
}

/// Kills a helper and reaps it before the one absolute `deadline` the caller has
/// already waited to, reporting either a failed kill (when the child is still
/// running) or a reap that could not finish in the time left.
#[cfg(any(windows, test))]
fn terminate_taskkill_child(
    child: &mut std::process::Child,
    deadline: std::time::Instant,
    timeout: std::time::Duration,
) -> std::result::Result<(), String> {
    let kill_error = child.kill().err();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                if let Some(error) = kill_error {
                    return Err(format!("kill reported failure: {error}"));
                }
                return Ok(());
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                return Err(match kill_error {
                    Some(error) => format!(
                        "kill failed ({error}) and helper did not exit before the {} ms deadline",
                        timeout.as_millis()
                    ),
                    None => format!(
                        "helper did not exit before the {} ms deadline after kill",
                        timeout.as_millis()
                    ),
                });
            }
            Err(error) => {
                return Err(match kill_error {
                    Some(kill_error) => {
                        format!("wait failed ({error}) after kill failed ({kill_error})")
                    }
                    None => format!("wait failed after kill: {error}"),
                });
            }
        }
    }
}

#[cfg(windows)]
fn kill_windows_tree(pid: u32) -> std::result::Result<(), String> {
    let invocation = build_taskkill_invocation(
        || {
            raw::system_directory()
                .map_err(|error| format!("GetSystemDirectoryW failed: {error}"))
        },
        pid,
    )?;
    let metadata = std::fs::metadata(&invocation.exe)
        .map_err(|error| format!("cannot resolve {}: {error}", invocation.exe.display()))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(format!(
            "resolved taskkill helper is not an executable file: {}",
            invocation.exe.display()
        ));
    }
    use std::os::windows::process::CommandExt;
    let child = std::process::Command::new(&invocation.exe)
        .args(&invocation.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", invocation.exe.display()))?;
    wait_taskkill_child(child, TASKKILL_TIMEOUT)
}

/// Ends the process `pid` and its descendants at once, whatever state it is in.
/// On Windows this resolves the absolute system `taskkill.exe` via the wide API
/// and fails closed: it never falls back to PATH, the current directory or the
/// executable's tree flag alone. Managed job objects (`Group::kill`) remain the
/// path for children Lyon launches itself.
pub fn kill(pid: u32) {
    #[cfg(unix)]
    if let Some(pid) = Pid::from_raw(pid as i32) {
        let _ = kill_process(pid, Signal::KILL);
    }
    #[cfg(windows)]
    {
        if let Err(error) = kill_windows_tree(pid) {
            eprintln!("cannot terminate process tree {pid}: {error}");
        }
    }
}

/// Resolves when the process is asked to terminate: SIGTERM where signals exist; never on
/// Windows, where Ctrl+C (`tokio::signal::ctrl_c`) is the only request.
pub fn terminate()
-> std::io::Result<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> {
    #[cfg(unix)]
    {
        let mut stream = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        Ok(Box::pin(async move {
            let _ = stream.recv().await;
        }))
    }
    #[cfg(windows)]
    {
        Ok(Box::pin(std::future::pending()))
    }
}

/// A file name as a tool may show it: valid UTF-8 as is (with `%` itself spelled
/// `%25`), and every byte of a broken sequence as `%XX`, so a name that is not UTF-8
/// is still listed, and spelled so that a tool path can name it again.
#[cfg(unix)]
pub fn printable_name(name: &OsStr) -> String {
    if let Some(text) = name.to_str() {
        return text.replace('%', "%25");
    }
    use std::os::unix::ffi::OsStrExt;
    let mut shown = String::new();
    let mut rest = name.as_bytes();
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                shown.push_str(&text.replace('%', "%25"));
                break;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                shown.push_str(&std::str::from_utf8(valid).unwrap_or("").replace('%', "%25"));
                let bad = error.error_len().unwrap_or(after.len());
                for byte in &after[..bad] {
                    shown.push_str(&format!("%{byte:02X}"));
                }
                rest = &after[bad..];
            }
        }
    }
    shown
}

/// A file name as a tool may show it: valid UTF-8 as is (with `%` itself spelled
/// `%25`). Windows names are UTF-16 and always render losslessly or near enough;
/// there is no byte-level fallback to spell.
#[cfg(not(unix))]
pub fn printable_name(name: &OsStr) -> String {
    name.to_string_lossy().replace('%', "%25")
}

/// The one name a tool path may resolve to below a directory: never empty, `.`,
/// `..`, a separator or a NUL, so a percent-decoded component can never escape the
/// directory it was meant to stay in. `openat` would refuse a slash itself, but only
/// after the literal lookup failed and with a confusing error; `.` and `..` it
/// happily follows.
#[cfg(any(unix, windows))]
pub(crate) fn checked_name(name: &std::ffi::OsStr) -> Result<&std::ffi::OsStr> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = name.as_bytes();
        if bytes.is_empty()
            || bytes == b"."
            || bytes == b".."
            || bytes.iter().any(|&b| b == b'/' || b == b'\0')
        {
            return Err("path must name an entry directly below the directory".into());
        }
    }
    #[cfg(windows)]
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.encode_wide().any(|unit| {
            unit == 0 || unit == u16::from(b'/') || unit == u16::from(b'\\') || unit < 0x20
        })
    {
        return Err("path must name an entry directly below the directory".into());
    }
    Ok(name)
}

/// Opens the entry `name` below `dir`: as spelled first, then with every `%XX`
/// turned back into its byte, and only when that decoded name is still exactly
/// one ordinary entry below `dir`. `.` is kept for [`Dir::reopen`], which names the
/// directory itself; anything else that is not one ordinary name is refused before
/// the kernel sees it.
#[cfg(unix)]
fn open_entry(
    dir: &File,
    name: &std::ffi::OsStr,
    flags: OFlags,
) -> Result<rustix::fd::OwnedFd> {
    if name != "." {
        checked_name(name)?;
    }
    match openat(dir, name, flags, Mode::empty()) {
        Err(Errno::NOENT) => openat(
            dir,
            checked_name(&resolve_name(name))?,
            flags,
            Mode::empty(),
        ),
        result => result,
    }
    .map_err(Into::into)
}

/// The name a tool path spells: that name with every `%XX` turned back into its
/// byte. Used only as a fallback after the literal name is missing, so a file really
/// named `a%20b` keeps opening as such.
#[cfg(unix)]
pub fn resolve_name(name: &OsStr) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    let Some(name) = name.to_str() else {
        return name.to_owned();
    };
    let mut bytes = Vec::with_capacity(name.len());
    let mut rest = name.as_bytes();
    while let Some(at) = rest.iter().position(|&b| b == b'%') {
        bytes.extend_from_slice(&rest[..at]);
        let hex = rest
            .get(at + 1..at + 3)
            .filter(|h| h.iter().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(byte) => {
                bytes.push(byte);
                rest = &rest[at + 3..];
            }
            None => {
                bytes.push(b'%');
                rest = &rest[at + 1..];
            }
        }
    }
    bytes.extend_from_slice(rest);
    OsString::from_vec(bytes)
}

/// A name a tool path spells with `%XX`: Windows names are UTF-16, so only `%25`
/// ever has to be undone.
#[cfg(windows)]
pub fn resolve_name(name: &OsStr) -> OsString {
    name.to_string_lossy().replace("%25", "%").into()
}
