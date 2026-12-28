//! The record file that outlives a run: `<store directory>/background/<session>.json`.
//!
//! One file per session, named by the session id alone, so no two sessions and no two
//! stores share one. It keeps the session's next task number and one entry per task
//! still known — id, status, exit code, start and finish time — and nothing else. The
//! command, the output, the environment and every PID stay out of it: a command line
//! can carry a token, and a remembered PID may belong to another program by the time
//! it is read.

use super::Status;
use serde_json::{Value, json};
use std::{io::Read, path::{Path, PathBuf}};

/// The only layout this build may replace.
const VERSION: u64 = 1;
/// Session ids are 32 hex characters; a longer name is not one of ours.
const MAX_NAME: usize = 128;
/// The records of 48 tasks are a few KiB; a larger file is not ours.
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Default)]
pub(super) struct Record {
    /// The next task number of the session; never one an entry already names.
    pub next: u64,
    pub tasks: Vec<Entry>,
}

#[derive(Clone)]
pub(super) struct Entry {
    pub id: String,
    pub audit_pending: bool,
    pub status: Status,
    pub code: Option<i32>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
}

/// Where the record of `session` lives below `dir`; `None` when the name is not a plain
/// session id (empty, too long, or with a separator, a dot or any other mark), in which
/// case the session keeps its tasks in memory only.
pub(super) fn path(dir: &Path, session: &str) -> Option<PathBuf> {
    plain(session).then(|| dir.join(format!("{session}.json")))
}

fn plain(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= MAX_NAME
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(super) struct Owner(std::fs::File);

impl Drop for Owner {
    fn drop(&mut self) {
        // A concurrent fork can still hold a duplicate until exec.
        let _ = self.0.unlock();
    }
}

// Lock a stable sibling, not the record inode replaced by atomic_config.
pub(super) fn claim(dir: &Path, session: &str) -> crate::Result<Owner> {
    let root = crate::platform::open_absolute_dir(dir.parent().ok_or("missing task store")?)?;
    let name = format!(".lyon-background-{session}.lock");
    let file = match root.open_file(&name)? {
        Some((file, _)) => file,
        None => match root.create_exclusive(&name) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                root.open_file(&name)?.ok_or(error)?.0
            }
            Err(error) => return Err(error.into()),
        },
    };
    match file.try_lock() {
        Ok(()) => Ok(Owner(file)),
        Err(std::fs::TryLockError::WouldBlock) => Err("Background tasks are owned by another Lyon host. Resume there; do not restart the command.".into()),
        Err(error) => Err(error.into()),
    }
}

/// Persist interruptions before reporting them so a failed save cannot replay audits.
pub(super) fn load(dir: &Path, session: &str, mut recovered: impl FnMut(&Entry, bool) -> bool) -> crate::Result<Record> {
    let path = path(dir, session).ok_or("invalid task session")?;
    let Some(file) = crate::platform::open_config(&path)? else { return Ok(Record::default()) };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("background task record too large; refusing to reset task IDs".into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    let mut record = parse(&value).ok_or("unsupported task record; refusing to reset task IDs")?;
    let mut changed = false;
    let mut owed = Vec::new();
    for (index, entry) in record.tasks.iter_mut().enumerate() {
        if entry.status == Status::Running {
            entry.status = Status::Interrupted;
            entry.code = None;
            entry.finished_at = None;
            entry.audit_pending = true;
            changed = true;
            owed.push((index, true));
        } else if entry.audit_pending {
            owed.push((index, false));
        }
    }
    if changed { save(dir, session, &record)?; }
    let mut paid = false;
    for (index, newly_lost) in owed {
        let entry = &mut record.tasks[index];
        if recovered(entry, newly_lost) {
            entry.audit_pending = false;
            paid = true;
        }
    }
    if paid { save(dir, session, &record)?; }
    Ok(record)
}

/// Replaces the record of `session` in one rename, private to the user.
pub(super) fn save(dir: &Path, session: &str, record: &Record) -> crate::Result<()> {
    let path = path(dir, session).ok_or("background tasks: not a session id")?;
    let value = json!({
        "version": VERSION,
        "next": record.next,
        "tasks": record.tasks.iter().map(Entry::json).collect::<Vec<_>>(),
    });
    let bytes = value.to_string();
    if bytes.len() as u64 > MAX_BYTES { return Err("background record full".into()); }
    crate::platform::atomic_config(&path, bytes.as_bytes())
}

/// `None` unless the file is this version's layout; an entry that is malformed is
/// dropped while its number still counts, so no id comes back for a different task.
fn parse(value: &Value) -> Option<Record> {
    if value["version"].as_u64() != Some(VERSION) {
        return None;
    }
    let tasks = value["tasks"].as_array()?;
    let mut record = Record {
        next: value["next"].as_u64()?,
        tasks: Vec::with_capacity(tasks.len()),
    };
    for item in tasks {
        let Some(number) = item["id"].as_str().and_then(number) else {
            continue;
        };
        record.next = record.next.max(number.saturating_add(1));
        if let Some(entry) = Entry::parse(item) {
            record.tasks.push(entry);
        }
    }
    Some(record)
}

/// The number in `task-<n>`, for an id exactly in that form.
fn number(id: &str) -> Option<u64> {
    let digits = id.strip_prefix("task-")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

impl Entry {
    pub(super) fn json(&self) -> Value {
        let mut data = json!({
            "id": self.id,
            "status": self.status.as_str(),
            "exit_code": self.code,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
        });
        if self.audit_pending { data["audit_pending"] = json!(true); }
        data
    }

    /// `None` unless every field is there and of its kind.
    fn parse(value: &Value) -> Option<Self> {
        Some(Self {
            audit_pending: value["audit_pending"] == true,
            id: value["id"].as_str()?.to_owned(),
            status: Status::parse(value["status"].as_str()?)?,
            code: match &value["exit_code"] {
                Value::Null => None,
                code => Some(i32::try_from(code.as_i64()?).ok()?),
            },
            started_at: value["started_at"].as_u64()?,
            finished_at: match &value["finished_at"] {
                Value::Null => None,
                at => Some(at.as_u64()?),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_first_claim_has_one_owner() {
        let root = std::env::temp_dir().join(format!("lyon-claim-{}-{}", std::process::id(), crate::log::now_ms()));
        std::fs::create_dir(&root).unwrap();
        let dir = root.canonicalize().unwrap().join("background");
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let attempt = || {
                gate.wait();
                claim(&dir, "same")
            };
            let other = scope.spawn(attempt);
            let first = attempt();
            let second = other.join().unwrap();
            assert_ne!(first.is_ok(), second.is_ok());
            let error = first.err().or_else(|| second.err()).unwrap();
            assert!(error.to_string().contains("another Lyon host"), "{error}");
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn load_reports_each_lost_task_once_after_the_file_says_interrupted() {
        let root = std::env::temp_dir().join(format!("lyon-recover-{}-{}", std::process::id(), crate::log::now_ms()));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let dir = root.join("background");
        save(&dir, "s", &Record {
            next: 4,
            tasks: vec![
                Entry { audit_pending: false, id: "task-1".into(), status: Status::Exited, code: Some(0), started_at: 1, finished_at: Some(2) },
                Entry { audit_pending: false, id: "task-2".into(), status: Status::Running, code: None, started_at: 3, finished_at: None },
                Entry { audit_pending: false, id: "task-3".into(), status: Status::Killed, code: None, started_at: 4, finished_at: Some(5) },
                // A running entry that somehow kept a code or a finish time claims neither.
                Entry { audit_pending: false, id: "task-4".into(), status: Status::Running, code: Some(9), started_at: 6, finished_at: Some(7) },
            ],
        }).unwrap();
        let mut reported = Vec::new();
        let record = load(&dir, "s", |entry, lost| {
            assert!(lost && entry.audit_pending);
            let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("s.json")).unwrap()).unwrap();
            assert_eq!(on_disk["tasks"][1]["status"], "interrupted", "reported before the rewrite");
            assert_eq!(on_disk["tasks"][3]["status"], "interrupted", "reported before the rewrite");
            reported.push(entry.clone());
            true
        }).unwrap();
        let ids: Vec<_> = reported.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["task-2", "task-4"]);
        for entry in &reported {
            assert_eq!(entry.status, Status::Interrupted);
            assert_eq!(entry.code, None);
            assert_eq!(entry.finished_at, None);
        }
        assert_eq!(reported[1].started_at, 6);
        assert_eq!(record.tasks.len(), 4);
        assert_eq!(record.tasks[0].status, Status::Exited);
        assert_eq!(record.tasks[0].code, Some(0));
        let after = load(&dir, "s", |_, _| panic!("a recovered task is reported twice")).unwrap();
        let statuses: Vec<_> = after.tasks.iter().map(|e| e.status).collect();
        assert_eq!(statuses, [Status::Exited, Status::Interrupted, Status::Killed, Status::Interrupted]);
        // Numbers still move past every id named.
        assert_eq!(after.next, 5);
        let text = std::fs::read_to_string(dir.join("s.json")).unwrap();
        assert!(text.contains("\"status\":\"interrupted\""), "{text}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A record with nothing running is left as it is: no report, no rewrite.
    #[test]
    fn load_rewrites_nothing_when_nothing_was_lost() {
        let root = std::env::temp_dir().join(format!("lyon-settled-{}-{}", std::process::id(), crate::log::now_ms()));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let dir = root.join("background");
        save(&dir, "s", &Record {
            next: 2,
            tasks: vec![Entry { audit_pending: false, id: "task-1".into(), status: Status::Interrupted, code: None, started_at: 1, finished_at: None }],
        }).unwrap();
        let before = std::fs::read(dir.join("s.json")).unwrap();
        let record = load(&dir, "s", |_, _| panic!("nothing was lost")).unwrap();
        assert_eq!(record.tasks[0].status, Status::Interrupted);
        assert_eq!(std::fs::read(dir.join("s.json")).unwrap(), before);
        assert_eq!(load(&dir, "missing", |_, _| panic!("nothing was lost")).unwrap().tasks.len(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_plain_session_ids_name_a_file() {
        let dir = Path::new("/store");
        assert_eq!(
            path(dir, "0123abcd-_"),
            Some(PathBuf::from("/store/0123abcd-_.json"))
        );
        for name in ["", "../x", "a/b", "a.b", "a b", &"a".repeat(MAX_NAME + 1)] {
            assert_eq!(path(dir, name), None, "{name:?}");
        }
    }

    #[test]
    fn numbers_come_only_from_well_formed_ids() {
        assert_eq!(number("task-7"), Some(7));
        for id in ["task-", "task-07x", "tasks-1", "task-+1", "task- 1", "x-1"] {
            assert_eq!(number(id), None, "{id:?}");
        }
    }

    #[test]
    fn parse_skips_malformed_entries_but_keeps_their_numbers() {
        let value = json!({"version":1,"next":2,"tasks":[
            {"id":"task-1","status":"exited","exit_code":0,"started_at":1,"finished_at":2},
            {"id":"task-9","status":"exited"},
            {"id":"task-3","status":"exited","exit_code":99999999999_i64,"started_at":1},
            {"id":"task-4","status":"running","exit_code":null,"started_at":1,"finished_at":9},
            {"id":"task-5","status":"running","exit_code":null,"started_at":1,"finished_at":null},
            {"id":"odd","status":"exited"}
        ]});
        let record = parse(&value).unwrap();
        assert_eq!(record.next, 10);
        let ids: Vec<_> = record.tasks.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["task-1", "task-4", "task-5"]);
        assert_eq!(record.tasks[0].code, Some(0));
        assert_eq!(record.tasks[0].finished_at, Some(2));
        assert_eq!(record.tasks[1].status, Status::Running);
        assert!(parse(&json!({"version":2,"tasks":[]})).is_none());
        assert!(parse(&json!({"version":1,"tasks":[]})).is_none());
        assert!(parse(&json!({"version":1,"tasks":{}})).is_none());
        assert!(parse(&json!([])).is_none());
    }

    #[test]
    fn json_round_trips_through_parse() {
        let record = Record {
            next: 3,
            tasks: vec![Entry {
                id: "task-2".into(),
                status: Status::Killed,
                code: None,
                audit_pending: false,
                started_at: 10,
                finished_at: Some(20),
            }],
        };
        let back = parse(&json!({
            "version": VERSION, "next": record.next,
            "tasks": record.tasks.iter().map(Entry::json).collect::<Vec<_>>(),
        }))
        .unwrap();
        assert_eq!(back.next, 3);
        assert_eq!(back.tasks.len(), 1);
        assert_eq!(back.tasks[0].id, "task-2");
        assert_eq!(back.tasks[0].status, Status::Killed);
        assert_eq!(back.tasks[0].code, None);
        assert_eq!(back.tasks[0].started_at, 10);
        assert_eq!(back.tasks[0].finished_at, Some(20));
        assert_eq!(
            record.tasks[0].json(),
            json!({"id":"task-2","status":"killed","exit_code":null,"started_at":10,"finished_at":20})
        );
    }
}
