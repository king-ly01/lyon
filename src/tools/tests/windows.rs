use super::*;

struct Root(std::path::PathBuf);

impl Root {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "lyon-tools-test-{}-{}",
            std::process::id(),
            crate::platform::serial()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn tools(&self, write: bool, shell: bool) -> Tools {
        Tools::new(&self.0, write, shell).unwrap()
    }

    /// A fixture that may run shell commands on Windows: a restricted policy has no
    /// backend here, so every permitted lifecycle test selects the off policy.
    fn permitted(&self, write: bool, shell: bool) -> Tools {
        self.tools(write, shell).with_sandbox(SandboxPolicy::Off)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn call(tools: &Tools, name: &str, args: Value) -> crate::Result<String> {
    tools.call(name, &args.to_string()).await
}

/// Restricted policies are refused on Windows before any command runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_restricted_policies_refuse_shell_commands() {
    let root = Root::new();
    assert_eq!(SandboxPolicy::WorkspaceWrite.backend(), "unavailable");
    for tools in [
        root.tools(true, true),
        root.tools(true, true).with_sandbox(SandboxPolicy::ReadOnly),
    ] {
        let refused = call(&tools, "shell", json!({"command": "echo leaked > leaked.txt"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("unavailable"), "{refused}");
        assert!(!root.0.join("leaked.txt").exists());
    }
}

/// [LHE-P2-2] Windows: a heavy command cut at its cutoff must release its pipes
/// (`drain_bounded_read`'s exit cutoff, since a killed child's descendants can
/// hold the handles open), kill the job, and leave the tool usable: the next
/// shell call runs and reports normally instead of inheriting a stale permit,
/// a hung read or a leaked group. Runs only on Windows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lhe_p2_2_windows_interrupted_heavy_command_releases_pipes_and_the_next_call_recovers() {
    if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    let root = Root::new();
    let tools = root.permitted(false, true);
    // A heavy-class command (ffmpeg) that never finishes: `timeout_secs` cuts it.
    let started = std::time::Instant::now();
    let error = call(&tools, "shell", json!({"command": "ffmpeg -f lavfi -i color=c=black:s=16x16 -t 600 out.mp4", "timeout_secs": 1}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("shell timed out"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(10), "the cutoff releases the read promptly: {:?}", started.elapsed());
    // The output file, if the encoder got that far, is inside the workspace and is
    // not a handle the next call trips over.
    let _ = std::fs::remove_file(root.0.join("out.mp4"));
    // Recovery: the next heavy command with a longer explicit timeout completes,
    // the short default still applies to a probe, and the heavy default to a build.
    let probe: Value = serde_json::from_str(&call(&tools, "shell", json!({"command": "echo recovered"})).await.unwrap()).unwrap();
    assert_eq!(probe["status"], 0, "{probe}");
    assert!(probe["stdout"].as_str().unwrap().contains("recovered"), "{probe}");
    assert_eq!(shell_timeout_for("cargo build", None), HEAVY_SHELL_TIMEOUT);
    assert_eq!(shell_timeout_for("dir", None), SHELL_TIMEOUT);
    // A second cut, right after the first, is handled the same way: no residue.
    let again = call(&tools, "shell", json!({"command": "ffmpeg -f lavfi -i color=c=black:s=16x16 -t 600 out2.mp4", "timeout_secs": 1}))
        .await
        .unwrap_err()
        .to_string();
    assert!(again.contains("shell timed out"), "{again}");
    let after: Value = serde_json::from_str(&call(&tools, "shell", json!({"command": "echo still-here"})).await.unwrap()).unwrap();
    assert!(after["stdout"].as_str().unwrap().contains("still-here"), "{after}");
}

const LEAF: &str = "tools::windows_tests::windows_process_tree_leaf";
const LEAF_STARTED: &str = "grandchild.started";
const LEAF_PID: &str = "grandchild.pid";
const LEAF_ESCAPED: &str = "escaped.txt";
/// Comfortably later than the timeout the command is given.
const LEAF_DELAY: Duration = Duration::from_secs(20);
/// Extra wait past the leaf's own delay when checking for its marker.
const LEAF_CHECK: Duration = Duration::from_secs(1);

/// The grandchild the tree scripts start through the shell. An ordinary suite run has
/// no `tree.flag` in its working directory, so it returns at once.
#[test]
fn windows_process_tree_leaf() {
    if !std::path::Path::new("tree.flag").exists() {
        return;
    }
    std::fs::write(LEAF_PID, std::process::id().to_string()).unwrap();
    std::fs::write(LEAF_STARTED, "").unwrap();
    std::thread::sleep(LEAF_DELAY);
    let _ = std::fs::write(LEAF_ESCAPED, "leaked");
    std::thread::sleep(Duration::from_secs(30));
}

/// A handle on the process behind `pid`. A handle stays valid across the process's
/// death, so waiting on it proves termination where an absent marker only suggests it.
struct Process(*mut std::ffi::c_void);

impl Process {
    fn open(pid: u32) -> Option<Self> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        }
        // SYNCHRONIZE: wait for the process to end without any right to alter it.
        let handle = unsafe { OpenProcess(0x0010_0000, 0, pid) };
        (!handle.is_null()).then_some(Self(handle))
    }

    /// Whether the process ended within `within`.
    fn wait(&self, within: Duration) -> bool {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn WaitForSingleObject(handle: *mut std::ffi::c_void, millis: u32) -> u32;
        }
        unsafe { WaitForSingleObject(self.0, within.as_millis() as u32) == 0 }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe { CloseHandle(self.0) };
    }
}

/// An unrelated process containment must never touch; killed on drop so an assertion
/// that fails still cleans it up.
struct Sentinel(std::process::Child);

impl Sentinel {
    fn spawn() -> Self {
        let child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn alive(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Writes the cmd tree into `root`: `parent.cmd` starts `child.cmd`, which starts the
/// leaf, so the command the shell runs has a grandchild below it.
fn tree(root: &Root) {
    let exe = std::env::current_exe().unwrap();
    std::fs::write(root.0.join("tree.flag"), "").unwrap();
    std::fs::write(
        root.0.join("child.cmd"),
        format!(
            "@echo off\r\nstart \"\" /B \"{}\" --exact {LEAF}\r\nping -n 30 127.0.0.1 >nul\r\n",
            exe.display()
        ),
    )
    .unwrap();
    std::fs::write(
        root.0.join("parent.cmd"),
        "@echo off\r\nstart \"\" /B cmd /D /S /C child.cmd\r\nping -n 30 127.0.0.1 >nul\r\n",
    )
    .unwrap();
}

async fn wait_for(root: &Root, name: &str, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if root.0.join(name).exists() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits for the leaf's readiness marker, then opens a handle on the process it names:
/// both prove the tree really started before the test ends it.
async fn ready_leaf(root: &Root) -> Process {
    assert!(
        wait_for(root, LEAF_STARTED, Duration::from_secs(10)).await,
        "the grandchild never started"
    );
    let pid: u32 = std::fs::read_to_string(root.0.join(LEAF_PID))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let leaf = Process::open(pid).expect("a handle on the running grandchild");
    assert!(!leaf.wait(Duration::ZERO), "the grandchild had already ended");
    leaf
}

async fn shell_recovers(tools: &Tools) {
    let recovered: Value = serde_json::from_str(
        &call(tools, "shell", json!({"command": "echo recovered"})).await.unwrap(),
    )
    .unwrap();
    assert_eq!(recovered["status"], 0, "{recovered}");
    assert!(recovered["stdout"].as_str().unwrap().contains("recovered"), "{recovered}");
}

/// A self-contained cmd process tree (no optional external encoder): allowed completion
/// works, and the timeout kills child and grandchild by job containment. Readiness is
/// proven by the grandchild's marker and process handle, the marker it would write well
/// after the timeout never appears, and an unrelated sentinel is untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_process_tree_timeout_kills_descendants_by_handle() {
    let root = Root::new();
    let tools = root.permitted(true, true);
    std::fs::write(root.0.join("ok.cmd"), "@echo off\r\necho done> allowed.txt\r\n").unwrap();
    let ok: Value = serde_json::from_str(&call(&tools, "shell", json!({"command": "ok.cmd"})).await.unwrap()).unwrap();
    assert_eq!(ok["status"], 0, "{ok}");
    assert!(root.0.join("allowed.txt").exists());

    tree(&root);
    let mut sentinel = Sentinel::spawn();
    let running = tools.clone();
    let task = tokio::spawn(async move {
        // The timeout clock starts before readiness, so it must outlast the
        // ten-second readiness wait and still leave startup margin.
        call(&running, "shell", json!({"command": "parent.cmd", "timeout_secs": 15})).await
    });
    let leaf = ready_leaf(&root).await;
    let ready = tokio::time::Instant::now();
    let error = task.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("shell timed out"), "{error}");
    assert!(leaf.wait(Duration::from_secs(5)), "the timeout did not end the grandchild");
    assert!(sentinel.alive(), "unrelated sentinel was killed");
    tokio::time::sleep_until(ready + LEAF_DELAY + LEAF_CHECK).await;
    assert!(!root.0.join(LEAF_ESCAPED).exists(), "grandchild outlived the timeout");
    shell_recovers(&tools).await;
}

/// Cancelling the call ends the same tree: the grandchild's handle is signalled, its
/// later marker never appears, and the sentinel survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_process_tree_cancellation_kills_descendants_by_handle() {
    let root = Root::new();
    let tools = root.permitted(true, true);
    tree(&root);
    let mut sentinel = Sentinel::spawn();
    let running = tools.clone();
    let task = tokio::spawn(async move {
        call(&running, "shell", json!({"command": "parent.cmd", "timeout_secs": 30})).await
    });
    let leaf = ready_leaf(&root).await;
    let ready = tokio::time::Instant::now();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(leaf.wait(Duration::from_secs(5)), "cancellation did not end the grandchild");
    assert!(sentinel.alive(), "unrelated sentinel was killed");
    tokio::time::sleep_until(ready + LEAF_DELAY + LEAF_CHECK).await;
    assert!(!root.0.join(LEAF_ESCAPED).exists(), "grandchild outlived cancellation");
    shell_recovers(&tools).await;
}
