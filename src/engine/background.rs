use crate::{Result, tools::Tools};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::io::{AsyncRead, AsyncReadExt};

const OUTPUT: usize = 32 * 1024;
const MAX_RUNNING: usize = 16;
const MAX_FINISHED: usize = 32;

#[derive(Default)]
pub(super) struct Tasks {
    sessions: Mutex<HashMap<String, Vec<Task>>>,
    next: AtomicU64,
}

struct Task {
    id: String,
    state: Arc<Mutex<State>>,
}

struct State {
    tree: Option<Tree>,
    status: &'static str,
    code: Option<i32>,
    output: VecDeque<u8>,
    truncated: bool,
}

impl Drop for Task {
    fn drop(&mut self) {
        // The monitor also owns the state. Don't wait for it to run before killing.
        self.state.lock().unwrap().tree.take();
    }
}

impl Tasks {
    pub(super) fn clear(&self, session: &str) {
        self.sessions.lock().unwrap().remove(session);
    }

    pub(super) async fn call(
        &self,
        session: &str,
        tools: &Tools,
        name: &str,
        args: &str,
    ) -> Result<String> {
        let args: serde_json::Map<String, Value> = serde_json::from_str(args)?;
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        };
        let mut sessions = self.sessions.lock().unwrap();
        if name == "background_run" && args.len() == 1 {
            let command = text("command").ok_or("missing command")?;
            let tasks = sessions.entry(session.into()).or_default();
            prune_finished(tasks);
            if tasks
                .iter()
                .rev()
                .filter(|task| task.is_running())
                .nth(MAX_RUNNING - 1)
                .is_some()
            {
                return Err(
                    crate::t!("后台任务已达上限（{}），请先停止部分任务。", MAX_RUNNING).into(),
                );
            }
            let id = format!("task-{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
            let task = Task::start(id.clone(), tools, command)?;
            tasks.push(task);
            return Ok(json!({"task_id":id,"status":"running"}).to_string());
        }
        if name != "manage_task"
            || args
                .keys()
                .any(|key| !matches!(key.as_str(), "action" | "task_id"))
        {
            return Err("invalid background tool arguments".into());
        }
        match text("action") {
            Some("list") => {
                let items: Vec<_> = match sessions.get_mut(session) {
                    Some(tasks) => {
                        prune_finished(tasks);
                        tasks
                            .iter()
                            .map(|task| task.snapshot(false, false))
                            .collect()
                    }
                    None => Vec::new(),
                };
                Ok(json!({"tasks":items}).to_string())
            }
            Some(action @ ("status" | "kill")) => {
                let id = text("task_id").ok_or("missing task_id")?;
                let tasks = sessions.get_mut(session).ok_or("unknown task_id")?;
                let out = tasks
                    .iter()
                    .find(|t| t.id == id)
                    .ok_or("unknown task_id")?
                    .snapshot(true, action == "kill")
                    .to_string();
                if action == "kill" {
                    prune_finished(tasks);
                }
                Ok(out)
            }
            _ => Err("action must be list, status or kill".into()),
        }
    }
}

fn prune_finished(tasks: &mut Vec<Task>) {
    let finished = tasks.iter().filter(|task| !task.is_running()).count();
    let mut excess = finished.saturating_sub(MAX_FINISHED);
    if excess == 0 {
        return;
    }
    tasks.retain(|task| {
        if !task.is_running() && excess > 0 {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

impl Task {
    fn is_running(&self) -> bool {
        self.state.lock().unwrap().tree.is_some()
    }

    fn snapshot(&self, output: bool, kill: bool) -> Value {
        let mut state = self.state.lock().unwrap();
        if kill && state.tree.take().is_some() {
            state.status = "killed";
        }
        let mut value = json!({"task_id":self.id,"status":state.status,"exit_code":state.code});
        if output {
            value["output"] = json!(String::from_utf8_lossy(state.output.make_contiguous()));
            value["truncated"] = json!(state.truncated);
        }
        value
    }

    fn start(id: String, tools: &Tools, command: &str) -> Result<Self> {
        let mut shell = tools.shell_command(command)?;
        shell
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        crate::platform::own_group(&mut shell);
        #[cfg(windows)]
        {
            // CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP: no descendants before assignment.
            shell.creation_flags(0x4 | 0x200);
        }
        let mut child = shell.spawn()?;
        #[cfg(unix)]
        let tree = Tree::of(&child).ok_or("missing child PID")?;
        #[cfg(windows)]
        let tree = Tree::attach(&child)?;
        let stdout = child.stdout.take().ok_or("missing stdout")?;
        let stderr = child.stderr.take().ok_or("missing stderr")?;
        let state = Arc::new(Mutex::new(State {
            tree: Some(tree),
            status: "running",
            code: None,
            output: VecDeque::new(),
            truncated: false,
        }));
        let task = Self {
            id,
            state: state.clone(),
        };
        tokio::spawn(async move {
            let (exit, _, _) = tokio::join!(
                async {
                    let exit = child.wait().await;
                    // Descendants may still hold both pipes open when the shell exits.
                    state.lock().unwrap().tree.take();
                    exit
                },
                drain(stdout, &state),
                drain(stderr, &state)
            );
            let mut state = state.lock().unwrap();
            state.code = exit.as_ref().ok().and_then(|status| status.code());
            if state.status == "running" {
                state.status = if exit.is_ok() { "exited" } else { "failed" };
            }
        });
        Ok(task)
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin, state: &Mutex<State>) {
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = pipe.read(&mut buf).await {
        let mut state = state.lock().unwrap();
        let discard = (state.output.len() + n).saturating_sub(OUTPUT);
        state.truncated |= discard > 0;
        state.output.drain(..discard);
        state.output.extend(&buf[..n]);
    }
}

#[cfg(unix)]
use crate::platform::Group as Tree;
#[cfg(windows)]
use windows::Tree;

// Unlike short foreground commands, background shells must fail closed if the
// system refuses job assignment. Only resume the suspended shell after success.
#[cfg(windows)]
mod windows {
    use std::{
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        ptr,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const std::ffi::c_void, name: *const u16) -> RawHandle;
        fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
        fn TerminateJobObject(job: RawHandle, code: u32) -> i32;
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtResumeProcess(process: RawHandle) -> i32;
    }

    pub(super) struct Tree(OwnedHandle);

    impl Tree {
        pub(super) fn attach(child: &tokio::process::Child) -> crate::Result<Self> {
            let process = child.raw_handle().ok_or("missing child handle")?;
            // SAFETY: unnamed job with default security; take ownership exactly once.
            let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if job.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let tree = Self(unsafe { OwnedHandle::from_raw_handle(job) });
            // SAFETY: tree and child own both handles for the duration of these calls.
            if unsafe { AssignProcessToJobObject(job, process) } == 0 {
                return Err(io::Error::last_os_error().into());
            }
            if unsafe { NtResumeProcess(process) } < 0 {
                return Err("could not resume background shell".into());
            }
            Ok(tree)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            // SAFETY: the job is still open until its owning handle drops.
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Duration, sleep, timeout};

    fn tools() -> Tools {
        Tools::new(std::path::Path::new("."), false, true).unwrap()
    }

    async fn run(tasks: &Tasks, command: &str) -> Value {
        run_with(tasks, &tools(), command).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn running_limit_is_per_session_and_kill_releases_capacity() {
        let tasks = Tasks::default();
        let mut last = Value::Null;
        for _ in 0..MAX_RUNNING {
            last = run(&tasks, "exec sleep 30").await;
        }
        let args = r#"{"command":"true"}"#;
        assert!(
            tasks
                .call("a", &tools(), "background_run", args)
                .await
                .unwrap_err()
                .to_string()
                .contains("16")
        );
        tasks
            .call("b", &tools(), "background_run", args)
            .await
            .unwrap();
        manage(&tasks, "a", "kill", &last).await.unwrap();
        run(&tasks, "true").await;
    }

    async fn run_with(tasks: &Tasks, tools: &Tools, command: &str) -> Value {
        let result = tasks
            .call(
                "a",
                tools,
                "background_run",
                &json!({"command":command}).to_string(),
            )
            .await
            .unwrap();
        serde_json::from_str::<Value>(&result).unwrap()["task_id"].clone()
    }

    async fn manage(tasks: &Tasks, session: &str, action: &str, id: &Value) -> Result<Value> {
        let args = json!({"action":action,"task_id":id});
        Ok(serde_json::from_str(
            &tasks
                .call(session, &tools(), "manage_task", &args.to_string())
                .await?,
        )?)
    }

    async fn until(tasks: &Tasks, id: &Value, ready: impl Fn(&Value) -> bool) -> Value {
        timeout(Duration::from_secs(5), async {
            loop {
                let result = manage(tasks, "a", "status", id).await.unwrap();
                if ready(&result) {
                    return result;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn background_respects_read_only_sandbox() {
        use crate::sandbox::SandboxPolicy::ReadOnly;
        if !crate::sandbox::SandboxPolicy::landlock_available() {
            return;
        }
        let tasks = Tasks::default();
        let name = format!(
            ".lyon-background-{}-{}",
            std::process::id(),
            crate::platform::serial()
        );
        let tools = tools().with_sandbox(ReadOnly);
        let id = run_with(&tasks, &tools, &format!("mkdir {name} && rmdir {name}")).await;
        let result = until(&tasks, &id, |v| v["status"] == "exited").await;
        assert_ne!(result["exit_code"], 0);
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("Permission denied")
        );
    }

    #[tokio::test]
    async fn exit_drains_both_streams_and_clear_removes_history() {
        let tasks = Tasks::default();
        #[cfg(unix)]
        let command = "echo hello; echo error >&2; exit 7";
        #[cfg(windows)]
        let command = "echo hello & echo error >&2 & exit /b 7";
        let id = run(&tasks, command).await;
        let result = until(&tasks, &id, |v| v["status"] == "exited").await;
        assert_eq!(result["exit_code"], 7);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("hello") && output.contains("error"));
        assert_eq!(
            manage(&tasks, "a", "list", &id).await.unwrap()["tasks"][0]["task_id"],
            id
        );
        tasks.clear("a");
        assert!(manage(&tasks, "a", "status", &id).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ring_keeps_tail_and_shell_exit_closes_inherited_pipes() {
        let tasks = Tasks::default();
        let id = run(&tasks, "printf '%040000dEND' 1; sleep 30 &").await;
        let result = until(&tasks, &id, |v| v["status"] == "exited").await;
        let output = result["output"].as_str().unwrap();
        assert_eq!(output.len(), OUTPUT);
        assert!(output.ends_with("END"));
        assert_eq!(result["truncated"], true);
    }

    #[tokio::test]
    async fn kill_clear_and_drop_stop_tree_and_are_session_scoped() {
        for method in ["kill", "clear", "drop"] {
            let tasks = Tasks::default();
            #[cfg(unix)]
            let command = "sleep 30 & echo ready; wait";
            #[cfg(windows)]
            let command = "echo ready & ping -n 30 127.0.0.1";
            let id = run(&tasks, command).await;
            until(&tasks, &id, |v| {
                v["output"].as_str().unwrap().contains("ready")
            })
            .await;
            assert!(manage(&tasks, "b", "kill", &id).await.is_err());
            assert_eq!(
                manage(&tasks, "b", "list", &id).await.unwrap()["tasks"],
                json!([])
            );
            let state = Arc::downgrade(&tasks.sessions.lock().unwrap()["a"][0].state);
            match method {
                "kill" => {
                    assert_eq!(
                        manage(&tasks, "a", "kill", &id).await.unwrap()["status"],
                        "killed"
                    );
                    assert!(
                        tasks.sessions.lock().unwrap()["a"][0]
                            .state
                            .lock()
                            .unwrap()
                            .tree
                            .is_none()
                    );
                }
                "clear" => tasks.clear("a"),
                _ => drop(tasks),
            }
            // The monitor cannot finish while any descendant holds a pipe open.
            timeout(Duration::from_secs(3), async {
                while state.strong_count() > usize::from(method == "kill") {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn finished_task_history_is_capped_while_keeping_running_tasks() {
        let tasks = Tasks::default();
        let long = run(&tasks, "sleep 30").await;

        let total_short = MAX_FINISHED + 6;
        let mut short_ids = Vec::with_capacity(total_short);
        for i in 0..total_short {
            let id = run(&tasks, &format!("echo {i}")).await;
            until(&tasks, &id, |status| status["status"] != "running").await;
            short_ids.push(id);
        }

        let listed = manage(&tasks, "a", "list", &Value::Null).await.unwrap();
        let items = listed["tasks"].as_array().unwrap();
        assert_eq!(items.len(), 1 + MAX_FINISHED);
        assert!(
            items
                .iter()
                .any(|item| item["task_id"] == long && item["status"] == "running"),
            "running task must never be evicted"
        );
        // Oldest finished tasks were evicted; newest MAX_FINISHED remain.
        assert!(!items.iter().any(|item| item["task_id"] == short_ids[0]));
        assert!(
            items
                .iter()
                .any(|item| item["task_id"] == *short_ids.last().unwrap())
        );

        tasks.clear("a");
    }
}
