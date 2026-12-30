use super::*;

pub(crate) const OUTPUT_LIMIT: usize = 64 * 1024;

pub(crate) const FILE_LIMIT: usize = 256 * 1024;

pub(crate) const SPILL_LIMIT: usize = 4 * 1024 * 1024;

pub(crate) const WRITE_LIMIT: usize = 1024 * 1024;

pub(crate) const SCAN_LIMIT: usize = 50_000;

pub(crate) const DEPTH_LIMIT: usize = 64;

/// grep_search keeps at most this many matching lines from this many files; the rest is
/// summarised instead of failing the call.
pub(crate) const GREP_MAX_LINES: usize = 200;

pub(crate) const GREP_MAX_FILES: usize = 50;

/// A kept grep line is cut after this many characters.
pub(crate) const GREP_LINE_CHARS: usize = 300;

/// Files listed in the per-file match summary at the end of a truncated grep.
pub(crate) const GREP_FILE_SUMMARY: usize = 20;

pub(crate) const GREP_PATH_BYTES: usize = 200;

/// Room left for the summary appended to a truncated grep.
pub(crate) const GREP_FOOTER_RESERVE: usize = OUTPUT_LIMIT / 8;

/// Entries named as examples when the system kept a search from reading some of them.
pub(crate) const UNREADABLE_EXAMPLES: usize = 3;

pub(crate) const MAX_SHELL_TIMEOUT: u64 = 300;

/// Upper bound for `start_seconds`/`end_seconds` media clipping; a longer clip is
/// read in full, so requests must stay a bounded, reviewable window.
pub(crate) const MAX_MEDIA_SECONDS: u64 = 6 * 60 * 60;

/// Default for a command whose class is not known to run long: a listing, a probe,
/// a one-shot script. Builds, test suites, renders and installs have their own
/// default ([`HEAVY_SHELL_TIMEOUT`]); an explicit `timeout_secs` always wins.
pub(crate) const SHELL_TIMEOUT: Duration = Duration::from_secs(30);

/// Default for a command of a class that routinely runs past half a minute (a build,
/// a test suite, a media render, an install, a container build): a 30 s cutoff would
/// kill it mid-work and leave the model to read a timeout as a failure of the task.
pub(crate) const HEAVY_SHELL_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether `command` belongs to a class that routinely runs longer than the short
/// default. Judged on the program name and its subcommand of every `;`/`&&`/`&`/`||`/`|`
/// segment, so `cargo build && ./out`, `lint & cargo build` and `ls && cargo build` are
/// heavy: the
/// slowest segment decides, and a heavy step anywhere in a pipeline needs the room.
pub(crate) fn heavy_shell_command(command: &str) -> bool {
    let segments: Vec<&str> = command.split([';', '\n']).collect();
    segments.iter().any(|segment| {
        segment.split("&&").flat_map(|s| s.split("||")).flat_map(|s| s.split('&')).flat_map(|s| s.split('|')).any(|piece| {
            // `NAME=value cmd` and `env cmd` are wrappers around the program.
            let words: Vec<&str> = piece.split_whitespace().filter(|w| !w.contains('=') || w.starts_with('-')).collect();
            let words: Vec<&str> = match words.first() {
                Some(&"env") => words[1..].iter().filter(|w| !w.starts_with('-')).copied().collect(),
                _ => words,
            };
            let Some(first) = words.first() else { return false };
            let program = first.rsplit(['/', '\\']).next().unwrap_or(first);
            let program = program.strip_suffix(".exe").unwrap_or(program).to_ascii_lowercase();
            let sub = words.get(1).map(|w| w.trim_start_matches('-').to_ascii_lowercase()).unwrap_or_default();
            match program.as_str() {
                "cargo" => !matches!(sub.as_str(), "version" | "v" | "help" | "h"),
                "rustc" | "make" | "cmake" | "ninja" | "meson" | "gradle" | "mvn" | "bazel" | "buck2" | "xcodebuild" | "swift" => true,
                "go" => matches!(sub.as_str(), "test" | "build" | "vet" | "generate" | "mod"),
                "docker" | "podman" | "nerdctl" | "kubectl" | "helm" | "terraform" | "vagrant" => true,
                "ffmpeg" | "ffprobe" | "blender" | "magick" | "convert" | "gmic" | "sox" | "handbrakecli" | "vlc" => true,
                "git" => matches!(sub.as_str(), "clone" | "fetch" | "pull" | "submodule" | "bisect" | "lfs"),
                "pip" | "pip3" | "uv" | "poetry" | "pipenv" | "conda" | "mamba" => true,
                "pytest" | "py.test" | "vitest" | "jest" | "playwright" | "cypress" | "mocha" | "nyc" | "tox" | "nox" => true,
                "python" | "python3" | "py" => matches!(sub.as_str(), "m") && words.get(2).is_some_and(|m| matches!(*m, "pytest" | "tox" | "build" | "pip" | "numpy" | "cython")),
                "npm" | "npx" | "pnpm" | "yarn" | "bun" | "deno" => !matches!(sub.as_str(), "ls" | "list" | "view" | "v" | "info" | "root" | "prefix" | "version"),
                "msbuild" | "xbuild" | "devenv" | "vstest.console" | "nuget" => true,
                "dotnet" => !matches!(sub.as_str(), "" | "version" | "info" | "help" | "h"),
                _ => false,
            }
        })
    })
}

/// The cutoff for one shell call: the model's explicit `timeout_secs` when given,
/// otherwise the class default. Never above `MAX_SHELL_TIMEOUT`.
pub(crate) fn shell_timeout_for(command: &str, requested: Option<u64>) -> Duration {
    match requested {
        Some(secs) => Duration::from_secs(secs.min(MAX_SHELL_TIMEOUT)),
        None if heavy_shell_command(command) => HEAVY_SHELL_TIMEOUT,
        None => SHELL_TIMEOUT,
    }
}

#[derive(Debug)]
pub(crate) struct ShellTimeout;

impl std::fmt::Display for ShellTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("shell timed out")
    }
}

impl std::error::Error for ShellTimeout {}

#[cfg(windows)]
pub(crate) const SHELL_PATH: &str = r"C:\Windows\System32;C:\Windows";

/// `PATH` for a Windows child: the entries of the process's `PATH` that are absolute, then
/// the Node.js and Go directories when they exist. On Unix, `platform::keep_basics_std`
/// builds it.
#[cfg(windows)]
pub(crate) fn build_shell_path() -> std::ffi::OsString {
    let mut parts: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).filter(|d| d.is_absolute()).collect())
        .unwrap_or_default();
    for extra in [r"C:\Program Files\nodejs", r"C:\Program Files\Go\bin"] {
        let pb = std::path::PathBuf::from(extra);
        if pb.is_dir() && !parts.contains(&pb) {
            parts.push(pb);
        }
    }
    std::env::join_paths(parts).unwrap_or_else(|_| std::ffi::OsString::from(SHELL_PATH))
}

pub(crate) fn default_workspace_file_mode(existing: Option<std::fs::Permissions>) -> Option<std::fs::Permissions> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        existing.or_else(|| Some(std::fs::Permissions::from_mode(0o644)))
    }
    #[cfg(not(unix))]
    {
        existing
    }
}

/// Directory names the file tools never list nor descend into; `.lyon-tmp` is where the
/// sessions keep temporary files when the system takes none, so it stays out of the way.
pub(crate) const SKIPPED_NAMES: [&str; 4] = [".git", "target", "node_modules", ".lyon-tmp"];

pub(crate) const COMPLETIONS: usize = 200;

pub(crate) const COMPLETION_PATH: usize = 1024;

pub(crate) const COMPLETION_QUERY: usize = 256;

pub(crate) const WEB_BODY: usize = 512 * 1024; // response bytes

pub(crate) const WEB_URL_LIMIT: usize = 2048;

pub(crate) const WEB_CHARS: (usize, usize) = (1000, 32 * 1024); // max_chars range

pub(crate) const WEB_DEFAULT_CHARS: usize = 8000;

pub(crate) const WEB_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) static SHELL_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);

pub(crate) static FILE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);

/// A directory added to the workspace beyond the main root, reachable as `@alias/...`.
#[derive(Clone, Debug)]
pub(crate) struct ExtraDir {
    pub(crate) alias: String,
    pub(crate) path: PathBuf,
    pub(crate) dir: Arc<Dir>,
}

/// A single file mutation recorded during a turn for `/undo` and `/redo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct Tools {
    #[cfg(unix)]
    pub(crate) pool: shell_pool::Pool,
    pub(crate) root: Arc<Dir>,
    pub(crate) root_path: PathBuf,
    pub(crate) extra: Vec<ExtraDir>,
    pub(crate) skills_roots: Vec<(PathBuf, Arc<Dir>)>,
    pub(crate) linked_agent: bool,
    pub(crate) write: bool,
    pub(crate) shell: bool,
    pub(crate) sandbox: SandboxPolicy,
    pub(crate) web: bool,
    pub(crate) browser: Arc<crate::browser::Browser>,
    /// The session the temporary directory below the workspace is named for; `with_session`
    /// sets it, otherwise the id is this process's own.
    pub(crate) session: String,
    pub(crate) spill_capture: bool,
    pub(crate) session_tmp: Arc<std::sync::OnceLock<Option<SessionTmp>>>,
    /// Test-only: the stub directory put in front of the shell's `PATH` (`with_shell_path`).
    #[cfg(test)]
    pub(crate) shell_path: Option<PathBuf>,
    /// The host approval gate for sensitive desktop actions; `None` (no attached
    /// terminal, a subagent) means nothing can be approved and nothing sensitive runs.
    pub(crate) approvals: Option<mpsc::Sender<crate::engine::Approval>>,
}

/// A session's temporary directory below the workspace: `<workspace>/.lyon-tmp/<session>`,
/// created up front and removed on drop.
#[derive(Debug)]
pub(crate) struct SessionTmp {
    pub(crate) workspace: PathBuf,
    pub(crate) session: String,
}

impl SessionTmp {
    /// Whether the system offers a temporary directory at all.
    #[cfg(unix)]
    pub(crate) fn system_takes_files() -> bool {
        platform::writable_tmp(std::env::var_os("TMPDIR").as_deref()).is_some()
    }

    #[cfg(windows)]
    pub(crate) fn system_takes_files() -> bool {
        true
    }

    /// Creates `<workspace>/.lyon-tmp/<session>`.
    pub(crate) fn create(workspace: &Path, session: &str) -> crate::Result<Self> {
        platform::create_session_tmp(workspace, session)?;
        Ok(Self {
            workspace: workspace.to_owned(),
            session: session.to_owned(),
        })
    }

    pub(crate) fn dir(&self) -> PathBuf {
        platform::session_tmp_dir(&self.workspace, &self.session)
    }
}

impl Drop for SessionTmp {
    fn drop(&mut self) {
        platform::cleanup_session_tmp(&self.workspace, &self.session);
    }
}

/// How a `grep_search` query is matched against each line: as a regular expression when
/// the model left regex on and the query compiles, otherwise as literal text.
pub(crate) enum Matcher {
    Regex(regex::Regex),
    Literal {
        needle: String,
        case_insensitive: bool,
    },
}

impl Matcher {
    pub(crate) fn new(query: &str, regex_enabled: bool, case_insensitive: bool) -> Self {
        if regex_enabled {
            // A query that does not compile (or is too large to compile) falls back to
            // a literal search instead of failing the whole tool call.
            if let Ok(regex) = regex::RegexBuilder::new(query)
                .case_insensitive(case_insensitive)
                .build()
            {
                return Self::Regex(regex);
            }
        }
        Self::Literal {
            needle: if case_insensitive {
                query.to_lowercase()
            } else {
                query.to_owned()
            },
            case_insensitive,
        }
    }

    pub(crate) fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Regex(regex) => regex.is_match(line),
            Self::Literal {
                needle,
                case_insensitive,
            } => {
                if *case_insensitive {
                    line.to_lowercase().contains(needle)
                } else {
                    line.contains(needle.as_str())
                }
            }
        }
    }
}

pub(crate) struct DesktopCancelGuard {
    pub(crate) cancel: crate::desktop::DesktopCancel,
}

impl Drop for DesktopCancelGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(crate) fn run_desktop_job<T>(
    cancel: crate::desktop::DesktopCancel,
    job: impl FnOnce(crate::desktop::DesktopCancel) -> crate::Result<T>,
) -> crate::Result<T> {
    cancel.check()?;
    job(cancel)
}

pub(crate) async fn run_desktop_blocking<T>(
    job: impl FnOnce(crate::desktop::DesktopCancel) -> crate::Result<T> + Send + 'static,
) -> crate::Result<T>
where
    T: Send + 'static,
{
    let cancel = crate::desktop::DesktopCancel::new();
    let guard = DesktopCancelGuard {
        cancel: cancel.clone(),
    };
    let outcome = tokio::task::spawn_blocking(move || run_desktop_job(cancel, job)).await?;
    drop(guard);
    outcome
}

/// No host is attached to approve a sensitive desktop action (detached run,
/// subagent, or a display that never installed the approval channel).
pub(crate) const DESKTOP_NO_REVIEWER: &str = "desktop action not executed: sensitive desktop actions need approval from the host terminal, which is not attached here; do not retry";

/// The host denied the approval prompt.
pub(crate) const DESKTOP_DENIED: &str = "desktop action not executed: denied by the host approval gate; do not retry";

/// The host dismissed (cancelled) the prompt without deciding.
pub(crate) const DESKTOP_CANCELLED: &str = "desktop action not executed: the approval prompt was cancelled; do not retry unless the host asks for it";

#[cfg(test)]
mod heavy_command_tests {
    use super::heavy_shell_command as heavy;

    #[test]
    fn heavy_command_single_ampersand_and_windows_toolchains() {
        for command in ["cargo build", "ls & cargo build", "lint & cargo test & echo done", "cargo build 2>&1", "msbuild App.sln", "dotnet build", "dotnet test"] {
            assert!(heavy(command), "{command}");
        }
        for command in ["ls", "echo hi & echo there", "dotnet --version", "dotnet --info", "npm ls", "cargo version"] {
            assert!(!heavy(command), "{command}");
        }
    }
}
