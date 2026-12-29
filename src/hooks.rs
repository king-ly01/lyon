use crate::{
    Result,
    platform::{self, Refusal},
    tools::bounded_read,
};
use serde_json::Value;
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Child};

const LIMIT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HOOKS: usize = 32;
const TOOL_LIMIT: usize = 64;
const COMMAND_LIMIT: usize = 4096;
const SUMMARY: usize = 200;
#[cfg(unix)]
const SHELL: &str = "/bin/sh";
#[cfg(windows)]
const SHELL: &str = "cmd.exe";
#[cfg(unix)]
const SHELL_PATH: &str = "/usr/bin:/bin";
#[cfg(windows)]
const SHELL_PATH: &str = r"C:\Windows\System32;C:\Windows";
const INVALID: &str = "hooks 配置无效";
const REFUSED: &str = "hooks 配置必须是单链接的常规文件";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HookEvent {
    SessionStart,
    UserPromptSubmit,
    PreTool,
    PostTool,
    PreApproval,
    ToolError,
    PreCompact,
    Stop,
}

impl HookEvent {
    fn name(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::UserPromptSubmit => "user_prompt_submit",
            Self::PreTool => "pre_tool",
            Self::PostTool => "post_tool",
            Self::PreApproval => "pre_approval",
            Self::ToolError => "tool_error",
            Self::PreCompact => "pre_compact",
            Self::Stop => "stop",
        }
    }

    fn requires_tool(self) -> bool {
        matches!(self, Self::PreTool | Self::PostTool | Self::PreApproval | Self::ToolError)
    }
}

#[derive(Clone, Debug)]
pub struct Hook {
    cwd: Option<PathBuf>,
    pub event: HookEvent,
    pub tool: String,
    pub command: String,
}

impl Hook {
    fn parse(value: &Value, event: HookEvent) -> std::result::Result<Self, String> {
        let object = value.as_object().ok_or("必须是对象")?;
        if let Some(key) = object
            .keys()
            .find(|key| !matches!(key.as_str(), "tool" | "command"))
        {
            return Err(format!("未知字段 {key}"));
        }
        let tool = match object.get("tool") {
            Some(v) => text(Some(v), "tool", TOOL_LIMIT)?,
            None if !event.requires_tool() => "*".into(),
            None => return Err("tool 必须是字符串".into()),
        };
        Ok(Self {
            cwd: None,
            event,
            tool,
            command: text(object.get("command"), "command", COMMAND_LIMIT)?,
        })
    }
}

#[derive(Clone, Default, Debug)]
pub struct Hooks {
    hooks: Vec<Hook>,
}

pub(crate) fn path() -> Result<PathBuf> {
    platform::config_root().map(|root| root.join("hooks.json"))
}

/// Whether the directory holding `hooks.json` is only reachable through a symbolic link.
/// [`Hooks::load`] refuses such a path as it refuses a linked file; unlike a linked file it
/// means nothing can be read there at all, so a run reports it and goes on without hooks,
/// the way an unreachable `mcp.json` only disables MCP. Each ancestor is inspected with
/// `symlink_metadata`, which never follows a link, so no link is ever followed.
pub fn through_linked_directory(path: &Path) -> bool {
    path.ancestors().skip(1).any(|ancestor| {
        std::fs::symlink_metadata(ancestor).is_ok_and(|meta| meta.file_type().is_symlink())
    })
}

impl Hooks {
    /// Rebind every hook, including hooks previously bound to another session root.
    pub(crate) fn in_workspace(mut self, root: &Path) -> Self {
        for hook in &mut self.hooks {
            hook.cwd = Some(root.to_owned());
        }
        self
    }
    /// Reads `hooks.json` below the configuration root; a missing file means no hooks. Only
    /// a plain single-link regular file is accepted, at most 64 KiB.
    pub fn extend(&mut self, other: Self) {
        self.hooks.extend(other.hooks);
    }

    /// Loads `path` and merges all SHA-256-verified plugin `hooks.json` files.
    pub fn load_with_plugins(path: &Path) -> Result<Self> {
        let mut combined = Self::load(path)?;
        for plugin_hooks in crate::plugins::discover(crate::plugins::installed_hook_files) {
            if let Ok(extra) = Self::load(&plugin_hooks) {
                combined.extend(extra);
            }
        }
        Ok(combined)
    }

    pub fn load(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err("hooks 配置路径必须是绝对路径".into());
        }
        let file = match platform::open_config(path) {
            Ok(file) => file,
            Err(error) if refused(error.as_ref()) => return Err(REFUSED.into()),
            Err(error) => return Err(format!("hooks 配置无法读取：{error}").into()),
        };
        let Some(file) = file else {
            return Ok(Self::default());
        };
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "hooks 配置读取失败".to_owned())?;
        if bytes.len() > LIMIT {
            return Err(format!("{INVALID}：超过 64 KiB").into());
        }
        Self::parse(&bytes)
    }

    /// Reject unknown event names instead of silently skipping policy hooks.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
        let value: Value =
            serde_json::from_slice(bytes).map_err(|_| format!("{INVALID}：不是合法 JSON"))?;
        let object = value
            .as_object()
            .ok_or_else(|| format!("{INVALID}：顶层必须是对象"))?;
        if let Some(key) = object.keys().find(|key| {
            !matches!(
                key.as_str(),
                "session_start"
                    | "user_prompt_submit"
                    | "pre_tool"
                    | "post_tool"
                    | "pre_approval"
                    | "tool_error"
                    | "pre_compact"
                    | "stop"
            )
        }) {
            return Err(format!("{INVALID}：未知键 {key}").into());
        }
        let mut hooks = Vec::new();
        for (key, event) in [
            ("session_start", HookEvent::SessionStart),
            ("user_prompt_submit", HookEvent::UserPromptSubmit),
            ("pre_tool", HookEvent::PreTool),
            ("post_tool", HookEvent::PostTool),
            ("pre_approval", HookEvent::PreApproval),
            ("tool_error", HookEvent::ToolError),
            ("pre_compact", HookEvent::PreCompact),
            ("stop", HookEvent::Stop),
        ] {
            let Some(list) = object.get(key) else {
                continue;
            };
            let list = list
                .as_array()
                .ok_or_else(|| format!("{INVALID}：{key} 必须是数组"))?;
            if list.len() > MAX_HOOKS {
                return Err(format!("{INVALID}：{key} 超过 {MAX_HOOKS} 条").into());
            }
            for (index, entry) in list.iter().enumerate() {
                hooks.push(
                    Hook::parse(entry, event)
                        .map_err(|error| format!("{INVALID}：{key}[{index}] {error}"))?,
                );
            }
        }
        Ok(Self { hooks })
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    // The extension index needs identities, never commands or their arguments.
    pub(crate) fn labels(&self) -> impl Iterator<Item = String> + '_ {
        self.hooks.iter().enumerate().map(|(i, hook)| {
            format!("{}:{}:{}", hook.event.name(), hook.tool, i + 1)
        })
    }

    pub fn describe(&self) -> String {
        if self.hooks.is_empty() {
            return "未配置钩子".into();
        }
        let mut out = format!("钩子 {}", self.hooks.len());
        for hook in &self.hooks {
            out.push_str(&format!(
                "\n{}  {}  {}",
                hook.event.name(),
                hook.tool,
                hook.command
            ));
        }
        out
    }

    /// Runs every hook registered for `event` and `tool` in order and returns the reason
    /// the first failing one gives, or `None` when they all exit 0. The hook sees the
    /// redacted arguments on stdin and nothing else of this process.
    pub async fn run(
        &self,
        event: HookEvent,
        tool: &str,
        args_json: &str,
        key: Option<&str>,
    ) -> Option<String> {
        if self.hooks.is_empty() {
            return None;
        }
        let input = crate::progress::redact(args_json, key);
        for hook in self
            .hooks
            .iter()
            .filter(|hook| hook.event == event && (hook.tool == "*" || hook.tool == tool))
        {
            if let Some(reason) = execute(SHELL, hook, tool, input.clone()).await {
                return Some(crate::progress::redact(&reason, key));
            }
        }
        None
    }
}

fn text(value: Option<&Value>, field: &str, limit: usize) -> std::result::Result<String, String> {
    let text = value
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{field} 必须是字符串"))?;
    if text.is_empty() {
        return Err(format!("{field} 不能为空"));
    }
    if text.len() > limit {
        return Err(format!("{field} 超过 {limit} 字节"));
    }
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(format!("{field} 含有控制字符"));
    }
    Ok(text.to_owned())
}

/// Whether `open_config` refused the path because of a link somewhere along it or a file
/// that is not a plain single-link regular file.
fn refused(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    matches!(
        platform::refusal(error),
        Some(Refusal::Link | Refusal::Irregular)
    )
}

/// Starts the hook's shell with nothing but its own environment. One that cannot start
/// counts as one that refused: the tool is blocked rather than running unhooked.
fn spawn(program: &str, hook: &Hook, tool: &str) -> std::result::Result<Child, String> {
    let mut command = tokio::process::Command::new(program);
    if let Some(root) = &hook.cwd {
        command.current_dir(root);
    }
    #[cfg(unix)]
    command.args(["-c", &hook.command]).env_clear();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command
            .as_std_mut()
            .raw_arg(platform::hook_cmd_line(&hook.command));
        command.env_clear();
    }
    #[cfg(not(windows))]
    platform::apply_extra_env(command.as_std_mut());
    #[cfg(windows)]
    platform::keep_basics(&mut command);
    command
        .env("PATH", SHELL_PATH)
        .env("LYON_HOOK_EVENT", hook.event.name())
        .env("LYON_HOOK_TOOL", tool)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    platform::own_group(&mut command);
    command
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("could not start: {error}"))
}

async fn execute(program: &str, hook: &Hook, tool: &str, input: String) -> Option<String> {
    let mut child = match spawn(program, hook, tool) {
        Ok(child) => child,
        Err(reason) => return Some(reason),
    };
    let Some(_group) = platform::Group::of(&child) else {
        return Some("could not start".into());
    };
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Some("could not start".into());
    };
    // Fed from its own task: a hook that never reads stdin must not stall the timeout.
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
    });
    let outcome = tokio::time::timeout(TIMEOUT, async {
        let (stdout, stderr, status) =
            tokio::join!(bounded_read(stdout), bounded_read(stderr), child.wait());
        (stdout, stderr, status)
    })
    .await;
    let _ = child.kill().await;
    writer.abort();
    match outcome {
        Err(_) => Some("timed out after 5s".to_owned()),
        Ok((_, stderr, status)) => hook_failure(stderr, status),
    }
}

fn hook_failure(stderr: crate::Result<Vec<u8>>, status: std::io::Result<std::process::ExitStatus>) -> Option<String> {
    match status {
        Err(error) => Some(format!("hook wait failed: {error}")),
        Ok(status) if status.success() => None,
        Ok(status) => Some(
            stderr
                .ok()
                .filter(|bytes| !bytes.is_empty())
                .map(|bytes| one_line(&String::from_utf8_lossy(&bytes), SUMMARY))
                .unwrap_or_else(|| {
                    status
                        .code()
                        .map_or("killed".to_owned(), |code| format!("exit code {code}"))
                }),
        ),
    }
}

/// Whitespace collapsed so an untrusted message stays on one line, cut to `max` characters.
fn one_line(text: &str, max: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn hook_wait_error_refuses57() {
        let reason = hook_failure(Ok(Vec::new()), Err(std::io::Error::other("wait unavailable")));
        assert_eq!(reason.as_deref(), Some("hook wait failed: wait unavailable"));
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lyon-hooks-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn workspace_rebind_replaces_both_hook_directories() {
        let hooks = Hooks::parse(br#"{"pre_tool":[{"tool":"shell","command":"true"}],"post_tool":[{"tool":"shell","command":"true"}]}"#).unwrap();
        let first = hooks.in_workspace(Path::new("first"));
        let second = first.clone().in_workspace(Path::new("second"));
        for (set, dir) in [(first, "first"), (second, "second")] {
            assert_eq!(set.hooks.len(), 2);
            assert!(
                set.hooks
                    .iter()
                    .all(|h| h.cwd.as_deref() == Some(Path::new(dir)))
            );
        }
    }

    #[test]
    fn parse_accepts_both_optional_lists() {
        assert!(Hooks::parse(b"{}").unwrap().is_empty());
        assert!(
            Hooks::parse(b"{\"pre_tool\": [], \"post_tool\": []}")
                .unwrap()
                .is_empty()
        );
        let hooks = Hooks::parse(
            br#"{"pre_tool":[{"tool":"shell","command":"echo a\tb"}],"post_tool":[{"tool":"write_file","command":"printf 'x\ny' >> log"},{"tool":"read_file","command":"true"}]}"#,
        )
        .unwrap();
        assert_eq!(hooks.hooks.len(), 3);
        assert_eq!(hooks.hooks[0].event, HookEvent::PreTool);
        assert_eq!(hooks.hooks[0].tool, "shell");
        assert_eq!(hooks.hooks[0].command, "echo a\tb");
        assert_eq!(hooks.hooks[1].event, HookEvent::PostTool);
        assert_eq!(
            hooks.describe(),
            "钩子 3\npre_tool  shell  echo a\tb\npost_tool  write_file  printf 'x\ny' >> log\npost_tool  read_file  true"
        );
        assert_eq!(Hooks::default().describe(), "未配置钩子");
        let long = "x".repeat(COMMAND_LIMIT);
        assert!(
            Hooks::parse(
                format!(r#"{{"pre_tool":[{{"tool":"a","command":"{long}"}}]}}"#).as_bytes()
            )
            .is_ok()
        );
        let tool = "t".repeat(TOOL_LIMIT);
        assert!(
            Hooks::parse(
                format!(r#"{{"pre_tool":[{{"tool":"{tool}","command":"true"}}]}}"#).as_bytes()
            )
            .is_ok()
        );
        let many = format!(
            r#"{{"pre_tool":[{}]}}"#,
            (0..MAX_HOOKS)
                .map(|_| r#"{"tool":"a","command":"true"}"#)
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(
            Hooks::parse(many.as_bytes()).unwrap().hooks.len(),
            MAX_HOOKS
        );
    }

    #[test]
    fn parse_accepts_leading_utf8_bom() {
        let hooks = Hooks::parse(
            b"\xEF\xBB\xBF{\"pre_tool\":[{\"tool\":\"shell\",\"command\":\"exit 9\"}]}",
        )
        .unwrap();
        assert_eq!(hooks.hooks.len(), 1);
        assert_eq!(hooks.hooks[0].event, HookEvent::PreTool);
        assert_eq!(hooks.hooks[0].tool, "shell");
        assert_eq!(hooks.hooks[0].command, "exit 9");
        assert!(Hooks::parse(b"\xEF\xBB\xBF{}").unwrap().is_empty());
        for (bytes, expected) in [
            (b"\xEF\xBB\xBF{".to_vec(), "不是合法 JSON"),
            (b"\xEF\xBB\xBF[]".to_vec(), "顶层必须是对象"),
        ] {
            let error = Hooks::parse(&bytes).unwrap_err().to_string();
            assert!(error.starts_with("hooks 配置无效：") && error.contains(expected), "{error}");
        }
    }

    #[test]
    fn parse_rejects_malformed_documents() {
        let many = format!(
            r#"{{"pre_tool":[{}]}}"#,
            (0..=MAX_HOOKS)
                .map(|_| r#"{"tool":"a","command":"true"}"#)
                .collect::<Vec<_>>()
                .join(",")
        );
        let long = "x".repeat(COMMAND_LIMIT + 1);
        let tool = "t".repeat(TOOL_LIMIT + 1);
        for (bytes, expected) in [
            (b"not json".to_vec(), "不是合法 JSON"),
            (b"[]".to_vec(), "顶层必须是对象"),
            (b"null".to_vec(), "顶层必须是对象"),
            (br#"{"pre_tool":[],"other":1}"#.to_vec(), "未知键 other"),
            (br#"{"pre_tool":{}}"#.to_vec(), "pre_tool 必须是数组"),
            (br#"{"post_tool":"x"}"#.to_vec(), "post_tool 必须是数组"),
            (many.clone().into_bytes(), "pre_tool 超过 32 条"),
            (br#"{"pre_tool":"x"}"#.to_vec(), "pre_tool 必须是数组"),
            (br#"{"pre_tool":[["shell"]]}"#.to_vec(), "pre_tool[0] 必须是对象"),
            (br#"{"pre_tool":[{"tool":"shell"}]}"#.to_vec(), "pre_tool[0] command 必须是字符串"),
            (br#"{"pre_tool":[{"command":"true"}]}"#.to_vec(), "pre_tool[0] tool 必须是字符串"),
            (br#"{"pre_tool":[{"tool":1,"command":"true"}]}"#.to_vec(), "pre_tool[0] tool 必须是字符串"),
            (br#"{"pre_tool":[{"tool":"shell","command":"true","cwd":"/"}]}"#.to_vec(), "pre_tool[0] 未知字段 cwd"),
            (br#"{"pre_tool":[{"tool":"","command":"true"}]}"#.to_vec(), "pre_tool[0] tool 不能为空"),
            (br#"{"pre_tool":[{"tool":"shell","command":""}]}"#.to_vec(), "pre_tool[0] command 不能为空"),
            (br#"{"pre_tool":[{"tool":"sh\u0001ell","command":"true"}]}"#.to_vec(), "pre_tool[0] tool 含有控制字符"),
            (br#"{"post_tool":[{"tool":"shell","command":"true\u0007"}]}"#.to_vec(), "post_tool[0] command 含有控制字符"),
            (br#"{"pre_tool":[7]}"#.to_vec(), "pre_tool[0] 必须是对象"),
            (
                format!(r#"{{"pre_tool":[{{"tool":"shell","command":"{long}"}}]}}"#).into_bytes(),
                "pre_tool[0] command 超过 4096 字节",
            ),
            (
                format!(r#"{{"pre_tool":[{{"tool":"{tool}","command":"true"}}]}}"#).into_bytes(),
                "pre_tool[0] tool 超过 64 字节",
            ),
            (
                br#"{"pre_tool":[{"tool":"shell","command":"true"}],"post_tool":[{"tool":"x","command":"y","z":1}]}"#.to_vec(),
                "post_tool[0] 未知字段 z",
            ),
        ] {
            let error = Hooks::parse(&bytes).unwrap_err().to_string();
            assert!(error.starts_with("hooks 配置无效：") && error.contains(expected), "{error}");
        }
    }

    #[test]
    fn load_reads_only_plain_single_link_files() {
        // A symbolic link can only be made where a test is allowed to make one.
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        let dir = Dir::new("load");
        let path = dir.0.join("hooks.json");
        assert!(Hooks::load(&path).unwrap().is_empty());
        assert!(
            Hooks::load(&dir.0.join("missing/hooks.json"))
                .unwrap()
                .is_empty()
        );
        assert!(Hooks::load(Path::new("relative.json")).is_err());
        std::fs::write(
            &path,
            br#"{"pre_tool":[{"tool":"shell","command":"exit 9"}]}"#,
        )
        .unwrap();
        assert_eq!(Hooks::load(&path).unwrap().hooks.len(), 1);
        std::fs::write(&path, b"{").unwrap();
        assert!(
            Hooks::load(&path)
                .unwrap_err()
                .to_string()
                .starts_with("hooks 配置无效")
        );
        std::fs::write(&path, vec![b' '; LIMIT + 1]).unwrap();
        assert_eq!(
            Hooks::load(&path).unwrap_err().to_string(),
            "hooks 配置无效：超过 64 KiB"
        );
        std::fs::write(&path, "{}").unwrap();
        let real = dir.0.join("real.json");
        std::fs::rename(&path, &real).unwrap();
        #[cfg(unix)]
        {
            symlink(&real, &path).unwrap();
            assert_eq!(
                Hooks::load(&path).unwrap_err().to_string(),
                "hooks 配置必须是单链接的常规文件"
            );
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::hard_link(&real, &path).unwrap();
        assert_eq!(
            Hooks::load(&path).unwrap_err().to_string(),
            "hooks 配置必须是单链接的常规文件"
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            Hooks::load(&path).unwrap_err().to_string(),
            "hooks 配置必须是单链接的常规文件"
        );
        assert!(!through_linked_directory(&path));
        std::fs::remove_dir(&path).unwrap();
        #[cfg(unix)]
        {
            let linked_dir = dir.0.join("linked");
            symlink(&dir.0, &linked_dir).unwrap();
            assert_eq!(
                Hooks::load(&linked_dir.join("real.json"))
                    .unwrap_err()
                    .to_string(),
                "hooks 配置必须是单链接的常规文件"
            );
            // A linked directory is told apart from a linked file, so a run can go on without
            // hooks instead of stopping; a missing directory is neither.
            assert!(through_linked_directory(&linked_dir.join("real.json")));
        }
        assert!(!through_linked_directory(&real));
        #[cfg(unix)]
        {
            symlink(&real, &path).unwrap();
            assert!(!through_linked_directory(&path));
            std::fs::remove_file(&path).unwrap();
        }
        assert!(!through_linked_directory(&dir.0.join("missing/hooks.json")));
    }

    fn parsed(json: &str) -> Hooks {
        Hooks::parse(json.as_bytes()).unwrap()
    }

    #[tokio::test]
    async fn a_hook_that_cannot_start_counts_as_refused() {
        let hooks = parsed(r#"{"pre_tool":[{"tool":"shell","command":"true"}]}"#);
        let hook = &hooks.hooks[0];
        assert!(spawn("/nonexistent/lyon-hook-shell", hook, "shell").is_err());
        let reason = execute("/nonexistent/lyon-hook-shell", hook, "shell", "{}".into()).await;
        assert!(
            reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("could not start: ")),
            "{reason:?}"
        );
    }

    #[tokio::test]
    async fn run_returns_the_first_failure_and_skips_matching_successes() {
        let dir = Dir::new("run");
        let hooks = parsed(
            r#"{"pre_tool":[{"tool":"read_file","command":"exit 0"},{"tool":"write_file","command":"printf 'denied  by\n  policy ' >&2; exit 2"},{"tool":"write_file","command":"exit 3"}]}"#,
        );
        assert_eq!(
            hooks.run(HookEvent::PreTool, "read_file", "{}", None).await,
            None
        );
        assert_eq!(
            hooks.run(HookEvent::PreTool, "shell", "{}", None).await,
            None,
            "no hook for this tool"
        );
        assert_eq!(
            hooks
                .run(HookEvent::PostTool, "write_file", "{}", None)
                .await,
            None,
            "no hook for this event"
        );
        assert_eq!(
            hooks
                .run(HookEvent::PreTool, "write_file", "{}", None)
                .await,
            Some("denied by policy".into())
        );
        let codes = parsed(r#"{"pre_tool":[{"tool":"shell","command":"exit 2"}]}"#);
        assert_eq!(
            codes.run(HookEvent::PreTool, "shell", "{}", None).await,
            Some("exit code 2".into())
        );
        let stderr = parsed(
            r#"{"pre_tool":[{"tool":"shell","command":"yes 'denied by policy' | head -n 50 >&2; exit 2"}]}"#,
        );
        let reason = stderr
            .run(HookEvent::PreTool, "shell", "{}", None)
            .await
            .unwrap();
        assert_eq!(reason.chars().count(), SUMMARY, "{reason}");
        assert!(
            reason.starts_with("denied by policy denied by policy"),
            "{reason}"
        );
        let flood = parsed(
            r#"{"pre_tool":[{"tool":"shell","command":"head -c 200000 /dev/zero | tr '\\0' 'x' >&2; exit 3"}]}"#,
        );
        assert_eq!(
            flood.run(HookEvent::PreTool, "shell", "{}", None).await,
            Some("exit code 3".into()),
            "a stderr beyond the bound falls back to the exit code"
        );
        let redacted = parsed(
            r#"{"pre_tool":[{"tool":"shell","command":"printf 'sk-1234567890 visible' >&2; exit 1"}]}"#,
        );
        assert_eq!(
            redacted
                .run(HookEvent::PreTool, "shell", "{}", Some("sk-1234567890"))
                .await,
            Some("[redacted] visible".into())
        );
        let secret_args = parsed(&format!(
            r#"{{"pre_tool":[{{"tool":"shell","command":"cat > {}/stdin.txt"}}]}}"#,
            dir.0.display()
        ));
        assert_eq!(
            secret_args
                .run(
                    HookEvent::PreTool,
                    "shell",
                    r#"{"command":"echo sk-1234567890"}"#,
                    Some("sk-1234567890")
                )
                .await,
            None
        );
        assert_eq!(
            std::fs::read_to_string(dir.0.join("stdin.txt")).unwrap(),
            r#"{"command":"echo [redacted]"}"#
        );
        let missing = parsed(r#"{"pre_tool":[{"tool":"shell","command":"/nonexistent/hook"}]}"#);
        assert!(
            missing
                .run(HookEvent::PreTool, "shell", "{}", None)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn hooks_see_only_their_own_environment() {
        let dir = Dir::new("env");
        let hooks = parsed(&format!(
            r#"{{"pre_tool":[{{"tool":"shell","command":"env > {}/env.txt"}}],"post_tool":[{{"tool":"read_file","command":"env > {}/env-post.txt"}}]}}"#,
            dir.0.display(),
            dir.0.display()
        ));
        assert_eq!(
            hooks.run(HookEvent::PreTool, "shell", "{}", None).await,
            None
        );
        assert_eq!(
            hooks
                .run(HookEvent::PostTool, "read_file", "{}", None)
                .await,
            None
        );
        // The test process carries HOME, CARGO_* and friends; none may reach the hook.
        // `/bin/sh` (dash) adds `PWD` by itself, exactly as for the `shell` tool.
        for (file, event, tool) in [
            ("env.txt", "pre_tool", "shell"),
            ("env-post.txt", "post_tool", "read_file"),
        ] {
            let mut lines: Vec<String> = std::fs::read_to_string(dir.0.join(file))
                .unwrap()
                .lines()
                .filter(|line| !line.starts_with("PWD="))
                .map(str::to_owned)
                .collect();
            lines.sort();
            assert_eq!(
                lines,
                [
                    format!("LYON_HOOK_EVENT={event}"),
                    format!("LYON_HOOK_TOOL={tool}"),
                    "PATH=/usr/bin:/bin".to_owned()
                ],
                "{file}"
            );
        }
    }

    fn counted_append(file: &str, deny: bool) -> String {
        #[cfg(unix)]
        {
            let mut command = format!("printf x >> {file}");
            if deny {
                command.push_str("; exit 2");
            }
            command
        }
        #[cfg(windows)]
        {
            let mut command = format!("echo x>>{file}");
            if deny {
                command.push_str(" & exit 2");
            }
            command
        }
    }

    fn count_byte(path: &Path, byte: u8) -> usize {
        std::fs::read(path)
            .unwrap_or_default()
            .into_iter()
            .filter(|b| *b == byte)
            .count()
    }

    fn gate_hooks(dir: &Path, deny: bool) -> Hooks {
        let document = serde_json::json!({
            "pre_tool": [{"tool": "shell", "command": counted_append("pre.log", deny)}],
            "post_tool": [{"tool": "shell", "command": counted_append("post.log", false)}],
        });
        parsed(&document.to_string()).in_workspace(dir)
    }

    /// `run` is what the engine's tool dispatch calls before and after a tool, so the
    /// contract the refusal gate rests on is its own: `Some(reason)` when a hook of that
    /// event failed, with that one process having run exactly once, and a succeeding
    /// post_tool hook reporting nothing back. Suppression of the denied tool and of its
    /// matching post_tool hook by production dispatch is verified against a real engine
    /// in `engine::tests::pre_tool_hooks_block_tools_and_post_tool_hooks_follow_completed_ones`.
    #[tokio::test]
    async fn pre_tool_refusal_is_reported_once_and_post_tool_never_refuses() {
        let dir = Dir::new("sentinel");
        let allowed = gate_hooks(&dir.0, false);
        assert_eq!(
            allowed.run(HookEvent::PreTool, "shell", "{}", None).await,
            None,
            "an allowing pre_tool hook leaves the call to the dispatcher"
        );
        assert_eq!(
            count_byte(&dir.0.join("pre.log"), b'x'),
            1,
            "the allowing hook process ran exactly once"
        );
        assert_eq!(
            allowed
                .run(HookEvent::PostTool, "shell", "{}", None)
                .await,
            None
        );
        assert_eq!(count_byte(&dir.0.join("post.log"), b'x'), 1);

        let denied = gate_hooks(&dir.0, true);
        assert_eq!(
            denied.run(HookEvent::PreTool, "shell", "{}", None).await,
            Some("exit code 2".into()),
            "a refusing hook hands the dispatcher its reason"
        );
        assert_eq!(
            count_byte(&dir.0.join("pre.log"), b'x'),
            2,
            "the refusing hook process itself ran exactly once"
        );
    }

    #[cfg(unix)]
    fn delayed_cancellation_command() -> String {
        // `late.log` would gain one byte at 6 s if the whole group survived the 5 s timeout.
        "printf x >> early.log; (sleep 6; printf x >> late.log) & sleep 30".to_owned()
    }

    #[cfg(windows)]
    fn delayed_cancellation_command() -> String {
        "echo x>>early.log & start /b cmd /c \"ping -n 7 127.0.0.1 >nul & echo x>>late.log\" & ping -n 31 127.0.0.1 >nul".to_owned()
    }

    #[tokio::test]
    async fn sleeping_hooks_time_out_and_leave_nothing_behind() {
        let dir = Dir::new("sleep");
        let document = serde_json::json!({
            "pre_tool": [{"tool": "shell", "command": delayed_cancellation_command()}],
        });
        let hooks = parsed(&document.to_string()).in_workspace(&dir.0);
        let started = Instant::now();
        assert_eq!(
            hooks.run(HookEvent::PreTool, "shell", "{}", None).await,
            Some("timed out after 5s".into())
        );
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(8));
        assert_eq!(count_byte(&dir.0.join("early.log"), b'x'), 1);
        std::thread::sleep(Duration::from_millis(1800));
        assert_eq!(
            count_byte(&dir.0.join("late.log"), b'x'),
            0,
            "a descendant of a cancelled hook cannot produce delayed effects"
        );
    }
}
