use crate::{
    Result,
    permissions::{Change, Permissions},
    platform,
};
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const VERSION: u64 = 1;
const MAX_NAME: usize = 128;
const MAX_BYTES: u64 = 128 * 1024;
const MAX_ENTRIES: usize = 64;
const HASH_LEN: usize = 16;
const MAX_TIMEOUT: u64 = crate::agents::MAX_TIMEOUT_SECS;
const NOT_A_SESSION: &str = "subagent records: not a session id";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Running,
    Completed,
    Verified,
    VerificationFailed,
    TimedOut,
    Failed,
    Cancelled,
    Interrupted,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Verified => "verified",
            Self::VerificationFailed => "verification_failed",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "running" => Self::Running,
            "completed" => Self::Completed,
            "verified" => Self::Verified,
            "verification_failed" => Self::VerificationFailed,
            "timed_out" => Self::TimedOut,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "interrupted" => Self::Interrupted,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SubagentEntry {
    pub id: String,
    pub task_hash: String,
    pub agent: Option<String>,
    pub status: Status,
    pub permission_cap: Permissions,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub timeout_secs: u64,
    pub verify_passed: Option<bool>,
    pub verify_rounds: u8,
}

pub(super) struct Run {
    pub id: String,
    dir: PathBuf,
    session: String,
    workspace: String,
    _lock: Owner,
}

struct Record {
    next: u64,
    session: String,
    workspace: String,
    entries: Vec<SubagentEntry>,
}

#[cfg_attr(not(test), allow(dead_code))]
fn default_workspace() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|path| path.canonicalize().ok())
        .map(|path| platform::display_path(&path))
        .unwrap_or_else(|| ".".to_owned())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn begin_run(
    dir: &Path,
    session: &str,
    task_hash: &str,
    agent: Option<&str>,
    cap: Permissions,
    timeout_secs: u64,
    worktree: Option<(&Path, &str)>) -> Result<Run> {
    begin_run_in(dir, session, &default_workspace(), task_hash, agent, cap, timeout_secs, worktree)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn begin_run_in(
    dir: &Path,
    session: &str,
    workspace: &str,
    task_hash: &str,
    agent: Option<&str>,
    cap: Permissions,
    timeout_secs: u64,
    worktree: Option<(&Path, &str)>) -> Result<Run> {
    if workspace.is_empty() {
        return Err("subagent record: workspace binding is empty".into());
    }
    let path = path(dir, session)?;
    // A writable run records its worktree up front so a parent cancelled mid-run still
    // leaves the unfinished (possibly dirty) worktree discoverable for recovery.
    let (worktree_path, branch) = match worktree {
        Some((path, branch)) => (Some(platform::display_path(path)), Some(branch.to_owned())),
        None => (None, None),
    };
    let task_hash =
        digest(task_hash).ok_or("subagent record: the task hash must be 16 hex characters")?;
    if let Some(agent) = agent
        && !crate::agents::valid_name(agent)
    {
        return Err("subagent record: not an agent name".into());
    }
    if !(1..=MAX_TIMEOUT).contains(&timeout_secs) {
        return Err(format!("subagent record: timeout_secs must be 1..={MAX_TIMEOUT}").into());
    }
    let _session = lock(dir, &session_lock(session))?;
    let mut record = load(&path, session, workspace)?;
    let number = record.next.max(1);
    let id = format!("sub-{number}");
    record.next = number.checked_add(1).ok_or("subagent run IDs exhausted")?;
    record.entries.push(SubagentEntry {
        id: id.clone(),
        task_hash,
        agent: agent.map(str::to_owned),
        status: Status::Running,
        permission_cap: cap,
        worktree_path,
        branch,
        started_at: crate::log::now_ms(),
        finished_at: None,
        timeout_secs,
        verify_passed: None,
        verify_rounds: 0,
    });
    prune(&mut record);
    let name = run_lock(session, &id);
    let run = try_lock(dir, &name)?.ok_or("subagent run ID already in use")?;
    if let Err(error) = save(&path, &record) {
        drop(run);
        if let Ok(root) = platform::open_absolute_dir(dir) {
            let _ = root.remove(&name);
        }
        return Err(error);
    }
    Ok(Run {
        id,
        dir: dir.to_owned(),
        session: session.to_owned(),
        workspace: workspace.to_owned(),
        _lock: run,
    })
}

pub(super) fn finish_run(
    run: &Run,
    status: &str,
    retained: Option<(&Path, &str)>,
    passed: Option<bool>,
    rounds: u8,
) -> Result<()> {
    let status = Status::parse(status)
        .filter(|status| *status != Status::Running)
        .ok_or("subagent record: a finished run needs a final status")?;
    let (worktree_path, branch) = match retained {
        Some((path, branch)) => (Some(platform::display_path(path)), Some(branch.to_owned())),
        None => (None, None),
    };
    let path = path(&run.dir, &run.session)?;
    {
        let _session = lock(&run.dir, &session_lock(&run.session))?;
        let mut record = load(&path, &run.session, &run.workspace)?;
        let entry = record
            .entries
            .iter_mut()
            .find(|entry| entry.id == run.id)
            .ok_or("subagent record: the run is not in the session's record")?;
        if entry.status != Status::Running {
            return Err("subagent run already finished".into());
        }
        entry.status = status;
        entry.finished_at = Some(crate::log::now_ms());
        // `None` means the worktree was confirmed clean and removed; a retained one keeps its path.
        entry.worktree_path = worktree_path;
        entry.branch = branch;
        entry.verify_passed = passed;
        entry.verify_rounds = rounds;
        save(&path, &record)?;
    }
    if let Ok(root) = platform::open_absolute_dir(&run.dir) {
        let _ = root.remove(run_lock(&run.session, &run.id));
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn list(dir: &Path, session: &str) -> Result<Vec<SubagentEntry>> {
    list_in(dir, session, &default_workspace())
}

pub(super) fn list_in(dir: &Path, session: &str, workspace: &str) -> Result<Vec<SubagentEntry>> {
    Ok(load(&path(dir, session)?, session, workspace)?.entries)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn recover(
    dir: &Path,
    session: &str,
    on_interrupted: impl FnMut(&SubagentEntry),
) -> Result<Vec<SubagentEntry>> {
    recover_in(dir, session, &default_workspace(), on_interrupted)
}

pub(super) fn recover_in(
    dir: &Path,
    session: &str,
    workspace: &str,
    mut on_interrupted: impl FnMut(&SubagentEntry),
) -> Result<Vec<SubagentEntry>> {
    let path = path(dir, session)?;
    let (entries, lost) = {
        let _session = lock(dir, &session_lock(session))?;
        let mut record = load(&path, session, workspace)?;
        let mut lost = Vec::new();
        for entry in &mut record.entries {
            if entry.status == Status::Running
                && let Some(held) = try_lock(dir, &run_lock(session, &entry.id))?
            {
                if let Ok(root) = platform::open_absolute_dir(dir) {
                    let _ = root.remove(run_lock(session, &entry.id));
                }
                drop(held);
                entry.status = Status::Interrupted;
                entry.finished_at = None;
                lost.push(entry.clone());
            }
        }
        if !lost.is_empty() {
            save(&path, &record)?;
        }
        (record.entries, lost)
    };
    for entry in &lost {
        on_interrupted(entry);
    }
    Ok(entries)
}

fn path(dir: &Path, session: &str) -> Result<PathBuf> {
    plain(session)
        .then(|| dir.join("subagents").join(format!("{session}.json")))
        .ok_or_else(|| NOT_A_SESSION.into())
}

fn plain(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= MAX_NAME
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn digest(text: &str) -> Option<String> {
    (text.len() == HASH_LEN && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| text.to_ascii_lowercase())
}

fn session_lock(session: &str) -> String {
    format!(".lyon-subagents-{session}.lock")
}

fn run_lock(session: &str, id: &str) -> String {
    format!(".lyon-subagent-{session}-{id}.lock")
}

struct Owner(File);

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn open_lock(dir: &Path, name: &str) -> Result<File> {
    let root = platform::open_absolute_dir(dir)?;
    let file = match root.open_file(name)? {
        Some((file, _)) => file,
        None => match root.create_exclusive(name) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                root.open_file(name)?.ok_or(error)?.0
            }
            Err(error) => return Err(error.into()),
        },
    };
    Ok(file)
}

fn lock(dir: &Path, name: &str) -> Result<Owner> {
    let file = open_lock(dir, name)?;
    file.lock()?;
    Ok(Owner(file))
}

fn try_lock(dir: &Path, name: &str) -> Result<Option<Owner>> {
    let file = open_lock(dir, name)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Owner(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn subagents_dir(dir: &Path, create: bool) -> Result<Option<platform::Dir>> {
    let dir = if create {
        #[cfg(target_os = "linux")]
        let parent = platform::create_absolute_dir(dir)?;
        #[cfg(not(target_os = "linux"))]
        let parent = platform::open_absolute_dir(dir)?;
        match rustix::fs::mkdirat(parent.file(), "subagents", rustix::fs::Mode::RWXU) {
            Ok(()) => {
                let created = parent.child("subagents")?;
                rustix::fs::fchmod(created.file(), rustix::fs::Mode::RWXU)?;
                created
            }
            Err(rustix::io::Errno::EXIST) => parent.child("subagents")?,
            Err(error) => return Err(error.into()),
        }
    } else {
        match platform::open_absolute_dir(&dir.join("subagents")) {
            Ok(dir) => dir,
            Err(error) if platform::refusal(error.as_ref()) == Some(platform::Refusal::Missing) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
    };
    let meta = dir.file().metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o700 {
        return Err("subagents directory must be private to the current user".into());
    }
    Ok(Some(dir))
}

#[cfg(unix)]
fn private_record(dir: &platform::Dir, name: &std::ffi::OsStr) -> Result<Option<File>> {
    let Some((file, _)) = dir.open_file(name)? else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o600 {
        return Err("subagent record must be private to the current user".into());
    }
    Ok(Some(file))
}

#[cfg(unix)]
fn record_parts(path: &Path) -> Result<(&Path, &std::ffi::OsStr)> {
    let store = path.parent().and_then(Path::parent).ok_or(NOT_A_SESSION)?;
    Ok((store, path.file_name().ok_or(NOT_A_SESSION)?))
}

fn load(path: &Path, session: &str, workspace: &str) -> Result<Record> {
    let empty = || Record {
        next: 0,
        session: session.to_owned(),
        workspace: workspace.to_owned(),
        entries: Vec::new(),
    };
    #[cfg(unix)]
    let file = {
        let (store, name) = record_parts(path)?;
        let Some(dir) = subagents_dir(store, false)? else {
            return Ok(empty());
        };
        private_record(&dir, name)?
    };
    #[cfg(windows)]
    let file = platform::open_config(path)?;
    let Some(file) = file else {
        return Ok(empty());
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("subagent record too large; refusing to reset run IDs".into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    let record = parse(&value)
        .ok_or("unsupported subagent record; refusing to reset run IDs")?;
    if record.session != session || record.workspace != workspace {
        return Err("subagent record belongs to another session or workspace".into());
    }
    Ok(record)
}

fn save(path: &Path, record: &Record) -> Result<()> {
    let value = json!({
        "version": VERSION,
        "session": record.session,
        "workspace": record.workspace,
        "next": record.next,
        "entries": record.entries.iter().map(SubagentEntry::json).collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec(&value)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("subagent record too large".into());
    }
    #[cfg(unix)]
    {
        let (store, name) = record_parts(path)?;
        let dir = subagents_dir(store, true)?.ok_or("missing subagents directory")?;
        private_record(&dir, name)?;
        dir.write(name, &bytes, Some(std::fs::Permissions::from_mode(0o600)))?;
        dir.sync_all()
    }
    #[cfg(windows)]
    platform::atomic_config(path, &bytes)
}

fn parse(value: &Value) -> Option<Record> {
    if value["version"].as_u64() != Some(VERSION) {
        return None;
    }
    let entries = value["entries"].as_array()?;
    let session = value["session"].as_str()?;
    let workspace = value["workspace"].as_str()?;
    if !plain(session) || workspace.is_empty() || workspace.len() > 4096
        || workspace.chars().any(char::is_control)
    {
        return None;
    }
    let mut record = Record {
        next: value["next"].as_u64()?,
        session: session.to_owned(),
        workspace: workspace.to_owned(),
        entries: Vec::with_capacity(entries.len()),
    };
    for item in entries {
        let Some(number) = item["id"].as_str().and_then(number) else {
            continue;
        };
        record.next = record.next.max(number.saturating_add(1));
        if let Some(entry) = SubagentEntry::parse(item) {
            record.entries.push(entry);
        }
    }
    Some(record)
}

fn prune(record: &mut Record) {
    while record.entries.len() > MAX_ENTRIES {
        let Some(index) = record
            .entries
            .iter()
            .position(|entry| entry.status != Status::Running)
        else {
            break;
        };
        record.entries.remove(index);
    }
}

fn number(id: &str) -> Option<u64> {
    let digits = id.strip_prefix("sub-")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

impl SubagentEntry {
    pub(super) fn json(&self) -> Value {
        json!({
            "id": self.id,
            "task_hash": self.task_hash,
            "agent": self.agent,
            "status": self.status.as_str(),
            "permission_cap": self.permission_cap.json(),
            "worktree_path": self.worktree_path,
            "branch": self.branch,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
            "timeout_secs": self.timeout_secs,
            "verify_passed": self.verify_passed,
            "verify_rounds": self.verify_rounds,
        })
    }

    fn parse(value: &Value) -> Option<Self> {
        const FIELDS: [&str; 12] = [
            "id",
            "task_hash",
            "agent",
            "status",
            "permission_cap",
            "worktree_path",
            "branch",
            "started_at",
            "finished_at",
            "timeout_secs",
            "verify_passed",
            "verify_rounds",
        ];
        let object = value.as_object()?;
        if object.len() != FIELDS.len() || !FIELDS.iter().all(|field| object.contains_key(*field)) {
            return None;
        }
        let cap = Change::parse(value["permission_cap"].clone()).ok()?;
        let permission_cap = Permissions::default().apply(&cap);
        if permission_cap.json() != value["permission_cap"] {
            return None;
        }
        let (worktree_path, branch) = match (&value["worktree_path"], &value["branch"]) {
            (Value::Null, Value::Null) => (None, None),
            (Value::String(path), Value::String(branch)) => {
                (Some(path.clone()), Some(branch.clone()))
            }
            _ => return None,
        };
        Some(Self {
            id: value["id"].as_str()?.to_owned(),
            task_hash: digest(value["task_hash"].as_str()?)?,
            agent: match &value["agent"] {
                Value::Null => None,
                Value::String(name) if crate::agents::valid_name(name) => Some(name.clone()),
                _ => return None,
            },
            status: Status::parse(value["status"].as_str()?)?,
            permission_cap,
            worktree_path,
            branch,
            started_at: value["started_at"].as_u64()?,
            finished_at: match &value["finished_at"] {
                Value::Null => None,
                at => Some(at.as_u64()?),
            },
            timeout_secs: value["timeout_secs"]
                .as_u64()
                .filter(|secs| (1..=MAX_TIMEOUT).contains(secs))?,
            verify_passed: match &value["verify_passed"] {
                Value::Null => None,
                Value::Bool(passed) => Some(*passed),
                _ => return None,
            },
            verify_rounds: u8::try_from(value["verify_rounds"].as_u64()?).ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{Level, Mode};
    use crate::sandbox::SandboxPolicy;
    use std::collections::BTreeSet;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    const HASH: &str = "0123456789abcdef";
    const CAP: Permissions = Permissions {
        autosafe: false,
        mode: Mode::Plan,
        sandbox: SandboxPolicy::ReadOnly,
        read: Level::Allow,
        write: Level::Deny,
        shell: Level::Deny,
        web: Level::Deny,
        mcp: Level::Deny,
    };

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lyon-subagent-record-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn keys(value: &Value) -> BTreeSet<&str> {
        value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn begin_finish_and_list_keep_every_field_and_number_runs_once() {
        let dir = Dir::new("round-trip");
        let file = dir.0.join("subagents/s.json");
        assert!(list(&dir.0, "s").unwrap().is_empty(), "no record yet");
        let first = begin_run(&dir.0, "s", "0123456789ABCDEF", Some("planner"), CAP, 900, None).unwrap();
        assert_eq!(first.id, "sub-1");
        let running = list(&dir.0, "s").unwrap();
        assert_eq!(
            running,
            vec![SubagentEntry {
                id: "sub-1".into(),
                task_hash: HASH.into(),
                agent: Some("planner".into()),
                status: Status::Running,
                permission_cap: CAP,
                worktree_path: None,
                branch: None,
                started_at: running[0].started_at,
                finished_at: None,
                timeout_secs: 900,
                verify_passed: None,
                verify_rounds: 0,
            }],
            "the digest is kept lower case, never the task"
        );
        assert!(running[0].started_at > 0);
        finish_run(
            &first,
            "verified",
            Some((Path::new("/store/worktrees/w-1"), "lyon/w-1")),
            Some(true),
            2,
        )
        .unwrap();
        let second = begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap();
        assert_eq!(second.id, "sub-2", "a finished number never comes back");
        finish_run(&second, "failed", None, None, 0).unwrap();
        assert!(finish_run(&second, "completed", None, None, 0).is_err());
        let done = list(&dir.0, "s").unwrap();
        assert_eq!(done[0].status, Status::Verified);
        assert_eq!(
            done[0].worktree_path.as_deref(),
            Some("/store/worktrees/w-1")
        );
        assert_eq!(done[0].branch.as_deref(), Some("lyon/w-1"));
        assert_eq!(
            (done[0].verify_passed, done[0].verify_rounds),
            (Some(true), 2)
        );
        assert!(
            done[0]
                .finished_at
                .is_some_and(|at| at >= done[0].started_at)
        );
        assert_eq!(done[1].status, Status::Failed);
        assert_eq!(
            (
                done[1].worktree_path.as_deref(),
                done[1].branch.as_deref(),
                done[1].agent.as_deref()
            ),
            (None, None, None),
            "a clean tree keeps no worktree"
        );
        assert_eq!(
            done[1].json(),
            json!({
                "id": "sub-2",
                "task_hash": HASH,
                "agent": null,
                "status": "failed",
                "permission_cap": CAP.json(),
                "worktree_path": null,
                "branch": null,
                "started_at": done[1].started_at,
                "finished_at": done[1].finished_at,
                "timeout_secs": 60,
                "verify_passed": null,
                "verify_rounds": 0,
            })
        );
        assert_eq!(
            read(&file),
            json!({"version": VERSION, "session": "s", "workspace": default_workspace(), "next": 3, "entries": [done[0].json(), done[1].json()]}),
            "a record another run left keeps its numbering"
        );
        std::fs::remove_file(&file).unwrap();
        assert!(finish_run(&second, "completed", None, None, 0).is_err());
    }

    #[test]
    fn recover_reports_a_dropped_run_once_after_saving_interrupted() {
        let dir = Dir::new("recover");
        let file = dir.0.join("subagents/s.json");
        let live = begin_run(&dir.0, "s", HASH, Some("planner"), CAP, 900, None).unwrap();
        let lost = begin_run(&dir.0, "s", HASH, None, CAP, 900, None).unwrap();
        drop(lost);
        let mut reported = Vec::new();
        let entries = recover(&dir.0, "s", |entry| {
            let on_disk = read(&file);
            assert_eq!(
                on_disk["entries"][1]["status"], "interrupted",
                "saved before reported"
            );
            assert_eq!(
                on_disk["entries"][0]["status"], "running",
                "a live run stays running"
            );
            reported.push(entry.clone());
        })
        .unwrap();
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].id, "sub-2");
        assert_eq!(reported[0].status, Status::Interrupted);
        assert_eq!(
            reported[0].finished_at, None,
            "when it was lost is not known"
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].status,
            Status::Running,
            "the live run was left alone"
        );
        assert_eq!(entries[1].status, Status::Interrupted);
        let again = recover(&dir.0, "s", |_| panic!("a recovered run is reported twice")).unwrap();
        assert_eq!(again, entries);
        assert_eq!(
            list(&dir.0, "s").unwrap(),
            entries,
            "nothing is rewritten twice"
        );
        finish_run(&live, "completed", None, None, 0).unwrap();
        assert_eq!(list(&dir.0, "s").unwrap()[0].status, Status::Completed);
        assert_eq!(
            recover(&dir.0, "s", |_| panic!("nothing was lost"))
                .unwrap()
                .len(),
            2
        );
        let third = begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap();
        assert_eq!(third.id, "sub-3");
        finish_run(&third, "completed", None, None, 0).unwrap();
        assert!(
            recover(&dir.0, "missing", |_| panic!("nothing was lost"))
                .unwrap()
                .is_empty()
        );
        assert!(
            !dir.0.join("subagents/missing.json").exists(),
            "nothing is written for a session without a record"
        );
        assert_eq!(
            dir.names(),
            [
                ".lyon-subagents-missing.lock",
                ".lyon-subagents-s.lock",
                "subagents"
            ],
            "every lost or finished run's lock file went with it; a session lock is all that stays"
        );
    }

    #[test]
    fn failed_recovery_save_does_not_report_interruption() {
        let dir = Dir::new("save-failure");
        drop(begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap());
        let file = dir.0.join("subagents/s.json");
        let mut data = read(&file);
        let entry = &mut data["entries"][0];
        entry["worktree_path"] = json!("/w");
        entry["branch"] = json!("b");
        let padding = MAX_BYTES as usize - data.to_string().len();
        data["entries"][0]["worktree_path"] = json!(format!("/w{}", "x".repeat(padding)));
        std::fs::write(&file, data.to_string()).unwrap();
        assert_eq!(list(&dir.0, "s").unwrap()[0].status, Status::Running);
        assert!(recover(&dir.0, "s", |_| panic!("unsaved interruption")).is_err());
        assert_eq!(read(&file), data);
        data["entries"][0]["worktree_path"] = json!("/w");
        std::fs::write(&file, data.to_string()).unwrap();
        let mut count = 0;
        for _ in 0..2 {
            recover(&dir.0, "s", |_| count += 1).unwrap();
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn concurrent_runs_never_share_an_id_or_lose_an_entry() {
        let dir = Dir::new("concurrent");
        let gate = Barrier::new(8);
        let mut runs: Vec<Run> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        begin_run(&dir.0, "s", HASH, Some("worker"), CAP, 30, None).unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        runs.sort_by(|a, b| a.id.cmp(&b.id));
        let ids: Vec<String> = runs.iter().map(|run| run.id.clone()).collect();
        let expected: Vec<String> = (1..=8).map(|n| format!("sub-{n}")).collect();
        assert_eq!(
            ids, expected,
            "every run has the next number, whatever the order"
        );
        assert_eq!(
            list(&dir.0, "s").unwrap().len(),
            8,
            "no entry was lost between writers"
        );
        recover(&dir.0, "s", |_| panic!("a live run is not lost")).unwrap();
        assert!(
            list(&dir.0, "s")
                .unwrap()
                .iter()
                .all(|entry| entry.status == Status::Running)
        );
        let outcomes = [
            "completed",
            "failed",
            "timed_out",
            "interrupted",
            "verified",
            "verification_failed",
            "completed",
            "failed",
        ];
        std::thread::scope(|scope| {
            for (run, status) in runs.iter().zip(outcomes) {
                scope.spawn(move || {
                    finish_run(run, status, None, Some(status == "verified"), 1).unwrap()
                });
            }
        });
        let entries = list(&dir.0, "s").unwrap();
        assert_eq!(entries.len(), 8);
        for (entry, status) in entries.iter().zip(outcomes) {
            assert_eq!(entry.status.as_str(), status);
            assert!(entry.finished_at.is_some());
            assert_eq!(entry.verify_passed, Some(status == "verified"));
        }
        assert_eq!(
            dir.names(),
            [".lyon-subagents-s.lock", "subagents"],
            "only the session lock stays beside the records"
        );
    }

    #[test]
    fn a_run_live_in_another_process_is_left_alone_until_that_process_is_gone() {
        const CHILD: &str = "LYON_SUBAGENT_RECORD_CHILD";
        const DIR: &str = "LYON_SUBAGENT_RECORD_DIR";
        if std::env::var_os(CHILD).is_some() {
            let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
            let _run = begin_run(&dir, "s", HASH, Some("child"), CAP, 60, None).unwrap();
            std::thread::sleep(Duration::from_secs(30));
            return;
        }
        let dir = Dir::new("child");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "engine::subagent_record::tests::a_run_live_in_another_process_is_left_alone_until_that_process_is_gone",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(DIR, &dir.0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !list(&dir.0, "s").is_ok_and(|entries| entries.len() == 1) {
            assert!(Instant::now() < deadline, "the child never began its run");
            assert!(
                child.try_wait().unwrap().is_none(),
                "the child exited early"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let entries = recover(&dir.0, "s", |_| {
            panic!("a run live in another process is not lost")
        })
        .unwrap();
        assert_eq!(entries[0].status, Status::Running);
        child.kill().unwrap();
        child.wait().unwrap();
        let mut reported = 0;
        let entries = recover(&dir.0, "s", |entry| {
            reported += 1;
            assert_eq!(entry.id, "sub-1");
        })
        .unwrap();
        assert_eq!(reported, 1);
        assert_eq!(entries[0].status, Status::Interrupted);
        assert_eq!(entries[0].agent.as_deref(), Some("child"));
    }

    #[test]
    fn only_a_plain_session_a_digest_and_valid_limits_name_a_record() {
        let dir = Dir::new("traversal");
        for name in [
            "",
            "../x",
            "a/b",
            "a.b",
            "a b",
            "a\\b",
            "s.json",
            &"a".repeat(MAX_NAME + 1),
        ] {
            assert!(
                begin_run(&dir.0, name, HASH, None, CAP, 60, None).is_err(),
                "{name:?}"
            );
            assert!(list(&dir.0, name).is_err(), "{name:?}");
            assert!(
                recover(&dir.0, name, |_| panic!("nothing to report")).is_err(),
                "{name:?}"
            );
        }
        assert!(
            dir.names().is_empty(),
            "a refused name leaves nothing behind"
        );
        for hash in [
            "",
            "0123456789abcde",
            "0123456789abcdef0",
            "0123456789abcde.",
            "0123456789abcdeg",
            "１２３４５６７８９abcdef",
        ] {
            assert!(
                begin_run(&dir.0, "s", hash, None, CAP, 60, None).is_err(),
                "{hash:?}"
            );
        }
        for agent in [
            "",
            "has space",
            "has/slash",
            "-dash",
            "1starts-with-digit",
            "中文",
            &"x".repeat(65),
        ] {
            assert!(
                begin_run(&dir.0, "s", HASH, Some(agent), CAP, 60, None).is_err(),
                "{agent:?}"
            );
        }
        for timeout in [0, MAX_TIMEOUT + 1, u64::MAX] {
            assert!(
                begin_run(&dir.0, "s", HASH, None, CAP, timeout, None).is_err(),
                "{timeout}"
            );
        }
        assert!(
            dir.names().is_empty(),
            "a refused call is checked before any lock file is made"
        );
        let run = begin_run(
            &dir.0,
            "s_1-2",
            "0123456789ABCDEF",
            Some("a-b_C9"),
            CAP,
            MAX_TIMEOUT,
                None,
            )
        .unwrap();
        for status in ["running", "exited", "", "COMPLETED"] {
            assert!(
                finish_run(&run, status, None, None, 0).is_err(),
                "{status:?} is not a final status"
            );
        }
        finish_run(&run, "timed_out", None, Some(false), 1).unwrap();
        let entries = list(&dir.0, "s_1-2").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (
                entries[0].task_hash.as_str(),
                entries[0].agent.as_deref(),
                entries[0].timeout_secs
            ),
            (HASH, Some("a-b_C9"), MAX_TIMEOUT),
            "the bounds are inclusive and the digest is kept lower case"
        );
        assert_eq!(
            (entries[0].status, entries[0].verify_passed),
            (Status::TimedOut, Some(false))
        );
        assert_eq!(
            path(Path::new("/store"), "0123abcd-_").unwrap(),
            PathBuf::from("/store/subagents/0123abcd-_.json")
        );
    }

    #[test]
    fn the_record_holds_the_metadata_alone_and_refuses_anything_else() {
        let dir = Dir::new("redaction");
        let file = dir.0.join("subagents/s.json");
        let run = begin_run(&dir.0, "s", HASH, Some("planner"), CAP, 900, None).unwrap();
        finish_run(&run, "completed", Some((Path::new("/w/t"), "b")), None, 0).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(keys(&value), BTreeSet::from(["version", "session", "workspace", "next", "entries"]));
        let entry = &value["entries"][0];
        assert_eq!(
            keys(entry),
            BTreeSet::from([
                "id",
                "task_hash",
                "agent",
                "status",
                "permission_cap",
                "worktree_path",
                "branch",
                "started_at",
                "finished_at",
                "timeout_secs",
                "verify_passed",
                "verify_rounds",
            ])
        );
        assert_eq!(
            entry["permission_cap"],
            CAP.json(),
            "the cap is kept structured"
        );
        for word in ["prompt", "output", "key", "pid", "command"] {
            assert!(
                !text.contains(word),
                "{word} has a place in the record: {text}"
            );
        }
        let mut edited = value.clone();
        edited["entries"][0]["prompt"] = json!("do this and that");
        std::fs::write(&file, edited.to_string()).unwrap();
        assert!(list(&dir.0, "s").unwrap().is_empty());
        assert_eq!(
            begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap().id,
            "sub-2",
            "the number of a dropped entry never comes back"
        );
    }

    #[test]
    fn parse_skips_malformed_entries_but_keeps_their_numbers() {
        let full = json!({
            "id": "sub-1",
            "task_hash": HASH,
            "agent": null,
            "status": "completed",
            "permission_cap": CAP.json(),
            "worktree_path": null,
            "branch": null,
            "started_at": 1,
            "finished_at": 2,
            "timeout_secs": 900,
            "verify_passed": null,
            "verify_rounds": 0,
        });
        let with = |id: &str, field: &str, value: Value| {
            let mut entry = full.clone();
            entry["id"] = json!(id);
            entry[field] = value;
            entry
        };
        let value = json!({"version": 1, "session": "s", "workspace": "/ws", "next": 2, "entries": [
            full.clone(),
            {"id": "sub-9", "status": "running"},
            with("sub-3", "status", json!("exited")),
            with("sub-4", "permission_cap", json!({})),
            with("sub-4", "permission_cap", json!({"mode": "plan"})),
            with("sub-4", "agent", json!("has space")),
            with("sub-4", "timeout_secs", json!(0)),
            with("sub-4", "verify_rounds", json!(256)),
            with("sub-4", "finished_at", json!("2")),
            with("sub-4", "worktree_path", json!("/w")),
            with("sub-4", "task_hash", json!("0123456789abcde")),
            with("sub-4", "exit_code", json!(0)),
            {"id": "odd", "status": "completed"},
            {"id": "task-1", "status": "completed"},
        ]});
        let record = parse(&value).unwrap();
        assert_eq!(record.next, 10, "every number named is past");
        assert_eq!(record.entries.len(), 1);
        assert_eq!(record.entries[0].id, "sub-1");
        assert_eq!(record.entries[0].permission_cap, CAP);
        assert_eq!(record.entries[0].finished_at, Some(2));
        assert!(parse(&json!({"version": 2, "entries": []})).is_none());
        assert!(parse(&json!({"version": 1, "entries": {}})).is_none());
        assert!(parse(&json!({"version": 1, "next": 1})).is_none());
        assert!(parse(&json!([])).is_none());
        let mut retained = record.entries[0].clone();
        retained.status = Status::VerificationFailed;
        retained.agent = Some("reviewer".into());
        retained.worktree_path = Some("/w/t".into());
        retained.branch = Some("lyon/w-t".into());
        retained.finished_at = None;
        retained.verify_passed = Some(false);
        retained.verify_rounds = 3;
        for entry in [record.entries[0].clone(), retained] {
            let back =
                parse(&json!({"version": VERSION, "session": "s", "workspace": "/ws", "next": 1, "entries": [entry.json()]})).unwrap();
            assert_eq!(back.entries, vec![entry]);
            assert_eq!(back.next, 2);
        }
    }

    #[test]
    fn a_session_keeps_the_newest_runs_and_never_drops_a_live_one() {
        let dir = Dir::new("prune");
        let finish = |run: &Run| finish_run(run, "completed", None, None, 0).unwrap();
        for _ in 0..MAX_ENTRIES + 10 {
            finish(&begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap());
        }
        let entries = list(&dir.0, "s").unwrap();
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries[0].id, "sub-11");
        assert_eq!(
            entries.last().unwrap().id,
            format!("sub-{}", MAX_ENTRIES + 10)
        );
        let live = begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap();
        assert_eq!(live.id, "sub-75");
        for _ in 0..10 {
            finish(&begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap());
        }
        let entries = list(&dir.0, "s").unwrap();
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries[0].id, "sub-22");
        assert_eq!(entries.last().unwrap().id, "sub-85");
        assert!(
            entries
                .iter()
                .any(|entry| entry.id == "sub-75" && entry.status == Status::Running)
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_record_and_its_locks_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new("modes");
        let run = begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.0.join("subagents")), 0o700);
        assert_eq!(mode(&dir.0.join("subagents/s.json")), 0o600);
        assert_eq!(mode(&dir.0.join(".lyon-subagents-s.lock")), 0o600);
        assert_eq!(mode(&dir.0.join(".lyon-subagent-s-sub-1.lock")), 0o600);
        finish_run(&run, "completed", None, None, 0).unwrap();
        assert_eq!(
            mode(&dir.0.join("subagents/s.json")),
            0o600,
            "a replacement keeps the mode"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_record_targets_are_neither_read_nor_replaced() {
        let dir = Dir::new("unsafe-targets");
        let file = path(&dir.0, "s").unwrap();
        let other = dir.0.join("other");
        drop(begin_run(&dir.0, "s", HASH, None, CAP, 60, None).unwrap());
        std::fs::rename(&file, &other).unwrap();
        let refused = || {
            assert!(list(&dir.0, "s").is_err());
            assert!(save(&file, &Record { next: 0, session: "s".into(), workspace: default_workspace(), entries: Vec::new() }).is_err());
        };
        std::fs::hard_link(&other, &file).unwrap();
        refused();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&other, &file).unwrap();
        refused();
        assert!(file.is_symlink());
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        refused();
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_record_permissions_are_refused_without_chmod() {
        let dir = Dir::new("unsafe-modes");
        let folder = dir.0.join("subagents");
        let file = folder.join("s.json");
        let begin = || begin_run(&dir.0, "s", HASH, None, CAP, 60, None);
        let refused = || {
            assert!(begin().is_err());
            assert!(list(&dir.0, "s").is_err());
            assert!(recover(&dir.0, "s", |_| panic!("unexpected recovery")).is_err());
        };
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        refused();
        assert_eq!(folder.metadata().unwrap().mode() & 0o7777, 0o755);
        assert!(!file.exists());
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        drop(begin().unwrap());
        let before = std::fs::read(&file).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        refused();
        assert_eq!(file.metadata().unwrap().mode() & 0o7777, 0o644);
        assert_eq!(std::fs::read(&file).unwrap(), before);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        refused();
        assert_eq!(folder.metadata().unwrap().mode() & 0o7777, 0o755);
    }

    #[test]
    fn transplanted_records_keep_their_session_and_workspace_binding() {
        let dir = Dir::new("isolation");
        let run = begin_run_in(&dir.0, "s1", "/workspace/a", HASH, None, CAP, 60, None).unwrap();
        finish_run(&run, "completed", None, None, 0).unwrap();
        let file = dir.0.join("subagents/s1.json");
        let value = read(&file);
        assert_eq!(value["session"], "s1");
        assert_eq!(value["workspace"], "/workspace/a");
        drop(begin_run_in(&dir.0, "s2", "/workspace/a", HASH, None, CAP, 60, None).unwrap());
        std::fs::copy(&file, dir.0.join("subagents/s2.json")).unwrap();
        assert!(list_in(&dir.0, "s2", "/workspace/a").is_err(), "session transplant rejected");
        assert!(list_in(&dir.0, "s1", "/workspace/b").is_err(), "workspace transplant rejected");
        assert_eq!(list_in(&dir.0, "s1", "/workspace/a").unwrap().len(), 1);
        let mut forged = value;
        forged["workspace"] = json!("/workspace/b");
        std::fs::write(&file, serde_json::to_vec(&forged).unwrap()).unwrap();
        assert!(list_in(&dir.0, "s1", "/workspace/a").is_err());
        assert_eq!(list_in(&dir.0, "s1", "/workspace/b").unwrap().len(), 1, "the file itself binds the record; only mismatched requests are refused");
    }
}
