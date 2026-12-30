//! Starting a stdio MCP server: the environment the child keeps, the `PATHEXT`
//! resolution Windows needs for `npx`/`uvx`, and the bounded stderr summary.

use super::{DEFAULT_PATH, StdioConfig};
use std::ffi::{OsStr, OsString};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

// Never relay raw stderr into the transcript or model: it can contain
// tokens, arbitrary control sequences and copies of request bodies.
pub(super) struct StderrDrain {
    pub(super) task: tokio::task::JoinHandle<()>,
    pub(super) hint: Arc<std::sync::Mutex<Option<&'static str>>>,
}

/// The one phrase of a server's stderr that may reach the transcript, from a fixed
/// list matched on lowercased text; `None` when nothing known is in it. Raw text is
/// never kept: it can carry tokens, control sequences and copies of request bodies.
pub(crate) fn stderr_hint(text: &str) -> Option<&'static str> {
    const HINTS: &[&str] = &[
        "permission denied",
        "module not found",
        "cannot find module",
        "no such file or directory",
        "address already in use",
        "connection refused",
        "command not found",
        "syntax error",
        "syntaxerror",
        "modulenotfounderror",
        "module not founderror",
    ];
    let text = text.to_ascii_lowercase();
    HINTS.iter().copied().find(|hint| text.contains(hint))
}

impl StderrDrain {
    pub(super) fn start(mut pipe: tokio::process::ChildStderr) -> Self {
        let hint = Arc::new(std::sync::Mutex::new(None));
        let slot = hint.clone();
        let task = tokio::spawn(async move {
            let mut bytes = [0; 4096];
            // The tail of the previous read is looked at again, so a phrase that a
            // read boundary splits (`permission de|nied`) is still recognised.
            let mut carry = Vec::new();
            while let Ok(n) = tokio::io::AsyncReadExt::read(&mut pipe, &mut bytes).await {
                if n == 0 { break; }
                let mut text = carry;
                text.extend_from_slice(&bytes[..n]);
                let reason = stderr_hint(&String::from_utf8_lossy(&text));
                carry = text[text.len().saturating_sub(24)..].to_vec();
                let mut previous = slot.lock().unwrap_or_else(|e| e.into_inner());
                *previous = reason.or(*previous).or(Some("output redacted"));
            }
        });
        Self { task, hint }
    }
}

impl Drop for StderrDrain {
    fn drop(&mut self) { self.task.abort(); }
}

pub(super) struct StdioSession {
    pub(super) stderr: StderrDrain,
    pub(super) child: Child,
    pub(super) group: crate::platform::Group,
    pub(super) stdin: ChildStdin,
    pub(super) stdout: BufReader<ChildStdout>,
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        self.group.kill();
        let _ = self.child.start_kill();
    }
}

pub(super) fn command_path(command: &std::process::Command) -> Option<&OsStr> {
    command
        .get_envs()
        .find(|(name, _)| {
            name.to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("PATH"))
        })
        .and_then(|(_, value)| value)
}

pub(super) fn child_path(kept: Option<&OsStr>, inherited: Option<OsString>) -> OsString {
    kept.filter(|value| !value.is_empty())
        .map(OsStr::to_os_string)
        .or_else(|| inherited.filter(|value| !value.is_empty()))
        .unwrap_or_else(|| DEFAULT_PATH.into())
}

/// A bare name, or an absolute path: on Windows a drive or UNC root counts, and a
/// backslash never hides one.
pub(super) fn bare_or_absolute(command: &str) -> bool {
    !command.contains(['/', '\\']) || std::path::Path::new(command).is_absolute()
}

/// `name` resolved against `path` and `pathext` the way a Windows shell would: the
/// first directory holding `name` with one of the extensions wins. A name that already
/// carries an extension, or that nothing matches, resolves to nothing.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn resolve_pathext(
    name: &str,
    path: &OsStr,
    pathext: &OsStr,
) -> Option<std::path::PathBuf> {
    if std::path::Path::new(name).extension().is_some() {
        return None;
    }
    let pathext = if pathext.is_empty() { OsStr::new(".COM;.EXE;.BAT;.CMD") } else { pathext };
    let extensions: Vec<String> = pathext
        .to_string_lossy()
        .split(';')
        .filter(|ext| !ext.is_empty())
        .map(str::to_owned)
        .collect();
    path.to_string_lossy()
        .split(';')
        .filter(|dir| !dir.is_empty())
        .flat_map(|dir| {
            extensions
                .iter()
                .map(move |ext| std::path::Path::new(dir).join(format!("{name}{ext}")))
        })
        .find(|candidate| candidate.is_file())
}

/// The parent variables an MCP server keeps after `env_clear`. `npx` and `uvx` write
/// their cache under `HOME` and temporary files under `TMPDIR`, and a login shell
/// wants `USER`; no key or token is on the list.
#[cfg(any(unix, test))]
pub(super) const UNIX_KEEP_ENVS: [&str; 4] = ["HOME", "USER", "TMPDIR", "LANG"];

/// Keeps those variables in a Unix MCP child: it runs as the user, so it needs the
/// user's home and temp directory, and nothing else from the parent environment.
#[cfg(any(unix, test))]
pub(super) fn keep_unix_env(command: &mut std::process::Command) {
    for name in UNIX_KEEP_ENVS {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

impl StdioSession {
    pub(super) fn spawn(config: &StdioConfig) -> crate::Result<Self> {
        let mut command = Command::new(&config.command);
        command.args(&config.args).env_clear();
        #[cfg(not(windows))]
        {
            crate::platform::apply_extra_env(command.as_std_mut());
            keep_unix_env(command.as_std_mut());
        }
        #[cfg(windows)]
        crate::platform::keep_basics(&mut command);
        let kept = command_path(command.as_std_mut()).map(OsStr::to_os_string);
        let path = child_path(kept.as_deref(), std::env::var_os("PATH"));
        #[cfg(windows)]
        if !config.command.contains(['/', '\\'])
            && let Some(resolved) = resolve_pathext(
                &config.command,
                &path,
                &std::env::var_os("PATHEXT").unwrap_or_default(),
            )
        {
            // CreateProcess only appends `.exe`: `npx` lives on disk as `npx.cmd`.
            command = Command::new(resolved);
            command.args(&config.args).env_clear();
            crate::platform::keep_basics(&mut command);
        }
        command.env("PATH", path);
        command
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::platform::own_group(&mut command);
        let mut child = command
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("could not be started ({:?})", error.kind()))?;
        let group = crate::platform::Group::of(&child).ok_or("could not be started")?;
        let stdin = child.stdin.take().ok_or("could not be started")?;
        let stdout = child.stdout.take().ok_or("could not be started")?;
        let stderr = StderrDrain::start(child.stderr.take().ok_or("missing stderr")?);
        Ok(Self {
            stderr,
            child,
            group,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    pub(super) async fn send(&mut self, message: &str) -> Result<(), &'static str> {
        let mut line = message.to_owned();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| "closed its input")?;
        self.stdin.flush().await.map_err(|_| "closed its input")
    }
}
