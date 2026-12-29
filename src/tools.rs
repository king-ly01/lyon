pub(crate) mod multimodal;
mod office_write;
mod patch;
mod search;
mod semantic;
mod symbol_index;
#[cfg(unix)]
mod shell_pool;
use crate::platform::{self, Dir};
use crate::sandbox::SandboxPolicy;
use futures_util::StreamExt;
use reqwest::{Client, Url, redirect::Policy};
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

#[cfg(unix)]
use {
    crate::platform::{dir_flags, file_flags, is_link_or_gone},
    rustix::{
        fs::{Mode, openat},
        io::Errno,
    },
    std::os::unix::fs::MetadataExt,
};

const OUTPUT_LIMIT: usize = 64 * 1024;
const FILE_LIMIT: usize = 256 * 1024;
const SPILL_LIMIT: usize = 4 * 1024 * 1024;
const WRITE_LIMIT: usize = 1024 * 1024;
const SCAN_LIMIT: usize = 50_000;
const DEPTH_LIMIT: usize = 64;
/// grep_search keeps at most this many matching lines from this many files; the rest is
/// summarised instead of failing the call.
const GREP_MAX_LINES: usize = 200;
const GREP_MAX_FILES: usize = 50;
/// A kept grep line is cut after this many characters.
const GREP_LINE_CHARS: usize = 300;
/// Files listed in the per-file match summary at the end of a truncated grep.
const GREP_FILE_SUMMARY: usize = 20;
const GREP_PATH_BYTES: usize = 200;
/// Room left for the summary appended to a truncated grep.
const GREP_FOOTER_RESERVE: usize = OUTPUT_LIMIT / 8;
/// Entries named as examples when the system kept a search from reading some of them.
const UNREADABLE_EXAMPLES: usize = 3;
const MAX_SHELL_TIMEOUT: u64 = 300;
/// Upper bound for `start_seconds`/`end_seconds` media clipping; a longer clip is
/// read in full, so requests must stay a bounded, reviewable window.
pub(crate) const MAX_MEDIA_SECONDS: u64 = 6 * 60 * 60;
/// Default for a command whose class is not known to run long: a listing, a probe,
/// a one-shot script. Builds, test suites, renders and installs have their own
/// default ([`HEAVY_SHELL_TIMEOUT`]); an explicit `timeout_secs` always wins.
const SHELL_TIMEOUT: Duration = Duration::from_secs(30);
/// Default for a command of a class that routinely runs past half a minute (a build,
/// a test suite, a media render, an install, a container build): a 30 s cutoff would
/// kill it mid-work and leave the model to read a timeout as a failure of the task.
const HEAVY_SHELL_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether `command` belongs to a class that routinely runs longer than the short
/// default. Judged on the program name and its subcommand of every `;`/`&&`/`||`/`|`
/// segment, so `cargo build && ./out` is heavy and `ls && cargo build` is too: the
/// slowest segment decides, and a heavy step anywhere in a pipeline needs the room.
fn heavy_shell_command(command: &str) -> bool {
    let segments: Vec<&str> = command.split([';', '\n']).collect();
    segments.iter().any(|segment| {
        segment.split("&&").flat_map(|s| s.split("||")).flat_map(|s| s.split('|')).any(|piece| {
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
                _ => false,
            }
        })
    })
}

/// The cutoff for one shell call: the model's explicit `timeout_secs` when given,
/// otherwise the class default. Never above `MAX_SHELL_TIMEOUT`.
fn shell_timeout_for(command: &str, requested: Option<u64>) -> Duration {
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
const SHELL_PATH: &str = r"C:\Windows\System32;C:\Windows";

/// `PATH` for a Windows child: the entries of the process's `PATH` that are absolute, then
/// the Node.js and Go directories when they exist. On Unix, `platform::keep_basics_std`
/// builds it.
#[cfg(windows)]
fn build_shell_path() -> std::ffi::OsString {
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

fn default_workspace_file_mode(existing: Option<std::fs::Permissions>) -> Option<std::fs::Permissions> {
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
const SKIPPED_NAMES: [&str; 4] = [".git", "target", "node_modules", ".lyon-tmp"];
const COMPLETIONS: usize = 200;
const COMPLETION_PATH: usize = 1024;
const COMPLETION_QUERY: usize = 256;
const WEB_BODY: usize = 512 * 1024; // response bytes
const WEB_URL_LIMIT: usize = 2048;
const WEB_CHARS: (usize, usize) = (1000, 32 * 1024); // max_chars range
const WEB_DEFAULT_CHARS: usize = 8000;
const WEB_TIMEOUT: Duration = Duration::from_secs(15);
static SHELL_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);
static FILE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);

/// A directory added to the workspace beyond the main root, reachable as `@alias/...`.
#[derive(Clone, Debug)]
struct ExtraDir {
    alias: String,
    path: PathBuf,
    dir: Arc<Dir>,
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
    pool: shell_pool::Pool,
    root: Arc<Dir>,
    root_path: PathBuf,
    extra: Vec<ExtraDir>,
    skills_roots: Vec<(PathBuf, Arc<Dir>)>,
    linked_agent: bool,
    write: bool,
    shell: bool,
    sandbox: SandboxPolicy,
    web: bool,
    browser: Arc<crate::browser::Browser>,
    /// The session the temporary directory below the workspace is named for; `with_session`
    /// sets it, otherwise the id is this process's own.
    session: String,
    spill_capture: bool,
    session_tmp: Arc<std::sync::OnceLock<Option<SessionTmp>>>,
    /// Test-only: the stub directory put in front of the shell's `PATH` (`with_shell_path`).
    #[cfg(test)]
    shell_path: Option<PathBuf>,
    /// The host approval gate for sensitive desktop actions; `None` (no attached
    /// terminal, a subagent) means nothing can be approved and nothing sensitive runs.
    approvals: Option<mpsc::Sender<crate::engine::Approval>>,
}

/// A session's temporary directory below the workspace: `<workspace>/.lyon-tmp/<session>`,
/// created up front and removed on drop.
#[derive(Debug)]
struct SessionTmp {
    workspace: PathBuf,
    session: String,
}

impl SessionTmp {
    /// Whether the system offers a temporary directory at all.
    #[cfg(unix)]
    fn system_takes_files() -> bool {
        platform::writable_tmp(std::env::var_os("TMPDIR").as_deref()).is_some()
    }

    #[cfg(windows)]
    fn system_takes_files() -> bool {
        true
    }

    /// Creates `<workspace>/.lyon-tmp/<session>`.
    fn create(workspace: &Path, session: &str) -> crate::Result<Self> {
        platform::create_session_tmp(workspace, session)?;
        Ok(Self {
            workspace: workspace.to_owned(),
            session: session.to_owned(),
        })
    }

    fn dir(&self) -> PathBuf {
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
enum Matcher {
    Regex(regex::Regex),
    Literal {
        needle: String,
        case_insensitive: bool,
    },
}

impl Matcher {
    fn new(query: &str, regex_enabled: bool, case_insensitive: bool) -> Self {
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

    fn is_match(&self, line: &str) -> bool {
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

struct DesktopCancelGuard {
    cancel: crate::desktop::DesktopCancel,
}

impl Drop for DesktopCancelGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn run_desktop_job<T>(
    cancel: crate::desktop::DesktopCancel,
    job: impl FnOnce(crate::desktop::DesktopCancel) -> crate::Result<T>,
) -> crate::Result<T> {
    cancel.check()?;
    job(cancel)
}

async fn run_desktop_blocking<T>(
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
const DESKTOP_NO_REVIEWER: &str = "desktop action not executed: sensitive desktop actions need approval from the host terminal, which is not attached here; do not retry";
/// The host denied the approval prompt.
const DESKTOP_DENIED: &str = "desktop action not executed: denied by the host approval gate; do not retry";
/// The host dismissed (cancelled) the prompt without deciding.
const DESKTOP_CANCELLED: &str = "desktop action not executed: the approval prompt was cancelled; do not retry unless the host asks for it";

impl Tools {
    pub(crate) fn for_agent(root: &Path, shell: bool) -> crate::Result<Self> {
        Ok(Self {
            linked_agent: true,
            ..Self::new(root, true, shell)?
        })
    }
    /// A verifier-style child: read plus a permitted shell, never write, web or MCP.
    /// The engine only builds this once the parent approved the child's shell, so the
    /// session's own `--allow-shell` flag must not silently take it away again.
    pub(crate) fn with_read_and_shell(&self) -> Self {
        Self {
            linked_agent: true,
            write: false,
            shell: true,
            web: false,
            ..self.clone()
        }
    }
    pub(crate) fn authorized(&self) -> Self {
        Self {
            write: true,
            shell: true,
            web: true,
            ..self.clone()
        }
    }

    pub fn new(root: &Path, write: bool, shell: bool) -> crate::Result<Self> {
        let root_path = root.canonicalize()?;
        Self::from_absolute(root_path, write, shell)
    }

    pub(crate) fn from_absolute(root_path: PathBuf, write: bool, shell: bool) -> crate::Result<Self> {
        let dir = Dir::open_absolute(&root_path)?;
        let skills_roots = open_skills_roots(crate::context::global_skill_dirs());
        let session = format!("p{}-{}", std::process::id(), platform::serial());
        Ok(Self {
            #[cfg(unix)]
            pool: Arc::default(),
            spill_capture: false,
            session_tmp: Arc::default(),
            #[cfg(test)]
            shell_path: None,
            root: Arc::new(dir),
            root_path,
            extra: Vec::new(),
            skills_roots,
            linked_agent: false,
            write,
            shell,
            sandbox: SandboxPolicy::default(),
            web: false,
            browser: Arc::new(crate::browser::Browser::new()),
            session,
            approvals: None,
        })
    }

    /// Routes sensitive desktop actions (`RiskLevel::Confirm`) to the host approval
    /// gate. Without a gate nothing sensitive can run; the model cannot approve it.
    pub(crate) fn with_approvals(mut self, approvals: mpsc::Sender<crate::engine::Approval>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    /// The gate's decision for one desktop call: `Ok(true)` runs it as approved,
    /// `Ok(false)` returns the not-executed notice (the classifier reports it as
    /// sensitive and the host allowed it only in the reflex path), and `Err` refuses.
    async fn desktop_gate(&self, name: &str, args: &Value) -> crate::Result<bool> {
        let (action, target) = match name {
            "desktop_act" | "desktop_action" => (
                args["action"].as_str().unwrap_or(""),
                args["target"].as_str().unwrap_or(""),
            ),
            "desktop_reflex" => ("", args["command"].as_str().unwrap_or("")),
            _ => return Ok(false),
        };
        let Some((action, target)) =
            crate::desktop::sensitive_desktop_action(name, action, target)
        else {
            return Ok(false);
        };
        let Some(approvals) = &self.approvals else {
            return Err(DESKTOP_NO_REVIEWER.into());
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let class = "desktop";
        let summary = format!("desktop {action}: {target}");
        approvals
            .send(crate::engine::Approval::desktop(tx, name, &args.to_string(), class, summary))
            .await
            .map_err(|_| DESKTOP_NO_REVIEWER.to_owned())?;
        match rx.await {
            Ok((crate::engine::Decision::Once, _)) => Ok(true),
            Ok(_) => Err(DESKTOP_DENIED.into()),
            Err(_) => Err(DESKTOP_CANCELLED.into()),
        }
    }

    /// Names the session the temporary directory below the workspace is for, so the
    /// engine can remove it with `platform::cleanup_session_tmp` at the end of a run.
    /// Call before the first shell command.
    pub fn with_session(mut self, session: &str) -> Self {
        self.session = session.to_owned();
        self.spill_capture = true;
        self.session_tmp = Arc::default();
        self
    }

    pub(crate) fn session_tmp(&self) -> Option<PathBuf> {
        self.session_tmp.get()?.as_ref().map(SessionTmp::dir)
    }

    #[cfg(test)]
    pub(crate) fn with_skills_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.skills_roots = open_skills_roots(roots);
        self
    }

    /// The scripts the real executor ran since the last `clear_shell_transcript`, in order.
    #[cfg(test)]
    pub(crate) fn shell_transcript() -> &'static std::sync::Mutex<Vec<String>> {
        static TRANSCRIPT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        &TRANSCRIPT
    }

    #[cfg(test)]
    pub(crate) fn clear_shell_transcript() {
        Self::shell_transcript().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    /// Puts `stub` in front of the executor's `PATH`: the instrumented executor. Whatever
    /// executable a test names, only a stub planted in this directory can run.
    #[cfg(test)]
    pub(crate) fn with_shell_path(mut self, stub: PathBuf) -> Self {
        self.shell_path = Some(stub);
        self
    }

    /// Adds a directory the file tools may reach as `@alias/...` or by absolute path. The
    /// path is taken relative to the process cwd; its last component must be a real directory
    /// (never a symlink), and the descriptor is opened through a `NOFOLLOW` chain from `/`.
    pub fn with_dir(mut self, path: &Path) -> crate::Result<Self> {
        let meta =
            std::fs::symlink_metadata(path).map_err(|_| "附加目录不存在或不是目录".to_owned())?;
        if meta.file_type().is_symlink() {
            return Err("附加目录不能是符号链接".into());
        }
        if !meta.is_dir() {
            return Err("附加目录不存在或不是目录".into());
        }
        let path = path
            .canonicalize()
            .map_err(|_| "附加目录不存在或不是目录".to_owned())?;
        let alias = path
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| !name.is_empty())
            .ok_or("附加目录名无效")?;
        if self.root_path == path || self.extra.iter().any(|extra| extra.path == path) {
            return Err("目录已在工作区中".into());
        }
        if self.extra.iter().any(|extra| extra.alias == alias) {
            return Err(format!("工作区别名冲突：@{alias}").into());
        }
        let dir = Arc::new(platform::open_absolute_dir(&path)?);
        self.extra.push(ExtraDir {
            alias: alias.to_owned(),
            path,
            dir,
        });
        Ok(self)
    }

    pub(crate) fn without_extra(mut self, alias: Option<&str>) -> crate::Result<Self> {
        if let Some(alias) = alias {
            let index = self.extra.iter().position(|dir| dir.alias == alias)
                .ok_or("未找到附加目录别名")?;
            self.extra.remove(index);
        } else {
            self.extra.clear();
        }
        Ok(self)
    }

    /// The added directories as `(alias, canonical path)`, in the order they were added.
    pub fn extra_dirs(&self) -> Vec<(String, PathBuf)> {
        self.extra
            .iter()
            .map(|extra| (extra.alias.clone(), extra.path.clone()))
            .collect()
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// The entries of the workspace root by name, each with whether it is a directory
    /// itself (a link to one is not), read through the root's descriptor in directory
    /// order.
    pub(crate) fn root_entries(&self) -> std::io::Result<Vec<(String, bool)>> {
        let mut entries = Vec::new();
        for name in self.root.entry_names()? {
            #[cfg(unix)]
            let is_dir = self.root.child_os(&name).is_ok();
            #[cfg(windows)]
            let is_dir = self.root.child(&name.to_string_lossy()).is_ok();
            entries.push((platform::printable_name(&name), is_dir));
        }
        Ok(entries)
    }

    pub fn with_sandbox(mut self, policy: SandboxPolicy) -> Self {
        self.sandbox = policy;
        self
    }

    /// The policy every shell built by this `Tools` runs under, including a one-shot
    /// unsandboxed grant. A caller that starts a process from it must confine the
    /// process to this policy and never to one recomputed from the session.
    pub(crate) fn sandbox(&self) -> SandboxPolicy {
        self.sandbox
    }

    pub fn with_web(mut self, web: bool) -> Self {
        self.web = web;
        self
    }

    pub fn can_write(&self) -> bool {
        self.write
    }

    pub fn can_shell(&self) -> bool {
        self.shell
    }

    pub fn can_web(&self) -> bool {
        self.web
    }

    pub fn definitions(&self) -> Vec<Value> {
        let mut specs = vec![
            (
                "read_file",
                if self.spill_capture {
                    "Read Office/ODF, XLSX (sheet_index, visible_cells A1:D20, content_layers data/formulas; formulas read back with their cached value or an explicit uncached marker), PDF (page_text/page_image), media (frames 1-6, bounded start_seconds/end_seconds clipping), or a UTF-8 file within the opted-in root, optionally by inclusive 1-based start_line/end_line or full=true. Lines are numbered N: content. Large results include anchors and a read_tool_output reference when available. Local PNG/JPEG/WebP/GIF images up to 4 MiB are attached directly."
                } else {
                    "Read Office/ODF, XLSX (sheet_index, visible_cells A1:D20, content_layers data/formulas), PDF (page_text/page_image), media (frames 1-6), or a UTF-8 text file within the opted-in root (256 KiB maximum, optional 1-based inclusive start_line/end_line), or view a local image (.png/.jpg/.jpeg/.webp/.gif, up to 4 MiB) directly. Text is returned as `line_number: content`, one line per line, so edit targets and follow-up ranges can quote the same numbers. Without a range, a file longer than 400 lines answers with an outline instead of the full text: the total line count, the first 60 lines and up to 200 declaration or heading lines (fn, struct, impl, class, function, def, export, ## ...) with their numbers. Then read just the part you need with start_line/end_line; pass full=true for the whole file."
                },
                json!({"path":{"type":"string"},"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1},"full":{"type":"boolean"},"sheet_index":{"type":"integer","minimum":1},"visible_cells":{"type":"string"},"start_page":{"type":"integer","minimum":1},"end_page":{"type":"integer","minimum":1},"start_seconds":{"type":"integer","minimum":0,"maximum":21600},"end_seconds":{"type":"integer","minimum":0,"maximum":21600},"frames":{"type":"integer","minimum":1,"maximum":6},"content_layers":{"type":"array","items":{"type":"string","enum":["data","formulas","page_text","page_image","frames"]}}}),
                json!(["path"]),
            ),
            (
                "view_image",
                "Inspect a local PNG, JPEG, WebP or GIF image (up to 4 MiB) within the opted-in root. Use for rendered screenshots, not text files.",
                json!({"path":{"type":"string"}}),
                json!(["path"]),
            ),
            (
                "list_dir",
                "List a directory within the opted-in root. Use '.' for the root.",
                json!({"path":{"type":"string"}}),
                json!(["path"]),
            ),
            (
                "find_files",
                "List files within the root that match pattern, sorted. A pattern containing * or ? is a glob where * and ? stay within one name and ** spans directories; any other pattern is a substring. A pattern with / is matched against the root-relative path, otherwise against the file name. Skips .git, target, node_modules and links.",
                json!({"pattern":{"type":"string"}}),
                json!(["pattern"]),
            ),
            (
                "grep_search",
                "Search file contents within the root for query and return matching lines as path:line: content. The query is a regular expression when it compiles as one, otherwise it is matched literally; regex: false forces a literal search. symbol: true treats query as a single identifier and lists likely declarations before references (40 each, lexical). semantic: true opts into a workspace-authorized .lyon/lsp.json provider and verifies locations against source, explicitly labeling lexical fallback when unavailable. Optional path limits the search to a directory or file; case_insensitive defaults to false. Skips .git, target, node_modules, links and binary files.",
                json!({"query":{"type":"string"},"path":{"type":"string"},"case_insensitive":{"type":"boolean"},"regex":{"type":"boolean"},"symbol":{"type":"boolean"},"semantic":{"type":"boolean"}}),
                json!(["query"]),
            ),
        ];
        specs.push((
            "load_skill",
            "Read a complete SKILL.md by skill name.",
            json!({"name":{"type":"string"}}),
            json!(["name"]),
        ));
        specs.push(("code_definition", "Go to symbol definition via lazy LSP (0-based line/character).", json!({"path":{"type":"string"},"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0}}), json!(["path"])));
        specs.push(("code_references", "Find symbol references via lazy LSP (0-based line/character).", json!({"path":{"type":"string"},"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0},"include_declarations":{"type":"boolean"}}), json!(["path"])));
        specs.push(("code_symbols", "List document or workspace symbols via lazy LSP.", json!({"path":{"type":"string"},"query":{"type":"string"}}), json!(["path"])));
        specs.push(("code_hover", "Get symbol hover type/docs via lazy LSP (0-based line/character).", json!({"path":{"type":"string"},"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0}}), json!(["path"])));
        specs.push(("code_diagnostics", "Fetch LSP diagnostics for a file within <=300ms budget.", json!({"path":{"type":"string"},"diagnostics_budget_ms":{"type":"integer","minimum":1,"maximum":300}}), json!(["path"])));
        specs.push(("repo_map", "Generate PageRank RepoMap (tail-injected, KV-cache safe).", json!({"token_budget":{"type":"integer","minimum":64,"maximum":8192},"focus_paths":{"type":"array","items":{"type":"string"}},"exclude_globs":{"type":"array","items":{"type":"string"}}}), json!([])));
        if self.web {
            specs.push(("web_search", "Search the public web. For official sources use site:domain plus keywords; checks same-host homepage links first.",json!({"query":{"type":"string"},"max_results":{"type":"integer","minimum":1,"maximum":10,"default":5}}),json!(["query"])));
            specs.push((
                "web_fetch",
                "Fetch a public HTTPS page and return its visible text; HTML is stripped to text. Intranet, loopback, private and link-local addresses are refused. Optional max_chars from 1000 to 32768 (default 8000).",
                json!({"url":{"type":"string"},"max_chars":{"type":"integer","minimum":1000,"maximum":32768,"default":WEB_DEFAULT_CHARS}}),
                json!(["url"]),
            ));
            specs.push((
                "browser",
                "Control a stateful headless Chromium browser via CDP. Actions: navigate (url), text (optional selector), click (selector), type (selector, text), eval (js), screenshot (optional path, default screenshot.png).",
                json!({
                    "action": {"type": "string", "enum": ["navigate", "text", "click", "type", "eval", "screenshot"]},
                    "url": {"type": "string"},
                    "selector": {"type": "string"},
                    "text": {"type": "string"},
                    "js": {"type": "string"},
                    "path": {"type": "string"}
                }),
                json!(["action"]),
            ));
        }
        if self.write {
            specs.push(("apply_patch", "Apply a workspace patch enclosed in *** Begin Patch and *** End Patch. Use *** Add File:, *** Update File: with @@ hunks, or *** Delete File: and relative paths. Prefix lines with +, - or space. Each resulting file is limited to 1 MiB.",json!({"patch":{"type":"string"}}),json!(["patch"])));
            specs.push(("office_create", "Write native Office: docx title, sections [{type: heading|paragraph|callout,text,level?},{type:bullets,items},{type:table,headers,rows}]; xlsx sheets [{name,rows}] (strings starting with = are formulas); pptx slides [{title,subtitle?,bullets?,table?:{headers,rows},notes?}].",
                json!({"path":{"type":"string"},"format":{"type":"string","enum":["docx","xlsx","pptx"]},"title":{"type":"string"},"sections":{"type":"array","items":{"type":"object"}},"sheets":{"type":"array","items":{"type":"object"}},"slides":{"type":"array","items":{"type":"object"}}}),json!(["path","format"])));
            specs.push((
                "write_file",
                "Atomically write a UTF-8 file within the root (1 MiB maximum). Missing directories along the path are created. A .ps1 with non-ASCII text gets a UTF-8 BOM so Windows PowerShell 5.1 reads it correctly.",
                json!({"path":{"type":"string"},"content":{"type":"string"}}),
                json!(["path","content"]),
            ));
            specs.push((
                "edit_file",
                "Replace text in an existing UTF-8 file within the root. Give either target and replacement, or edits, an array of {target, replacement} objects. Targets are matched exactly, applied in order, and each must occur exactly once; nothing is written unless every edit succeeds. A target that is unique once whitespace is normalized is applied anyway and the result says so; otherwise the error quotes the closest passages with line numbers and what differs. Optional start_line/end_line (1-based, inclusive; end_line defaults to start_line) replace those whole lines with replacement instead of searching, so target may be left out; with target, the range must hold exactly that text. A line range cannot be combined with edits. Permissions are kept. The resulting file is limited to 1 MiB.",
                json!({"path":{"type":"string"},"target":{"type":"string"},"replacement":{"type":"string"},"edits":{"type":"array","items":{"type":"object","properties":{"target":{"type":"string"},"replacement":{"type":"string"}},"required":["target","replacement"],"additionalProperties":false}},"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}}),
                json!(["path"]),
            ));
            specs.push((
                "ast_edit",
                "Symbol-level atomic edit (op: replace|remove|insert_before|insert_after|rename) with 0-based UTF-16 range and post-edit diagnostics.",
                json!({"path":{"type":"string"},"op":{"type":"string","enum":["replace","remove","insert_before","insert_after","rename"]},"start_line":{"type":"integer","minimum":0},"start_character":{"type":"integer","minimum":0},"end_line":{"type":"integer","minimum":0},"end_character":{"type":"integer","minimum":0},"new_text":{"type":"string"},"new_name":{"type":"string"},"node_kind":{"type":"string"},"expected_text":{"type":"string"}}),
                json!(["path","op"]),
            ));
        }
        let shell_description = format!(
            "Run a shell command with root as working directory. No inherited environment. Optional timeout_secs from 1 to 300; the default is 30 for a short command and 120 for builds, test suites, renders, installs and containers (cargo, npm/pnpm, pytest, go test, docker, ffmpeg, blender, git clone, pip, make, ...). Bounded output. Set background=true to start it as a managed background task.{}",
            platform::shell_note()
        );
        if self.shell {
            specs.push((
                "shell",
                &shell_description,
                json!({"command":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1,"maximum":300,"default":30},"background":{"type":"boolean","default":false,"description":"Start the command as a managed background task (same as background_run)."}}),
                json!(["command"]),
            ));
            specs.push((
                "desktop_windows",
                "List visible desktop windows (index, process, title, active state) across Windows/macOS/Linux.",
                json!({}),
                json!([]),
            ));
            specs.push((
                "desktop_observe",
                "Observe current desktop state with change-gated SHA-256 frame hashing (active window, visible windows, UI summary, optional screenshot path).",
                json!({"include_image":{"type":"boolean","default":false}}),
                json!([]),
            ));
            specs.push((
                "desktop_act",
                "Execute a desktop reflex/control action through Lyon AutoSafe risk gate. Safe actions (page_down, page_up, zoom_in, zoom_out, reload, next_tab, prev_tab, back, find, focus, open_app, save_note) run immediately; sensitive actions (click, type, key_raw, unknown) are held for the host approval gate, which decides allow / deny / cancel — the model cannot approve them.",
                json!({
                    "action": {"type": "string"},
                    "target": {"type": "string"}
                }),
                json!(["action"]),
            ));
            specs.push((
                "desktop_reflex",
                "Execute a natural-language desktop reflex command (e.g. '下一页', '切到 Chrome', '记一下 ...', '看看屏幕') through Lyon AutoSafe risk gate. Matched safe reflexes run immediately; anything else is held for the host approval gate.",
                json!({
                    "command": {"type": "string"}
                }),
                json!(["command"]),
            ));
        }
        specs.into_iter().map(|(name, description, properties, required)| {
            json!({"type":"function", "function":{"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}})
        }).collect()
    }

    pub async fn call(&self, name: &str, args: &str) -> crate::Result<String> {
        self.call_recording(name, args).await.map(|(out, _)| out)
    }

    pub async fn call_recording(
        &self,
        name: &str,
        args: &str,
    ) -> crate::Result<(String, Vec<FileChange>)> {
        let allowed = match name {
            "read_file" | "view_image" | "list_dir" | "find_files" | "grep_search" | "load_skill"
            | "code_definition" | "code_references" | "code_symbols" | "code_hover"
            | "code_diagnostics" | "repo_map" => true,
            "office_create" | "write_file" | "edit_file" | "apply_patch" | "ast_edit" => self.write,
            "shell" | "desktop_windows" | "desktop_observe" | "desktop_act" | "desktop_action" | "desktop_reflex" => self.shell,
            "web_fetch" | "web_search" | "browser" => self.web,
            _ => return Err("unknown tool".into()),
        };
        if !allowed {
            return Err("tool permission denied".into());
        }
        let args: Value = serde_json::from_str(args)?;
        let object = args.as_object().ok_or("arguments must be an object")?;
        validate(name, object)?;
        if name == "web_search" {
            return Ok((self.web_search(&args).await?, Vec::new()));
        }
        if name == "web_fetch" {
            return Ok((self.web_fetch(&args).await?, Vec::new()));
        }
        if name == "browser" {
            return Ok((self.browser_call(&args).await?, Vec::new()));
        }
        if matches!(
            name,
            "code_definition"
                | "code_references"
                | "code_symbols"
                | "code_hover"
                | "code_diagnostics"
                | "repo_map"
                | "ast_edit"
        ) {
            return crate::codeintel::run_codeintel_tool(self.root_path(), name, &args).await;
        }
        if matches!(
            name,
            "desktop_windows" | "desktop_observe" | "desktop_act" | "desktop_action" | "desktop_reflex"
        ) {
            let name = name.to_owned();
            let args = args.clone();
            // The risk is settled by the classifier and, for sensitive actions, by the
            // host. A `confirmed` argument from the model is not a parameter of either
            // tool and so never reaches this point.
            let approved = self.desktop_gate(name.as_str(), &args).await?;
            let out = run_desktop_blocking(move |cancel| -> crate::Result<String> {
                match name.as_str() {
                    "desktop_windows" => {
                        cancel.check()?;
                        let wins = crate::desktop::list_windows_cancellable(&cancel);
                        cancel.check()?;
                        Ok(serde_json::to_string_pretty(&wins)?)
                    }
                    "desktop_observe" => {
                        let include_img = args["include_image"].as_bool().unwrap_or(false);
                        let obs = crate::desktop::observe_screen_cancellable(include_img, &cancel);
                        cancel.check()?;
                        Ok(serde_json::to_string_pretty(&obs)?)
                    }
                    "desktop_act" | "desktop_action" => {
                        let action = args["action"].as_str().unwrap_or("");
                        let target = args["target"].as_str().unwrap_or("");
                        let out = crate::desktop::run_tool_action_cancellable(
                            action, target, approved, &cancel,
                        )?;
                        Ok(serde_json::to_string_pretty(&out)?)
                    }
                    "desktop_reflex" => {
                        let command = args["command"].as_str().unwrap_or("");
                        let out = crate::desktop::run_reflex_command_cancellable(
                            command, approved, &cancel,
                        )?;
                        Ok(serde_json::to_string_pretty(&out)?)
                    }
                    _ => unreachable!(),
                }
            })
            .await?;
            return Ok((out, Vec::new()));
        }
        if name == "shell" {
            let _permit = SHELL_SLOTS.acquire().await?;
            let timeout = shell_timeout_for(args["command"].as_str().unwrap_or(""), args["timeout_secs"].as_u64());
            return Ok((
                self.run_shell(args["command"].as_str().unwrap(), timeout)
                    .await?,
                Vec::new(),
            ));
        }
        let permit = FILE_SLOTS.acquire().await?;
        let is_edit = matches!(name, "write_file" | "edit_file" | "apply_patch");
        let (mut out, changes) = if matches!(
            name,
            "office_create" | "write_file" | "edit_file" | "apply_patch"
        ) && tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(|| self.file_call_recording(name, &args))?
        } else {
            let this = self.clone();
            let name_owned = name.to_owned();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                this.file_call_recording(&name_owned, &args)
            })
            .await??
        };
        if is_edit
            && let Some(diag_note) =
                crate::codeintel::post_edit_diagnostics_note(self.root_path(), &changes).await
            {
                out.push_str(&diag_note);
            }
        Ok((out, changes))
    }

    pub(super) fn normalize_path(&self, path: &str) -> crate::Result<String> {
        let (_, parts, prefix) = self.locate(path, false)?;
        let joined = parts.join("/");
        Ok(format!("{prefix}{joined}"))
    }

    // Undo and redo only own bytes observed at the checkpoint. Compare under
    // the same directory lock used for replacement, including on partial retry.
    pub(crate) fn restore_file_state(
        &self, path: &str, expected: Option<&[u8]>, target: Option<&[u8]>, retry_absent: bool,
    ) -> crate::Result<()> {
        let (dir, name) = match self.parent(path, target.is_some() && (expected.is_none() || retry_absent), false) {
            Ok(pair) => pair,
            Err(e) if target.is_none() && platform::refusal(e.as_ref()) == Some(platform::Refusal::Missing) => return Ok(()),
            Err(e) => return Err(e),
        };
        let _lock = dir.lock()?;
        let mut mode = None;
        let current = if let Some((file, old_mode)) = dir.open_file(&name)? {
            mode = Some(old_mode);
            let limit = expected.map_or(0, |x| x.len()).max(target.map_or(0, |x| x.len()));
            let mut data = Vec::new();
            file.take(limit as u64 + 1).read_to_end(&mut data)?;
            Some(data)
        } else {
            None
        };
        if current.as_deref() == target { return Ok(()); }
        if current.as_deref() != expected && !(retry_absent && current.is_none()) {
            return Err(format!("文件已在外部修改，未覆盖：{path}").into());
        }
        match target {
            Some(bytes) => dir.write(&name, bytes, default_workspace_file_mode(mode))?,
            None => dir.remove(&name)?,
        }
        Ok(())
    }

    pub(crate) fn parts(path: &str) -> crate::Result<Vec<&str>> {
        let mut parts = Vec::new();
        for component in Path::new(path).components() {
            match component {
                Component::Normal(part) => parts.push(part.to_str().ok_or("path must be UTF-8")?),
                Component::CurDir => (),
                _ => return Err("path must be relative and cannot traverse parents".into()),
            }
        }
        Ok(parts)
    }

    /// The directory descriptor a tool path resolves from, its validated components, and the
    /// prefix that spells the same location in a tool call: an added directory for
    /// `@alias/rest`, the added directory an absolute path lies under, or the main root for
    /// anything else. Absolute paths under the main root stay refused.
    /// Names of the configured `@alias` roots, for scoring a read of `@alias/rest`
    /// as a read of the location the alias names rather than of a different file.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn aliases(&self) -> Vec<String> {
        self.extra.iter().map(|extra| extra.alias.clone()).collect()
    }

    fn locate<'a>(
        &self,
        path: &'a str,
        allow_readonly: bool,
    ) -> crate::Result<(Dir, Vec<&'a str>, String)> {
        if self.linked_agent
            && !allow_readonly
            && Self::parts(path)?.iter().any(|s| {
                s.trim_end_matches([' ', '.']).eq_ignore_ascii_case(".git") || s.contains(':')
            })
        {
            return Err("cannot modify worktree metadata".into());
        }
        if let Some(rest) = path.strip_prefix('@') {
            let (alias, rest) = rest.split_once('/').unwrap_or((rest, "."));
            let extra = self
                .extra
                .iter()
                .find(|extra| extra.alias == alias)
                .ok_or("未知工作区别名")?;
            let dir = extra.dir.reopen()?;
            return Ok((dir, Self::parts(rest)?, format!("@{alias}/")));
        }
        if Path::new(path).is_absolute() {
            for extra in &self.extra {
                if let Ok(rest) = Path::new(path).strip_prefix(&extra.path) {
                    let dir = extra.dir.reopen()?;
                    return Ok((
                        dir,
                        Self::parts(rest.to_str().ok_or("path must be UTF-8")?)?,
                        format!("{}/", extra.path.display()),
                    ));
                }
            }
            if allow_readonly {
                for (skills_path, skills_dir) in &self.skills_roots {
                    if let Some(rest) = strip_skills_prefix(Path::new(path), skills_path) {
                        let dir = skills_dir.reopen()?;
                        return Ok((
                            dir,
                            Self::parts(rest.to_str().ok_or("path must be UTF-8")?)?,
                            format!("{}/", platform::display_path(skills_path)),
                        ));
                    }
                }
            }
            return Err("path must be relative and cannot traverse parents".into());
        }
        let dir = self.root.reopen()?;
        Ok((dir, Self::parts(path)?, String::new()))
    }

    fn parent(
        &self,
        path: &str,
        create: bool,
        allow_readonly: bool,
    ) -> crate::Result<(Dir, String)> {
        let (root, mut parts, _) = self.locate(path, allow_readonly)?;
        let name = parts.pop().unwrap_or(".").to_owned();
        Ok((platform::descend(root, &parts, create)?, name))
    }

    pub(crate) fn open(&self, path: &str) -> crate::Result<Option<File>> {
        let (dir, name) = self.parent(path, false, true)?;
        Ok(dir.open_file(&name)?.map(|(file, _)| file))
    }

    pub(crate) fn agent_subdir(&self, path: &str) -> crate::Result<Self> {
        let relative = self.normalize_path(path)?;
        if relative.is_empty() || path.starts_with('@') || Path::new(path).is_absolute() {
            return Err("invalid agent workspace".into());
        }
        let mut tools = self.clone();
        tools.root = Arc::new(self.open_dir(&relative)?);
        tools.root_path.push(relative);
        tools.extra.clear();
        tools.skills_roots.clear();
        Ok(tools)
    }

    pub(crate) fn open_dir(&self, path: &str) -> crate::Result<Dir> {
        let (dir, name) = self.parent(path, false, true)?;
        dir.child(&name)
    }

    pub fn completions(&self, query: &str) -> Vec<String> {
        let query: Vec<char> = query
            .strip_prefix('@')
            .unwrap_or(query)
            .chars()
            .filter(|c| !c.is_control())
            .take(COMPLETION_QUERY)
            .collect();
        let sensitive = query.iter().any(|c| c.is_uppercase());
        let mut matches: Vec<(i64, String)> = Vec::new();
        let _ = walk(
            &self.root,
            "",
            0,
            &mut Budget::default(),
            &mut |_, path, _| {
                if path.len() <= COMPLETION_PATH
                    && !path.chars().any(|c| c.is_control() || c.is_whitespace())
                    && let Some(score) = fuzzy(&query, path, sensitive)
                {
                    matches.push((score, path.to_owned()));
                    if matches.len() >= COMPLETIONS * 2 {
                        rank(&mut matches);
                        matches.truncate(COMPLETIONS);
                    }
                }
                Ok(())
            },
        );
        rank(&mut matches);
        matches.truncate(COMPLETIONS);
        matches.into_iter().map(|(_, path)| path).collect()
    }

    fn file_call_recording(
        &self,
        tool: &str,
        args: &Value,
    ) -> crate::Result<(String, Vec<FileChange>)> {
        let text = |key: &str| args[key].as_str().unwrap();
        match tool {
            "apply_patch" => return self.apply_patch_recording(text("patch")),
            "load_skill" => return Ok((crate::context::load_skill(self, text("name"))?, Vec::new())),
            "find_files" => return Ok((self.find_files(text("pattern"))?, Vec::new())),
            "grep_search" => {
                return Ok((
                    self.grep_search(
                        text("query"),
                        args["path"].as_str(),
                        args["case_insensitive"].as_bool().unwrap_or(false),
                        args["regex"].as_bool().unwrap_or(true),
                        args["symbol"].as_bool().unwrap_or(false),
                        args["semantic"].as_bool().unwrap_or(false),
                    )?,
                    Vec::new(),
                ));
            }
            "write_file" | "office_create" => {
                let raw_path = text("path");
                let norm = self.normalize_path(raw_path)?;
                let content = if tool == "office_create" {
                    office_write::create(args)?
                } else {
                    let content = text("content");
                    // Windows PowerShell 5.1 needs a BOM for non-ASCII scripts.
                    if raw_path.to_ascii_lowercase().ends_with(".ps1")
                        && !content.starts_with('\u{feff}') && !content.is_ascii()
                    {
                        format!("\u{feff}{content}").into_bytes()
                    } else {
                        content.as_bytes().to_vec()
                    }
                };
                if content.len() > WRITE_LIMIT {
                    return Err("file exceeds write limit".into());
                }
                let (dir, name) = self.parent(raw_path, true, false)?;
                let _lock = dir.lock()?;
                let (before, mode) = match dir.open_file(&name)? {
                    Some((file, mode)) => {
                        let (bytes, over) = read_up_to(&file, WRITE_LIMIT)?;
                        // An existing file too large to capture cannot be undone: refusing
                        // keeps it, where overwriting with no preimage would make undo delete it.
                        if over {
                            return Err(format!(
                                "refusing to overwrite existing file larger than {} MiB without undo preimage",
                                WRITE_LIMIT / (1024 * 1024)
                            )
                            .into());
                        }
                        (Some(bytes), Some(mode))
                    }
                    None => (None, None),
                };
                dir.write(&name, &content, default_workspace_file_mode(mode))?;
                return Ok((
                    "File written.".into(),
                    vec![FileChange {
                        path: norm,
                        before,
                        after: Some(content),
                    }],
                ));
            }
            _ => (),
        }
        let raw_path = text("path");
        if matches!(tool, "read_file" | "view_image")
            && let Some((summary, _)) = self.media_call(tool, args)?
        {
            return Ok((summary, Vec::new()));
        }
        let (dir, name) = self.parent(raw_path, false, tool != "edit_file")?;
        match tool {
            "edit_file" => {
                let norm = self.normalize_path(raw_path)?;
                let _lock = dir.lock()?;
                let (msg, before, after) = self.edit(&dir, &name, args)?;
                Ok((
                    msg,
                    vec![FileChange {
                        path: norm,
                        before: Some(before),
                        after: Some(after),
                    }],
                ))
            }
            "list_dir" => {
                let dir = dir.child(&name)?;
                let mut names = Vec::new();
                let mut bytes = 2;
                for name in dir.entry_names()? {
                    #[cfg(unix)]
                    let name = platform::printable_name(&name);
                    #[cfg(windows)]
                    let name = name.to_string_lossy().into_owned();
                    bytes += serde_json::to_string(&name)?.len() + 1;
                    if bytes > OUTPUT_LIMIT {
                        return Err("listing exceeds output limit".into());
                    }
                    names.push(name);
                }
                Ok((json_list(&mut names)?, Vec::new()))
            }
            "read_file" => {
                let Some((file, _)) = dir.open_file(&name)? else {
                    return Err("file does not exist".into());
                };
                let start = args["start_line"].as_u64();
                let end = args["end_line"].as_u64();
                // Every text read is numbered `1: ...`, so an edit or a follow-up range
                // can quote the same line numbers the model already saw.
                let whole = start.is_none()
                    && end.is_none()
                    && !args["full"].as_bool().unwrap_or(false);
                let text = if whole && !self.spill_capture {
                    read_whole(file)?
                } else {
                    numbered_lines(file, start.unwrap_or(1), end.unwrap_or(u64::MAX), self.spill_capture)?
                };
                Ok((text, Vec::new()))
            }
            _ => Err("unknown tool".into()),
        }
    }

    pub(crate) fn media_call(
        &self,
        tool: &str,
        args: &Value,
    ) -> crate::Result<Option<(String, Vec<String>)>> {
        validate(tool, args.as_object().ok_or("arguments must be an object")?)?;
        multimodal::read(self, tool, args)
    }

    fn edit(&self, dir: &Dir, name: &str, args: &Value) -> crate::Result<(String, Vec<u8>, Vec<u8>)> {
        let edits: Vec<(&str, &str)> = match args.get("edits") {
            Some(Value::Array(edits)) => edits
                .iter()
                .map(|edit| {
                    (
                        edit["target"].as_str().unwrap(),
                        edit["replacement"].as_str().unwrap(),
                    )
                })
                .collect(),
            // A line range needs no target to search for.
            _ if args.get("start_line").is_some() => Vec::new(),
            _ => vec![(
                args["target"].as_str().unwrap(),
                args["replacement"].as_str().unwrap(),
            )],
        };
        let Some((file, mode)) = dir.open_file(name)? else {
            return Err("file does not exist".into());
        };
        let (bytes, over) = read_up_to(&file, WRITE_LIMIT)?;
        if over {
            return Err("file exceeds edit limit".into());
        }
        let before = bytes.clone();
        let mut content = String::from_utf8(bytes)?;
        // A UTF-8 BOM belongs to the file, not to line 1: match and edit the body,
        // then put the same BOM back before writing.
        let bom = content.starts_with('\u{feff}');
        if bom {
            content.remove(0);
        }
        let message = match args.get("start_line").and_then(Value::as_u64) {
            // A line range replaces those lines outright; `target`, when given, only verifies them.
            Some(start) => {
                let end = args.get("end_line").and_then(Value::as_u64).unwrap_or(start);
                let at_start = start == 1;
                let target = args
                    .get("target")
                    .and_then(Value::as_str)
                    .map(|text| without_copied_bom(text, bom, at_start));
                let replacement = without_copied_bom(
                    args["replacement"].as_str().unwrap(),
                    bom,
                    at_start,
                );
                edit_lines(&mut content, start, end, target, replacement)?
            }
            None => {
                let mut notes = Vec::new();
                for (index, &(original_target, original_replacement)) in edits.iter().enumerate() {
                    // Restrict a copied-BOM reading to byte zero before considering
                    // uniqueness: the marker belongs to the first line only.
                    let stripped = match bom {
                        true => original_target
                            .strip_prefix('\u{feff}')
                            .filter(|text| !text.is_empty()),
                        false => None,
                    };
                    let literal_first = content.find(original_target);
                    let copied_exact = stripped.filter(|text| content.starts_with(text));
                    let copied_tolerant = match stripped {
                        Some(text) if copied_exact.is_none() => {
                            patch::whitespace_tolerant_match_first_line(
                                &content,
                                text,
                                original_replacement,
                            )
                        }
                        _ => None,
                    };
                    let literal_tolerant = match literal_first {
                        None => patch::whitespace_tolerant_match(
                            &content,
                            original_target,
                            original_replacement,
                        ),
                        Some(_) => None,
                    };
                    let literal = literal_first.is_some()
                        || patch::whitespace_tolerant_match_exists(&content, original_target);
                    let copied = copied_exact.is_some() || copied_tolerant.is_some();
                    if literal && copied {
                        return Err(ambiguous_bom(index, original_target).into());
                    }
                    let exact = match copied_exact {
                        Some(text) => Some(0..text.len()),
                        None => match literal_first {
                            Some(offset) if offset == content.rfind(original_target).unwrap() => {
                                Some(offset..offset + original_target.len())
                            }
                            Some(_) => {
                                return Err(no_match(
                                    &content,
                                    index,
                                    original_target,
                                    literal_first,
                                )
                                .into());
                            }
                            None => None,
                        },
                    };
                    match exact {
                        Some(span) => {
                            let replacement = without_copied_bom(
                                original_replacement,
                                bom,
                                span.start == 0,
                            );
                            // A CRLF file keeps its line endings: the replacement's newlines
                            // are the file's, as the tolerant and line-range paths already do.
                            let replacement = with_file_newlines(&content, replacement);
                            content.replace_range(span, &replacement);
                        }
                        None => match literal_tolerant {
                            Some((start, end, adjusted)) => {
                                let adjusted = match bom && start == 0 {
                                    true => adjusted
                                        .strip_prefix('\u{feff}')
                                        .unwrap_or(&adjusted)
                                        .to_owned(),
                                    false => adjusted,
                                };
                                content.replace_range(start..end, &adjusted);
                                notes.push(format!(
                                    "edit {} 已按空白容错匹配 (matched after whitespace normalization)",
                                    index + 1
                                ));
                            }
                            None => match copied_tolerant {
                                Some((start, end, adjusted)) => {
                                    let adjusted = match bom && start == 0 {
                                        true => adjusted
                                            .strip_prefix('\u{feff}')
                                            .unwrap_or(&adjusted)
                                            .to_owned(),
                                        false => adjusted,
                                    };
                                    content.replace_range(start..end, &adjusted);
                                    notes.push(format!(
                                        "edit {} 已按空白容错匹配 (matched after whitespace normalization)",
                                        index + 1
                                    ));
                                }
                                None => {
                                    return Err(
                                        no_match(&content, index, original_target, literal_first)
                                            .into(),
                                    );
                                }
                            },
                        },
                    }
                    if content.len() > WRITE_LIMIT {
                        return Err("file exceeds write limit".into());
                    }
                }
                match notes.is_empty() {
                    true => "File edited.".into(),
                    false => format!("File edited. {}.", notes.join("; ")),
                }
            }
        };
        if bom {
            content.insert(0, '\u{feff}');
        }
        if content.len() > WRITE_LIMIT {
            return Err("file exceeds write limit".into());
        }
        dir.write(name, content.as_bytes(), Some(mode))?;
        Ok((message, before, content.into_bytes()))
    }

    fn find_files(&self, pattern: &str) -> crate::Result<String> {
        // Keep the JSON list intact through the engine's history clipping step.
        const LIMIT: usize = crate::engine::TOOL_BYTES;
        if pattern.len() > 4096 {
            return Err("pattern too long".into());
        }
        let pattern = Pattern::new(pattern);
        let mut paths = Vec::new();
        let mut budget = Budget::default();
        walk(
            &self.root.reopen()?,
            "",
            0,
            &mut budget,
            &mut |budget, path, _| {
                if pattern.matches(path) {
                    let size = serde_json::to_string(path)?.len() + 1;
                    if budget.bytes + size + 2 > LIMIT {
                        budget.list_full = true;
                    } else {
                        budget.bytes += size;
                        paths.push(path.to_owned());
                    }
                }
                Ok(())
            },
        )?;
        let mut notes = budget.notes("use list_dir to look inside one directory");
        if !notes.is_empty() && budget.bytes + 3 + notes.len() > LIMIT {
            budget.list_full = true;
            notes = budget.notes("use list_dir to look inside one directory");
            while budget.bytes + 3 + notes.len() > LIMIT {
                let Some(path) = paths.pop() else { break };
                budget.bytes -= serde_json::to_string(&path)?.len() + 1;
            }
        }
        let mut list = json_list(&mut paths)?;
        if !notes.is_empty() {
            list.push('\n');
            list.push_str(&notes);
        }
        Ok(list)
    }

    fn grep_search(
        &self,
        query: &str,
        path: Option<&str>,
        case_insensitive: bool,
        regex_enabled: bool,
        symbol: bool,
        semantic: bool,
    ) -> crate::Result<String> {
        let mut declarations = Vec::new();
        let mut references = Vec::new();
        let mut omitted = 0usize;
        let (matcher, declaration) = if symbol {
            if query.len() > 256 || !query.chars().all(|c| c == '_' || c.is_alphanumeric()) {
                return Err("grep_search: symbol requires one identifier (up to 256 bytes)".into());
            }
            if path.is_none()
                && let Some(output) = symbol_index::search(self, query, case_insensitive)? {
                    return Ok(output);
                }
            let name = regex::escape(query);
            let pattern = format!(r"\b{name}\b");
            let decl = format!(
                r"^\s*(?:(?:pub(?:\([^)]*\))?|async|unsafe|export|default|static|abstract)\s+)*(?:fn|def|func(?:\s+\([^)]*\))?|class|struct|trait|interface|enum|type|function|const|let|var|mod)\s+{pattern}"
            );
            let re = regex::RegexBuilder::new(&decl).case_insensitive(case_insensitive).build()?;
            (Matcher::new(&pattern, true, case_insensitive), Some(re))
        } else {
            (Matcher::new(query, regex_enabled, case_insensitive), None)
        };
        // Entries are (path, matches in that file, kept lines).
        let mut results: Vec<(String, usize, Vec<String>)> = Vec::new();
        let mut total = 0usize;
        let mut kept_lines = 0usize;
        let mut kept_bytes = 0usize;
        let mut bytes_full = false;
        let mut skipped = 0usize;
        let mut budget = Budget::default();
        let mut visit = |budget: &mut Budget, path: &str, file: &File| -> crate::Result<()> {
            let (bytes, over) = read_up_to(file, WRITE_LIMIT)?;
            if over {
                skipped += 1;
                return Ok(());
            }
            if bytes.contains(&0) {
                return Ok(());
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                return Ok(());
            };
            let mut found = Vec::new();
            let mut count = 0usize;
            let keep = !bytes_full && (self.spill_capture || results.len() < GREP_MAX_FILES);
            for (index, line) in text.lines().enumerate() {
                if !matcher.is_match(line) {
                    continue;
                }
                if let Some(re) = &declaration {
                    let hits = if re.is_match(line) { &mut declarations } else { &mut references };
                    if bytes_full || (!self.spill_capture && hits.len() == 40) {
                        omitted += 1;
                        continue;
                    }
                    let end = if self.spill_capture { line.len() } else { line.floor_char_boundary(line.len().min(320)) };
                    let excerpt = &line[..end];
                    let suffix = if end < line.len() { "…" } else { "" };
                    let hit = format!("{path}:{}: {excerpt}{suffix}", index + 1);
                    if !self.spill_capture && budget.bytes + hit.len() + 1 > OUTPUT_LIMIT - GREP_FOOTER_RESERVE {
                        omitted += 1;
                        continue;
                    }
                    budget.bytes += hit.len() + 1;
                    bytes_full |= self.spill_capture && budget.bytes > SPILL_LIMIT;
                    hits.push(hit);
                    continue;
                }
                total += 1;
                count += 1;
                if !keep || bytes_full || (!self.spill_capture && kept_lines >= GREP_MAX_LINES) {
                    continue;
                }
                // `end` is the byte offset right after 300 characters, so the cut keeps whole chars.
                let end = if self.spill_capture { line.len() } else { line.char_indices().nth(GREP_LINE_CHARS).map_or(line.len(), |(i, _)| i) };
                let suffix = if end < line.len() { "…" } else { "" };
                let hit = format!("{path}:{}: {}{suffix}", index + 1, &line[..end]);
                if !self.spill_capture && kept_bytes + hit.len() + 1 > OUTPUT_LIMIT - GREP_FOOTER_RESERVE {
                    bytes_full = true;
                    continue;
                }
                kept_bytes += hit.len() + 1;
                bytes_full |= self.spill_capture && kept_bytes > SPILL_LIMIT;
                kept_lines += 1;
                found.push(hit);
            }
            if count > 0 {
                results.push((path.to_owned(), count, found));
            }
            Ok(())
        };
        match path {
            None => walk(&self.root.reopen()?, "", 0, &mut budget, &mut visit)?,
            Some(path) => {
                let (_, parts, prefix) = self.locate(path, true)?;
                if let Some(skipped) = parts
                    .iter()
                    .copied()
                    .find(|part| SKIPPED_NAMES.contains(part))
                {
                    // Policy, not a miss: say so, rather than report a search that found
                    // nothing when nothing was searched.
                    let end = path
                        .char_indices()
                        .nth(GREP_PATH_BYTES)
                        .map_or(path.len(), |(i, _)| i);
                    let suffix = if end < path.len() { "…" } else { "" };
                    return Ok(format!(
                        "Not searching \"{}{suffix}\": the search never enters {skipped}.",
                        &path[..end]
                    ));
                }
                let (dir, name) = self.parent(path, false, true)?;
                let relative = parts.join("/");
                let full = format!("{prefix}{relative}");
                let folder = if relative.is_empty() {
                    prefix
                } else {
                    format!("{full}/")
                };
                match dir.child(&name) {
                    Ok(dir) => walk(&dir, &folder, 0, &mut budget, &mut visit)?,
                    Err(error) if platform::not_directory(error.as_ref()) => {
                        let Some((file, _)) = dir.open_file(&name)? else {
                            return Err("file does not exist".into());
                        };
                        visit(&mut budget, &full, &file)?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        results.sort_by(|a, b| a.0.cmp(&b.0));
        let mut output = String::new();
        for (_, _, lines) in &results {
            for line in lines {
                output.push_str(line);
                output.push('\n');
            }
        }
        if symbol {
            for (label, mut hits) in [("Likely declarations", declarations), ("References", references)] {
                if !hits.is_empty() {
                    hits.sort();
                    output.push_str(&format!("{label}:\n{}\n", hits.join("\n")));
                }
            }
            if omitted > 0 {
                output.push_str(&format!("[{omitted} more matches; narrow path]\n"));
            }
        } else if total > kept_lines {
            output.push_str(&format!(
                "[showing {kept_lines} of {total} matches; {} omitted]\n",
                total - kept_lines
            ));
            let mut counts: Vec<(&str, usize)> =
                results.iter().map(|(path, count, _)| (path.as_str(), *count)).collect();
            counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            output.push_str("Matches per file:\n");
            for (path, count) in counts.iter().take(GREP_FILE_SUMMARY) {
                let end = path.floor_char_boundary(path.len().min(GREP_PATH_BYTES));
                let snip = if end < path.len() { "…" } else { "" };
                output.push_str(&format!("  {}{snip}: {count}\n", &path[..end]));
            }
            output.push_str(
                "Narrow the search: pass \"path\" (a subdirectory or one file), use a more specific regex, or pick files with find_files (glob) and grep them by path.\n",
            );
        }
        if skipped > 0 {
            output.push_str(&format!(
                "[skipped {skipped} files larger than {} MiB]\n",
                WRITE_LIMIT / (1024 * 1024)
            ));
        }
        // What the walk could not see is said here too, so "No matches." means the whole
        // tree was searched.
        output.push_str(&budget.notes("pass \"path\" to search one directory"));
        let result = if output.is_empty() {
            "No matches.".to_owned()
        } else if self.spill_capture {
            output
        } else {
            fit_output(output)
        };
        if semantic {
            return match semantic::search(self, query, path)? {
                semantic::Semantic::Hits(text) => Ok(text),
                semantic::Semantic::Unavailable(reason) => {
                    Ok(format!("Search: lexical fallback (semantic provider unavailable: {reason})\n{result}"))
                }
            };
        }
        Ok(result)
    }

    pub(crate) fn shell_command(&self, command: &str) -> crate::Result<tokio::process::Command> {
        Ok(self.shell_std(command)?.into())
    }

    /// A sandbox-confined shell process for internal helpers that need direct stdio.
    pub(crate) fn shell_std(&self, command: &str) -> crate::Result<std::process::Command> {
        let configured = crate::profiles::extra_env();
        let custom = configured.iter().find(|(name, _)| name == "TMPDIR");
        // Workspace-write under bubblewrap writes temporary files into a private
        // tmpfs mounted at /tmp, so no .lyon-tmp directory is created in the workspace.
        let private_tmp = self.sandbox.private_tmp_namespace();
        let tmp_root = if self.sandbox == SandboxPolicy::WorkspaceWrite && let Some((_, value)) = custom {
            let path = PathBuf::from(value);
            let dir = platform::open_absolute_dir(&path)?;
            Some((path, dir))
        } else {
            None
        };
        let mut cmd = self.sandbox.shell(
            command,
            (&self.root_path, &self.root),
            self.extra
                .iter()
                .map(|d| (d.path.as_path(), d.dir.as_ref()))
                .chain(tmp_root.as_ref().map(|(p, d)| (p.as_path(), d))),
        )?;
        cmd.env_clear();
        if custom.is_none() && !private_tmp && (self.sandbox == SandboxPolicy::WorkspaceWrite
            || (self.sandbox == SandboxPolicy::Off && !SessionTmp::system_takes_files())) {
            self.session_tmp.get_or_init(|| {
                SessionTmp::create(&self.root_path, &self.session).or_else(|_| {
                    let unique = format!("p{}-{}", std::process::id(), platform::serial());
                    SessionTmp::create(&self.root_path, &unique)
                }).ok()
            }).as_ref().ok_or("cannot create a private workspace temporary directory")?;
        }
        #[cfg(windows)]
        {
            platform::keep_basics_std(&mut cmd);
            cmd.env("PATH", build_shell_path());
        }
        #[cfg(unix)]
        {
            // HOME, USER, LANG, PATH and TMPDIR: the workspace's own directory when
            // the system takes no files. The profile's own `env` and `tmpdir` follow.
            platform::keep_basics_std(&mut cmd, self.session_tmp().as_deref());
        }
        // The test-only executor: a stub directory in front of `PATH`, so a test that
        // names a real destructive tool runs only the stub it planted there.
        #[cfg(test)]
        if let Some(stub) = &self.shell_path {
            let inherited = cmd.get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new("PATH"))
                .and_then(|(_, v)| v)
                .map(std::env::split_paths)
                .into_iter()
                .flatten();
            let joined = std::env::join_paths(std::iter::once(stub.clone()).chain(inherited))
                .unwrap_or_else(|_| std::ffi::OsString::from(stub));
            cmd.env("PATH", joined);
        }
        // LYON-PSTACK-144: the nested-dispatch marker is the one variable beyond the
        // basics that a shell child inherits, always as the constant `1`, so a
        // nested dispatcher's guard (`if os.getenv('LYON_PSTACK_CHILD')`) sees it
        // through `shell`, `background_run` and the warm pool worker alike.
        if let Some(marker) = nested_marker(std::env::var_os("LYON_PSTACK_CHILD").as_deref()) {
            cmd.env("LYON_PSTACK_CHILD", marker);
        }
        if private_tmp {
            // Default to the namespace /tmp; an explicit profile setting stays.
            for key in ["TMPDIR", "TEMP", "TMP"] {
                if !configured.iter().any(|(name, _)| name.eq_ignore_ascii_case(key)) {
                    cmd.env(key, "/tmp");
                }
            }
        } else if custom.is_none() && let Some(tmp_path) = self.session_tmp() {
            for key in ["TMPDIR", "TEMP", "TMP"] { cmd.env(key, &tmp_path); }
        }
        Ok(cmd)
    }

    async fn run_shell(&self, command: &str, timeout: Duration) -> crate::Result<String> {
        // WIN-P0-10: the executor's own transcript. Every script that reaches a shell is
        // recorded before it runs, so a test can prove a refusal or a cancelled approval
        // left nothing at the executor at all, without trusting the absence of side effects.
        #[cfg(test)]
        Self::shell_transcript().lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(command.to_owned());
        let limit = if self.spill_capture { SPILL_LIMIT + 1 } else { OUTPUT_LIMIT };
        #[cfg(unix)]
        if self.pools_shell() && shell_pool::eligible(command) {
            let (out, err, code) = tokio::time::timeout(timeout, shell_pool::run(self, command, limit))
                .await.map_err(|_| ShellTimeout)??;
            return self.shell_result(limit, out, err, Some(code));
        }
        self.run_cold_shell(command, timeout, limit).await
    }

    /// Whether a command may run in the warm shell pool. A delegated child's shell runs
    /// unsandboxed but is followed by the per-command descendant cleanup of the cold path
    /// (`run_cold_shell`), and a pooled worker outlives the command, so it must never
    /// serve one: the child's background processes would escape that cleanup.
    #[cfg(unix)]
    fn pools_shell(&self) -> bool {
        let eligible = !self.linked_agent && self.sandbox == SandboxPolicy::Off;
        // A warm worker was started with its own `PATH`; the instrumented executor must
        // spawn a fresh shell per command so the stub directory is in front.
        #[cfg(test)]
        let eligible = eligible && self.shell_path.is_none();
        eligible
    }

    async fn run_cold_shell(&self, command: &str, timeout: Duration, limit: usize) -> crate::Result<String> {
        use std::process::Stdio;
        #[cfg(unix)]
        struct Cutoff<R> {
            inner: R,
            exit: Option<std::pin::Pin<Box<tokio::sync::oneshot::Receiver<()>>>>,
            grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
        }
        #[cfg(unix)]
        impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Cutoff<R> {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                use std::future::Future;
                use std::task::Poll;
                let this = self.get_mut();
                let mut exit_now = false;
                if let Some(exit) = this.exit.as_mut() {
                    exit_now = exit.as_mut().poll(cx).is_ready();
                }
                if exit_now {
                    this.exit = None;
                    this.grace = Some(Box::pin(tokio::time::sleep(Duration::from_millis(200))));
                }
                if let Some(grace) = this.grace.as_mut()
                    && grace.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(Ok(()));
                }
                tokio::io::AsyncRead::poll_read(std::pin::Pin::new(&mut this.inner), cx, buf)
            }
        }
        let mut command = self.shell_command(command)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        platform::own_group(&mut command);
        command.kill_on_drop(true);
        let mut child = command.spawn()?;
        let mut group = contain_child(&mut child, platform::Group::of).await?;
        let stdout = child.stdout.take().ok_or("missing stdout")?;
        let stderr = child.stderr.take().ok_or("missing stderr")?;
        #[cfg(unix)]
        let (exit_out, exit_out_rx) = tokio::sync::oneshot::channel::<()>();
        #[cfg(unix)]
        let (exit_err, exit_err_rx) = tokio::sync::oneshot::channel::<()>();
        #[cfg(windows)]
        let (exited, exit) = tokio::sync::watch::channel(());
        let (stdout, stderr, status) = {
            let wait = async {
                let status = tokio::time::timeout(timeout, child.wait())
                    .await
                    .map_err(|_| ShellTimeout)??;
                #[cfg(windows)]
                {
                    if !status.success() {
                        group.kill();
                    }
                    drop(exited);
                }
                #[cfg(unix)]
                {
                    let _ = exit_out.send(());
                    let _ = exit_err.send(());
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(status)
            };
            #[cfg(windows)]
            let pipes = (
                drain_bounded_read(limit, File::from(stdout.into_owned_handle()?), exit.clone()),
                drain_bounded_read(limit, File::from(stderr.into_owned_handle()?), exit),
            );
            #[cfg(unix)]
            let pipes = {
                let stdout = Cutoff { inner: stdout, exit: Some(Box::pin(exit_out_rx)), grace: None };
                let stderr = Cutoff { inner: stderr, exit: Some(Box::pin(exit_err_rx)), grace: None };
                (
                    drain_bounded_read(limit, stdout, None),
                    drain_bounded_read(limit, stderr, None),
                )
            };
            tokio::try_join!(pipes.0, pipes.1, wait)?
        };
        if status.success() && !self.linked_agent {
            // Interactive use lets detached GUI apps outlive the command. A delegated worker
            // is short-lived itself: its guard stays armed so no descendant outlives it.
            group.disarm()?;
        }
        self.shell_result(limit, stdout, stderr, status.code())
    }

    fn shell_result(&self, limit: usize, stdout: PipeCapture, stderr: PipeCapture, code: Option<i32>) -> crate::Result<String> {
        let mut value = json!({"status": code, "stdout": stdout.text, "stderr": stderr.text});
        if self.spill_capture && (stdout.bytes > limit || stderr.bytes > limit) {
            let sep = stdout.bytes > 0 && !stdout.newline && stderr.bytes > 0;
            value["capture_bytes"] = json!(stdout.bytes + stderr.bytes + usize::from(sep));
            value["capture_lines"] = json!(stdout.lines + stderr.lines);
        }
        Ok(value.to_string())
    }
}

/// LYON-PSTACK-144: what a shell child gets for the nested-dispatch marker
/// `LYON_PSTACK_CHILD`: the constant `1` when this process carries a nonempty marker —
/// whatever its own value, which is never copied into a child — and nothing when it is
/// unset or empty, so absent stays absent. A nested dispatcher's guard treats any nonempty
/// value as "already inside a child", and so does this.
fn nested_marker(value: Option<&OsStr>) -> Option<&'static OsStr> {
    value.is_some_and(|value| !value.is_empty()).then_some(OsStr::new("1"))
}

/// Whether `open_file` refused the entry: nothing to visit, and no failure of the search.
#[cfg(windows)]
fn not_visited(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    platform::refusal(error).is_some()
}

/// Whether the system, not the search's own rules, kept an entry from being read: a
/// permission or sharing refusal on a directory or file. Links, vanished entries and
/// anything but a single-link regular file are policy and never count as this; they are
/// skipped silently, while these are counted and reported with the result.
#[cfg(unix)]
fn inaccessible(error: &Errno) -> bool {
    matches!(*error, Errno::ACCESS | Errno::PERM)
}

#[cfg(windows)]
fn inaccessible(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    // ERROR_ACCESS_DENIED and ERROR_SHARING_VIOLATION: a protected directory, or a file
    // another process holds open (the profile tree's registry hives, for one).
    matches!(
        error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error),
        Some(5 | 32)
    )
}

/// Visits every single-link regular file below `dir` in directory order. Links, the
/// [`SKIPPED_NAMES`] and anything irregular are passed over without a word: that is the
/// search's policy. What the system itself refuses to let the walk read, and the entry
/// bound ending the walk early, are recorded in `budget` so the caller can report a
/// partial result; only a failure of neither kind ends the walk with an error.
fn walk(
    dir: &Dir,
    prefix: &str,
    depth: usize,
    budget: &mut Budget,
    visit: &mut dyn FnMut(&mut Budget, &str, &File) -> crate::Result<()>,
) -> crate::Result<()> {
    if depth > DEPTH_LIMIT {
        return Err("search exceeds depth limit".into());
    }
    let names = match dir.entry_names() {
        Err(error) if depth > 0 && error.kind() == io::ErrorKind::PermissionDenied => {
            budget.could_not_read(prefix);
            return Ok(());
        }
        result => result?,
    };
    for name in names {
        if budget.stopped {
            return Ok(());
        }
        let Some(name) = name.to_str() else {
            continue;
        };
        if SKIPPED_NAMES.contains(&name) {
            continue;
        }
        budget.entries += 1;
        if budget.entries > SCAN_LIMIT {
            budget.stopped = true;
            return Ok(());
        }
        let relative = format!("{prefix}{name}");
        #[cfg(unix)]
        match openat(dir.file(), name, dir_flags(), Mode::empty()) {
            Ok(fd) => walk(
                &Dir::from(fd),
                &format!("{relative}/"),
                depth + 1,
                &mut *budget,
                &mut *visit,
            )?,
            Err(error) if error == Errno::NOTDIR => {
                let fd = match openat(dir.file(), name, file_flags(), Mode::empty()) {
                    Ok(fd) => fd,
                    Err(error) if is_link_or_gone(&error) => continue,
                    Err(error) if inaccessible(&error) => {
                        budget.could_not_read(&relative);
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let file = File::from(fd);
                let metadata = file.metadata()?;
                if metadata.is_file() && metadata.nlink() == 1 {
                    visit(&mut *budget, &relative, &file)?;
                }
            }
            Err(error) if is_link_or_gone(&error) => (),
            Err(error) if inaccessible(&error) => budget.could_not_read(&relative),
            Err(error) => return Err(error.into()),
        }
        #[cfg(windows)]
        match dir.child(name) {
            Ok(nested) => walk(
                &nested,
                &format!("{relative}/"),
                depth + 1,
                &mut *budget,
                &mut *visit,
            )?,
            Err(error) if platform::not_directory(error.as_ref()) => match dir.open_file(name) {
                Ok(Some((file, _))) => visit(&mut *budget, &relative, &file)?,
                Ok(None) => (),
                Err(error) if not_visited(error.as_ref()) => (),
                Err(error) if inaccessible(error.as_ref()) => budget.could_not_read(&relative),
                Err(error) => return Err(error),
            },
            Err(error) if platform::refusal(error.as_ref()).is_some() => (),
            Err(error) if inaccessible(error.as_ref()) => budget.could_not_read(&relative),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn rank(matches: &mut [(i64, String)]) {
    matches.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(&b.1))
    });
}

fn fuzzy(query: &[char], path: &str, sensitive: bool) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let path: Vec<char> = path.chars().collect();
    let mut rest = query.iter();
    let mut next = rest.next();
    for c in &path {
        if next.is_some_and(|q| same(*q, *c, sensitive)) {
            next = rest.next();
        }
    }
    if next.is_some() {
        return None;
    }
    const GAP: i64 = 1;
    const BOUNDARY: i64 = 8;
    const ADJACENT: i64 = 6;
    const EXACT: i64 = 2;
    let none = i64::MIN / 4;
    let mut previous = vec![none; path.len()];
    for (i, q) in query.iter().enumerate() {
        let mut current = vec![none; path.len()];
        let mut best_gap_adjusted_prior_match = none;
        for (j, c) in path.iter().enumerate() {
            best_gap_adjusted_prior_match = if j == 0 {
                none
            } else {
                previous[j - 1].max(best_gap_adjusted_prior_match.saturating_sub(GAP))
            };
            if !same(*q, *c, sensitive) {
                continue;
            }
            let mut score = 1;
            if j == 0 || path[j - 1] == '/' {
                score += BOUNDARY;
            }
            if q == c {
                score += EXACT;
            }
            current[j] = score.saturating_add(match (i, j) {
                (0, _) => 0,
                (_, 0) => none,
                _ => best_gap_adjusted_prior_match.max(previous[j - 1].saturating_add(ADJACENT)),
            });
        }
        previous = current;
    }
    previous.into_iter().max()
}

fn same(query: char, path: char, sensitive: bool) -> bool {
    query == path || !sensitive && query.to_lowercase().eq(path.to_lowercase())
}

/// What a search used up and what kept it from seeing the whole tree, so a partial
/// result says so instead of passing for a complete one.
#[derive(Default)]
struct Budget {
    entries: usize,
    bytes: usize,
    /// The entry bound stopped the walk where it was; nothing past that point was seen.
    stopped: bool,
    list_full: bool,
    /// Entries the system, not the search's own rules, would not let the walk read: how
    /// many, and the first few to name as examples.
    unreadable: usize,
    examples: Vec<String>,
}

impl Budget {
    fn could_not_read(&mut self, path: &str) {
        self.unreadable += 1;
        if self.examples.len() < UNREADABLE_EXAMPLES {
            self.examples.push(path.chars().take(GREP_PATH_BYTES).map(|c| if c.is_control() { ' ' } else { c }).collect());
        }
    }

    /// The lines that follow the result of a search that could not see everything, each
    /// ending in a newline; empty when the walk covered the whole tree. `narrow` says how
    /// to search less of it.
    fn notes(&self, narrow: &str) -> String {
        let mut notes = String::new();
        if self.list_full {
            notes.push_str("[listing exceeds output limit; partial results, narrow the pattern]\n");
        }
        if self.stopped {
            notes.push_str(&format!(
                "[search stopped at the {SCAN_LIMIT}-entry limit; this result is partial, {narrow}]\n"
            ));
        }
        if self.unreadable > 0 {
            let examples = if self.examples.is_empty() {
                String::new()
            } else {
                format!(" (for example {})", self.examples.join(", "))
            };
            notes.push_str(&format!(
                "[skipped {} entries the system would not let the search read{examples}; results under them are missing]\n",
                self.unreadable
            ));
        }
        notes
    }
}

/// Whole leading lines within `OUTPUT_LIMIT`; a note replaces whatever did not fit. Never fails.
fn fit_output(mut output: String) -> String {
    const NOTE: &str = "[output truncated to fit the size limit]\n";
    if output.len() <= OUTPUT_LIMIT {
        return output;
    }
    let mut end = OUTPUT_LIMIT - NOTE.len();
    while end > 0 && output.as_bytes()[end - 1] != b'\n' {
        end -= 1;
    }
    output.truncate(end);
    output.push_str(NOTE);
    output
}

enum Pattern {
    Glob(Vec<Vec<char>>),
    Literal { text: String, by_path: bool },
}

impl Pattern {
    fn new(pattern: &str) -> Self {
        if pattern.contains(['*', '?']) {
            Pattern::Glob(
                pattern
                    .split('/')
                    .map(|part| part.chars().collect())
                    .collect(),
            )
        } else {
            Pattern::Literal {
                text: pattern.to_owned(),
                by_path: pattern.contains('/'),
            }
        }
    }

    fn matches(&self, path: &str) -> bool {
        match self {
            Pattern::Glob(parts) if parts.len() == 1 => {
                let name = path.rsplit('/').next().unwrap_or(path);
                component_match(&parts[0], &name.chars().collect::<Vec<_>>())
            }
            Pattern::Glob(parts) => path_match(parts, &path.split('/').collect::<Vec<_>>()),
            Pattern::Literal { text, by_path } => {
                if *by_path {
                    path.contains(text.as_str())
                } else {
                    path.rsplit('/')
                        .next()
                        .unwrap_or(path)
                        .contains(text.as_str())
                }
            }
        }
    }
}

fn component_match(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    let (mut star, mut matched) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            matched = t;
            p += 1;
        } else if let Some(star) = star {
            p = star + 1;
            matched += 1;
            t = matched;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn path_match(pattern: &[Vec<char>], path: &[&str]) -> bool {
    let mut next = vec![false; path.len() + 1];
    next[path.len()] = true;
    let mut current = vec![false; path.len() + 1];
    for part in pattern.iter().rev() {
        let any = part.len() >= 2 && part.iter().all(|&c| c == '*');
        for index in (0..=path.len()).rev() {
            current[index] = if any {
                next[index] || (index < path.len() && current[index + 1])
            } else {
                index < path.len()
                    && component_match(part, &path[index].chars().collect::<Vec<_>>())
                    && next[index + 1]
            };
        }
        std::mem::swap(&mut next, &mut current);
    }
    next[0]
}

fn json_list(names: &mut Vec<String>) -> crate::Result<String> {
    names.sort();
    let mut bytes = 2;
    for name in names.iter() {
        bytes += serde_json::to_string(name)?.len() + 1;
        if bytes > OUTPUT_LIMIT {
            return Err("listing exceeds output limit".into());
        }
    }
    Ok(serde_json::to_string(names)?)
}

pub(crate) fn read_up_to(file: &File, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    let over = bytes.len() > limit;
    Ok((bytes, over))
}

fn numbered_lines(file: File, start: u64, end: u64, spill: bool) -> crate::Result<String> {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(file);
    let mut output = Vec::new();
    let mut number = 1;
    let mut at_start = true;
    while number <= end {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let length = chunk
            .iter()
            .position(|&b| b == b'\n')
            .map_or(chunk.len(), |i| i + 1);
        let newline = chunk[length - 1] == b'\n';
        if number >= start {
            if at_start {
                write!(output, "{number}: ")?;
            }
            if chunk[..length].contains(&0) { return Err("binary file is not text".into()); }
            if spill && output.len() + length > SPILL_LIMIT {
                output.extend_from_slice(&chunk[..length]);
                // A buffer boundary can split a code point. Reject malformed bytes
                // in the prefix, truncating only a genuinely unfinished suffix.
                if let Err(error) = std::str::from_utf8(&output) {
                    if error.error_len().is_some() { return Err(error.into()); }
                    output.truncate(error.valid_up_to());
                }
                return Ok(String::from_utf8(output)?);
            }
            if !spill && output.len() + length > FILE_LIMIT {
                return Err("file exceeds output limit".into());
            }
            output.extend_from_slice(&chunk[..length]);
        }
        at_start = newline;
        if newline {
            number += 1;
        }
        reader.consume(length);
    }
    if !at_start && !output.is_empty() {
        output.push(b'\n');
    }
    if !spill && output.len() > FILE_LIMIT {
        return Err("file exceeds output limit".into());
    }
    Ok(String::from_utf8(output)?)
}

/// A file longer than this answers with an outline when read without a range.
const OUTLINE_LINES: usize = 400;
/// Leading lines quoted whole in an outline.
const OUTLINE_HEAD: usize = 60;
/// Declaration and heading lines listed in an outline.
const OUTLINE_SYMBOLS: usize = 200;
/// Bytes scanned for an outline; a bigger file reports a lower bound on its line count.
const OUTLINE_SCAN: usize = 4 * 1024 * 1024;

/// A text file read without a line range. Up to `OUTLINE_LINES` lines come back whole;
/// a longer file answers with an outline — the line count, the first `OUTLINE_HEAD`
/// lines and up to `OUTLINE_SYMBOLS` declaration or heading lines with their numbers —
/// so the model asks for the range it needs instead of spending its budget on the
/// whole file.
fn read_whole(mut file: File) -> crate::Result<String> {
    use std::fmt::Write;
    use std::io::{BufRead, BufReader, Seek};
    let mut reader = BufReader::new(&file);
    let mut head = String::new();
    let mut outline = String::new();
    let mut line = Vec::new();
    let (mut total, mut listed, mut scanned) = (0usize, 0usize, 0usize);
    let complete = loop {
        line.clear();
        let mut limited = std::io::Read::take(&mut reader, (OUTLINE_SCAN + 1 - scanned) as u64);
        let read = limited.read_until(b'\n', &mut line)?;
        if line.contains(&0) { return Err("binary file is not text".into()); }
        if scanned + read > OUTLINE_SCAN && !line.ends_with(b"\n") {
            if total <= OUTLINE_LINES { return Err("file exceeds output limit".into()); }
            break false;
        }
        if read == 0 {
            break true;
        }
        total += 1;
        scanned += read;
        if total <= OUTLINE_HEAD || listed < OUTLINE_SYMBOLS {
            let text = std::str::from_utf8(&line)?.trim_end_matches(['\r', '\n']);
            if total <= OUTLINE_HEAD {
                let _ = writeln!(head, "{total}: {}", clip_line(text, 200));
            }
            if listed < OUTLINE_SYMBOLS && is_symbol_line(text) {
                listed += 1;
                // Indentation is kept: it shows how the declarations nest.
                let _ = writeln!(outline, "{total}: {}", clip_line(text, 120));
            }
        }
        if scanned > OUTLINE_SCAN {
            break false;
        }
    };
    if total <= OUTLINE_LINES {
        file.rewind()?;
        return numbered_lines(file, 1, u64::MAX, false);
    }
    let mut out = format!(
        "File has {at_least}{total} lines (over {OUTLINE_LINES}): showing lines 1-{OUTLINE_HEAD} and {listed} declaration/heading lines. Read the part you need with start_line/end_line, or pass full=true for the whole file.\n",
        at_least = if complete { "" } else { "at least " }
    );
    out.push_str(&head);
    if listed > 0 {
        out.push_str("--- declaration and heading lines ---\n");
        out.push_str(&outline);
    }
    if listed == OUTLINE_SYMBOLS {
        let _ = writeln!(
            out,
            "(only the first {OUTLINE_SYMBOLS} are listed; grep_search with symbol: true finds a specific one)"
        );
    }
    Ok(out)
}

/// `text` cut to `max` bytes on a character boundary, with `…` when something was cut.
fn clip_line(text: &str, max: usize) -> String {
    let end = text.floor_char_boundary(max);
    match end == text.len() {
        true => text.to_owned(),
        false => format!("{}…", &text[..end]),
    }
}

/// `true` for a line worth listing in an outline: a `fn`, `struct`, `impl`, `trait`,
/// `enum`, `class`, `function`, `def`, `export`, `interface`, `type`, `mod` or similar
/// declaration, with or without modifiers such as `pub`, `async` or `static`, an
/// arrow function assignment, or a Markdown heading (`## Title`).
fn is_symbol_line(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    if text.starts_with('#') {
        let hashes = text.len() - text.trim_start_matches('#').len();
        return (1..=6).contains(&hashes) && text[hashes..].starts_with(' ');
    }
    let mut rest = text;
    loop {
        let end = rest
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(rest.len());
        let (word, tail) = (&rest[..end], rest[end..].trim_start());
        match word {
            "fn" | "fun" | "func" | "function" | "def" | "class" | "struct" | "impl" | "trait"
            | "interface" | "enum" | "type" | "mod" | "module" | "union" | "namespace" | "record"
            | "macro_rules" => return true,
            "pub" | "async" | "unsafe" | "extern" | "export" | "default" | "static" | "abstract"
            | "const" | "public" | "private" | "protected" | "final" | "override" | "readonly"
            | "declare" | "sealed" | "partial" => {
                // `pub(crate) fn`, `pub(super) const fn`, `extern "C" fn`
                rest = match tail.chars().next() {
                    Some('(') if word == "pub" => tail.split_once(')').map_or(tail, |(_, after)| after),
                    Some('"') if word == "extern" => {
                        tail[1..].find('"').map_or(tail, |close| &tail[close + 1..])
                    }
                    _ => tail,
                }
                .trim_start();
                if rest.is_empty() {
                    return false;
                }
            }
            _ => return tail.starts_with('=') && tail.contains("=>"),
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Flag,
    Line,
    Seconds,
    Timeout,
    Chars,
    Array,
    Edits,
    ZeroBased,
    BudgetMs,
}

impl Kind {
    fn check(self, value: &Value) -> bool {
        match self {
            Kind::Array => value.is_array(),
            Kind::Text => value.is_string(),
            Kind::Flag => value.is_boolean(),
            Kind::Line => value.as_u64().is_some_and(|line| line >= 1),
            Kind::ZeroBased => value.as_u64().is_some(),
            Kind::BudgetMs => value.as_u64().is_some_and(|ms| (1..=300).contains(&ms)),
            // Clipping bounds are `0 <= start <= end <= 6h`, checked per pair in
            // `multimodal::read` so each format can name its own limit.
            Kind::Seconds => value.as_u64().is_some_and(|secs| secs <= MAX_MEDIA_SECONDS),
            Kind::Timeout => value
                .as_u64()
                .is_some_and(|secs| (1..=MAX_SHELL_TIMEOUT).contains(&secs)),
            Kind::Chars => value
                .as_u64()
                .is_some_and(|chars| (WEB_CHARS.0 as u64..=WEB_CHARS.1 as u64).contains(&chars)),
            Kind::Edits => value.as_array().is_some_and(|edits| {
                (1..=256).contains(&edits.len())
                    && edits.iter().all(|edit| {
                        edit.as_object().is_some_and(|edit| {
                            edit.len() == 2
                                && edit.get("target").is_some_and(Value::is_string)
                                && edit.get("replacement").is_some_and(Value::is_string)
                        })
                    })
            }),
        }
    }

    fn expect(self) -> String {
        match self {
            Kind::Array => "an array".into(),
            Kind::Text => "a string".into(),
            Kind::Flag => "a boolean".into(),
            Kind::Line => "a positive integer".into(),
            Kind::ZeroBased => "a non-negative integer".into(),
            Kind::BudgetMs => "an integer from 1 to 300".into(),
            Kind::Seconds => format!("an integer from 0 to {MAX_MEDIA_SECONDS}"),
            Kind::Timeout => format!("an integer from 1 to {MAX_SHELL_TIMEOUT}"),
            Kind::Chars => "an integer from 1000 to 32768".into(),
            Kind::Edits => "a non-empty array of {target, replacement} objects".into(),
        }
    }
}

fn validate(tool: &str, args: &Map<String, Value>) -> crate::Result<()> {
    let (required, optional): (&[&str], &[(&str, Kind)]) = match tool {
        // A `confirmed` flag from the model grants nothing: the risk classifier and
        // the host decide, so the key is ignored rather than rejected.
        "desktop_act" | "desktop_reflex" if args.contains_key("confirmed") => {
            let mut args = args.clone();
            args.remove("confirmed");
            return validate(tool, &args);
        }
        "read_file" => (
            &["path"],
            &[
                ("start_line", Kind::Line),
                ("end_line", Kind::Line),
                ("full", Kind::Flag),
                ("frames", Kind::Line),
                ("sheet_index", Kind::Line),
                ("visible_cells", Kind::Text),
                ("content_layers", Kind::Array),
                ("start_page", Kind::Line),
                ("end_page", Kind::Line),
                ("start_seconds", Kind::Seconds),
                ("end_seconds", Kind::Seconds),
            ],
        ),
        "list_dir" | "view_image" => (&["path"], &[]),
        "find_files" => (&["pattern"], &[]),
        "grep_search" => (
            &["query"],
            &[
                ("path", Kind::Text),
                ("case_insensitive", Kind::Flag),
                ("regex", Kind::Flag),
                ("symbol", Kind::Flag),
                ("semantic", Kind::Flag),
            ],
        ),
        "office_create" => (
            &["path", "format"],
            &[
                ("title", Kind::Text),
                ("sections", Kind::Array),
                ("sheets", Kind::Array),
                ("slides", Kind::Array),
            ],
        ),
        "write_file" => (&["path", "content"], &[]),
        "edit_file" => (
            &["path"],
            &[
                ("target", Kind::Text),
                ("replacement", Kind::Text),
                ("edits", Kind::Edits),
                ("start_line", Kind::Line),
                ("end_line", Kind::Line),
            ],
        ),
        "shell" => (&["command"], &[("timeout_secs", Kind::Timeout)]),
        "desktop_windows" => (&[], &[]),
        "desktop_observe" => (&[], &[("include_image", Kind::Flag)]),
        "desktop_act" => (&["action"], &[("target", Kind::Text)]),
        "desktop_reflex" => (&["command"], &[]),
        "apply_patch" => (&["patch"], &[]),
        "load_skill" => (&["name"], &[]),
        "code_definition" | "code_hover" => (
            &["path"],
            &[("line", Kind::ZeroBased), ("character", Kind::ZeroBased)],
        ),
        "code_references" => (
            &["path"],
            &[
                ("line", Kind::ZeroBased),
                ("character", Kind::ZeroBased),
                ("include_declarations", Kind::Flag),
            ],
        ),
        "code_symbols" => (&["path"], &[("query", Kind::Text)]),
        "code_diagnostics" => (&["path"], &[("diagnostics_budget_ms", Kind::BudgetMs)]),
        "repo_map" => (
            &[],
            &[
                ("token_budget", Kind::Line),
                ("focus_paths", Kind::Array),
                ("exclude_globs", Kind::Array),
            ],
        ),
        "ast_edit" => (
            &["path", "op"],
            &[
                ("start_line", Kind::ZeroBased),
                ("start_character", Kind::ZeroBased),
                ("end_line", Kind::ZeroBased),
                ("end_character", Kind::ZeroBased),
                ("new_text", Kind::Text),
                ("new_name", Kind::Text),
                ("node_kind", Kind::Text),
                ("expected_text", Kind::Text),
            ],
        ),
        "web_search" => (&["query"], &[("max_results", Kind::Line)]),
        "web_fetch" => (&["url"], &[("max_chars", Kind::Chars)]),
        "browser" => (
            &["action"],
            &[
                ("url", Kind::Text),
                ("selector", Kind::Text),
                ("text", Kind::Text),
                ("js", Kind::Text),
                ("path", Kind::Text),
            ],
        ),
        _ => return Err("unknown tool".into()),
    };
    for key in args.keys() {
        if !required.contains(&key.as_str())
            && !optional.iter().any(|(name, _)| *name == key.as_str())
        {
            // The name is text the model produced; only a plain identifier is echoed back.
            let plain =
                key.len() <= 32 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            let shown = if plain {
                format!(" {key}")
            } else {
                String::new()
            };
            return Err(format!("{tool}: unknown argument{shown}").into());
        }
    }
    for key in required {
        if !args.get(*key).is_some_and(Value::is_string) {
            return Err(format!("{tool}: {key} must be a string").into());
        }
    }
    for (key, kind) in optional {
        if let Some(value) = args.get(*key)
            && !kind.check(value)
        {
            return Err(format!("{tool}: {key} must be {}", kind.expect()).into());
        }
    }
    // `Map` indexing panics on a missing key, so every optional lookup goes through `get`.
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap();
    match tool {
        "read_file"
            if args
                .get("start_line")
                .and_then(Value::as_u64)
                .zip(args.get("end_line").and_then(Value::as_u64))
                .is_some_and(|(start, end)| start > end) =>
        {
            return Err("read_file: start_line must not exceed end_line".into());
        }
        "edit_file" => {
            let has = |key: &str| args.contains_key(key);
            let start = args.get("start_line").and_then(Value::as_u64);
            let end = args.get("end_line").and_then(Value::as_u64);
            let range = start.is_some() || end.is_some();
            if has("edits") {
                if range || has("target") || has("replacement") {
                    return Err(if range {
                        "edit_file: start_line/end_line cannot be combined with edits"
                    } else {
                        "edit_file: give either target and replacement, or edits"
                    }
                    .into());
                }
            } else if range {
                // A line range replaces those lines: replacement is required, target only verifies them.
                let Some(start) = start else {
                    return Err(
                        "edit_file: a line range needs start_line (end_line defaults to start_line)"
                            .into(),
                    );
                };
                if start > end.unwrap_or(start) {
                    return Err("edit_file: start_line must not exceed end_line".into());
                }
                if !has("replacement") {
                    return Err("edit_file: a line range needs replacement; target is optional".into());
                }
            } else if !(has("target") && has("replacement")) {
                return Err("edit_file: give either target and replacement, or edits".into());
            }
            let targets = args
                .get("edits")
                .and_then(Value::as_array)
                .map(|edits| {
                    edits
                        .iter()
                        .map(|edit| edit["target"].as_str().unwrap())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| {
                    args.get("target")
                        .and_then(Value::as_str)
                        .into_iter()
                        .collect()
                });
            if targets.iter().any(|target| target.is_empty()) {
                return Err("edit_file: target must not be empty".into());
            }
        }
        "find_files" if text("pattern").is_empty() => {
            return Err("find_files: pattern must not be empty".into());
        }
        "grep_search" if text("query").is_empty() => {
            return Err("grep_search: query must not be empty".into());
        }
        "web_fetch" if text("url").is_empty() => {
            return Err("web_fetch: url must not be empty".into());
        }
        "browser" => match text("action") {
            "navigate" => {
                if args.get("url").and_then(Value::as_str).is_none_or(str::is_empty) {
                    return Err("browser: navigate requires a non-empty url".into());
                }
            }
            "text" => {}
            "click" => {
                if args
                    .get("selector")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err("browser: click requires a non-empty selector".into());
                }
            }
            "type" => {
                if args
                    .get("selector")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err("browser: type requires a non-empty selector".into());
                }
                if args.get("text").and_then(Value::as_str).is_none() {
                    return Err("browser: type requires text".into());
                }
            }
            "eval" => {
                if args.get("js").and_then(Value::as_str).is_none_or(str::is_empty) {
                    return Err("browser: eval requires non-empty js".into());
                }
            }
            "screenshot" => {
                if args.get("path").and_then(Value::as_str).is_some_and(str::is_empty) {
                    return Err("browser: screenshot path must not be empty".into());
                }
            }
            other => {
                return Err(format!(
                    "browser: unknown action {other:?} (expected navigate, text, click, type, eval, or screenshot)"
                )
                .into());
            }
        },
        _ => (),
    }
    Ok(())
}

pub(crate) async fn bounded_read(
    reader: impl tokio::io::AsyncRead + Unpin,
) -> crate::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take((OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > OUTPUT_LIMIT {
        return Err("shell output exceeds limit".into());
    }
    Ok(bytes)
}

// Tokio's Windows pipe reads use blocking threads. Dropping an in-flight read
// still leaves runtime shutdown waiting for the last inherited writer to exit.
#[cfg(windows)]
async fn read_pipe(reader: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    unsafe extern "system" {
        fn PeekNamedPipe(pipe: RawHandle, data: *mut u8, size: u32, read: *mut u32,
            available: *mut u32, left: *mut u32) -> i32;
    }
    loop {
        let mut available = 0;
        let null = std::ptr::null_mut();
        if unsafe { PeekNamedPipe(reader.as_raw_handle(), std::ptr::null_mut(), 0, null, &mut available, null) } == 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::BrokenPipe { Ok(0) } else { Err(error) };
        }
        if available > 0 {
            let count = buf.len().min(available as usize);
            tokio::task::consume_budget().await;
            return std::io::Read::read(reader, &mut buf[..count]);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

struct PipeCapture {
    text: String,
    bytes: usize,
    lines: usize,
    newline: bool,
}

/// Drains until EOF or the Windows post-exit cutoff so the shell never blocks on a full pipe.
async fn drain_bounded_read(
    limit: usize,
    #[cfg(unix)] mut reader: impl tokio::io::AsyncRead + Unpin,
    #[cfg(unix)] mut frame: Option<&mut shell_pool::Frame<'_>>,
    #[cfg(windows)] mut reader: File,
    #[cfg(windows)] mut exit: tokio::sync::watch::Receiver<()>,
) -> crate::Result<PipeCapture> {
    let head_keep = if limit == OUTPUT_LIMIT { limit / 2 } else { limit - 64 * 1024 };
    let mut lines = 0;
    let mut newline = false;
    let tail_keep = limit - head_keep;

    let mut head = Vec::new();
    let mut tail = VecDeque::new();
    let mut truncated = false;
    let mut total: usize = 0;
    let mut buf = [0u8; 4096];

    // A launched Windows GUI may keep the shell's pipes open for its entire lifetime.
    #[cfg(windows)]
    let mut cutoff = std::pin::pin!(async {
        let _ = exit.changed().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    loop {
        #[cfg(windows)]
        let n = tokio::select! {
            biased;
            _ = &mut cutoff => break,
            read = read_pipe(&mut reader, &mut buf) => read?,
        };
        #[cfg(unix)]
        let n = match &mut frame {
            Some(frame) => frame.read(&mut reader, &mut buf).await?,
            None => reader.read(&mut buf).await?,
        };
        if n == 0 {
            break;
        }
        total = total.saturating_add(n);
        let chunk = &buf[..n];
        lines += chunk.iter().filter(|&&b| b == b'\n').count();
        newline = chunk.last() == Some(&b'\n');
        if !truncated {
            if head.len() + n <= limit {
                head.extend_from_slice(chunk);
                continue;
            }
            truncated = true;
            if head.len() > head_keep {
                let overflow = head.split_off(head_keep);
                append_tail(&mut tail, &overflow, tail_keep);
            }
            let head_need = head_keep.saturating_sub(head.len());
            let (to_head, to_tail) = chunk.split_at(head_need.min(n));
            head.extend_from_slice(to_head);
            append_tail(&mut tail, to_tail, tail_keep);
        } else if tail_keep != 0 {
            append_tail(&mut tail, chunk, tail_keep);
        }
    }

    let capture = |text| PipeCapture { text, bytes: total, lines: lines + usize::from(total > 0 && !newline), newline };
    if !truncated {
        return Ok(capture(decode_shell_bytes(&head)));
    }
    let omitted = total.saturating_sub(head.len() + tail.len());
    // Only the retention boundaries were cut: the head ends mid-stream and the tail
    // starts there, so a character split by them is trimmed and nothing else is.
    let mut out = decode_cut_shell_bytes(&head, Cut { start: false, end: true });
    out.push_str(&format!(
        "\n... [output truncated: {omitted} bytes omitted; total {total} bytes] ...\n"
    ));
    out.push_str(&decode_cut_shell_bytes(
        tail.make_contiguous(),
        Cut { start: true, end: false },
    ));
    Ok(capture(out))
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn shell_keeps_output_when_a_descendant_holds_the_pipe_open() {
    use std::os::windows::io::OwnedHandle;
    let (reader, mut writer) = std::io::pipe().unwrap();
    let reader = File::from(OwnedHandle::from(reader));
    let (exited, exit) = tokio::sync::watch::channel(());
    std::io::Write::write_all(&mut writer, b"launched").unwrap();
    drop(exited);
    let output = tokio::time::timeout(Duration::from_secs(2), drain_bounded_read(OUTPUT_LIMIT, reader, exit))
        .await
        .expect("still waiting for the descendant to close the pipe")
        .unwrap();
    assert_eq!(output.text, "launched");
}

/// How long a child whose containment failed may take to end before the cleanup error is
/// reported. The child also carries kill-on-drop, so a child outliving this stays killed.
const CONTAINMENT_CLEANUP: Duration = Duration::from_secs(5);

async fn contain_child(
    child: &mut tokio::process::Child,
    attach: impl FnOnce(&tokio::process::Child) -> Option<platform::Group>,
) -> crate::Result<platform::Group> {
    let Some(group) = attach(child) else {
        let mut report = String::from("shell containment initialization failed");
        if let Err(error) = child.start_kill() {
            report.push_str(&format!("; termination failed: {error}"));
        }
        match tokio::time::timeout(CONTAINMENT_CLEANUP, child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => report.push_str(&format!("; reap failed: {error}")),
            Err(_) => report.push_str("; reap timed out"),
        }
        return Err(report.into());
    };
    Ok(group)
}

const CP_UTF8: u32 = 65001;
const CP_GBK: u32 = 936;

#[cfg(not(windows))]
fn unavailable_code_page(_: u32, _: bool, _: &[u8]) -> Option<String> {
    None
}

/// Which ends of a buffer continue beyond it: a retained head was cut at its end, a
/// retained tail at its start. A complete capture is cut at neither.
#[derive(Clone, Copy, Default)]
struct Cut {
    start: bool,
    end: bool,
}

/// Decode a complete capture: nothing was cut, so nothing is dropped.
pub(crate) fn decode_shell_bytes(bytes: &[u8]) -> String {
    decode_shell_bytes_cut(bytes, false)
}

/// Decode a capture whose tail was cut when it was bounded.
pub(crate) fn decode_shell_bytes_cut(bytes: &[u8], cut_end: bool) -> String {
    decode_cut_shell_bytes(bytes, Cut { start: false, end: cut_end })
}

fn decode_cut_shell_bytes(bytes: &[u8], cut: Cut) -> String {
    #[cfg(windows)]
    {
        decode_shell_bytes_with(
            bytes,
            active_windows_code_page(),
            decode_windows_code_page,
            cut,
        )
    }
    #[cfg(not(windows))]
    {
        decode_shell_bytes_with(bytes, 0, unavailable_code_page, cut)
    }
}

/// UTF-8 text of `bytes`, or `None` when they are not UTF-8. Only a leading continuation
/// sequence (cut start) and a trailing incomplete sequence (cut end) are dropped.
fn utf8_shell_text(bytes: &[u8], cut: Cut) -> Option<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        Err(error) if cut.end && error.error_len().is_none() => {
            Some(std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?.to_owned())
        }
        Err(_) => None,
    }
}

/// Bytes a cut may have split: continuation bytes at a cut start, and the lead byte of a
/// double-byte character at a cut end.
fn without_split_head(bytes: &[u8], cut: Cut) -> &[u8] {
    if !cut.start {
        return bytes;
    }
    let drop = bytes
        .iter()
        .take(3)
        .take_while(|byte| (**byte & 0xC0) == 0x80)
        .count();
    &bytes[drop..]
}

fn without_split_gbk_tail(bytes: &[u8], cut: Cut) -> &[u8] {
    if !cut.end {
        return bytes;
    }
    let mut index = 0;
    while index < bytes.len() {
        let lead = bytes[index];
        if lead < 0x80 {
            index += 1;
        } else if (0x81..=0xFE).contains(&lead) {
            if index + 1 == bytes.len() {
                return &bytes[..index];
            }
            index += 2;
        } else {
            return bytes;
        }
    }
    bytes
}

fn decode_shell_bytes_with<F>(bytes: &[u8], code_page: u32, mut convert: F, cut: Cut) -> String
where
    F: FnMut(u32, bool, &[u8]) -> Option<String>,
{
    let bytes = without_split_head(bytes, cut);
    if let Some(text) = utf8_shell_text(bytes, cut) {
        return text;
    }
    if code_page == CP_UTF8 || code_page == CP_GBK {
        let bytes = without_split_gbk_tail(bytes, cut);
        if let Some(text) = convert(CP_GBK, true, bytes) {
            return text;
        }
        return String::from_utf8_lossy(bytes).into_owned();
    }
    if let Some(text) = convert(code_page, false, bytes) {
        return text;
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(windows)]
fn active_windows_code_page() -> u32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetACP() -> u32;
    }
    unsafe { GetACP() }
}

#[cfg_attr(not(test), allow(dead_code))]
const MB_ERR_INVALID_CHARS: u32 = 0x8;

/// `MultiByteToWideChar` validates CP_UTF8 and CP936 only when asked to; a strict
/// conversion must be refused by the API itself, not by inspecting its result.
#[cfg_attr(not(test), allow(dead_code))]
fn conversion_flags(code_page: u32, strict: bool) -> u32 {
    if strict && matches!(code_page, CP_UTF8 | CP_GBK) {
        MB_ERR_INVALID_CHARS
    } else {
        0
    }
}

#[cfg(any(windows, test))]
fn valid_gbk(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte < 0x80 {
            index += 1;
            continue;
        }
        if !(0x81..=0xFE).contains(&byte) || index + 1 >= bytes.len() {
            return false;
        }
        let trail = bytes[index + 1];
        if !((0x40..=0x7E).contains(&trail) || (0x80..=0xFE).contains(&trail)) {
            return false;
        }
        index += 2;
    }
    true
}

#[cfg(windows)]
fn decode_windows_code_page(code_page: u32, strict: bool, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    if strict && code_page == CP_GBK && !valid_gbk(bytes) {
        return None;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            multi_byte_str: *const u8,
            multi_byte_len: i32,
            wide_char_str: *mut u16,
            wide_char_len: i32,
        ) -> i32;
    }
    let flags = conversion_flags(code_page, strict);
    let len = i32::try_from(bytes.len()).ok()?;
    let needed = unsafe {
        MultiByteToWideChar(code_page, flags, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    let written = unsafe {
        MultiByteToWideChar(code_page, flags, bytes.as_ptr(), len, wide.as_mut_ptr(), needed)
    };
    if written <= 0 {
        return None;
    }
    wide.truncate(written as usize);
    let text = if strict {
        String::from_utf16(&wide).ok()?
    } else {
        String::from_utf16_lossy(&wide)
    };
    if strict && text.contains('\u{FFFD}') {
        return None;
    }
    Some(text)
}

fn append_tail(tail: &mut VecDeque<u8>, chunk: &[u8], limit: usize) {
    if chunk.len() >= limit {
        tail.clear();
        tail.extend(&chunk[chunk.len() - limit..]);
        return;
    }
    let excess = (tail.len() + chunk.len()).saturating_sub(limit);
    if excess > 0 {
        tail.drain(..excess);
    }
    tail.extend(chunk);
}

fn open_skills_roots(paths: Vec<PathBuf>) -> Vec<(PathBuf, Arc<Dir>)> {
    let mut roots = Vec::new();
    for p in paths {
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Ok(canonical) = p.canonicalize() else {
            continue;
        };
        if roots.iter().any(|(existing, _)| *existing == canonical) {
            continue;
        }
        if let Ok(dir) = platform::open_absolute_dir(&canonical) {
            roots.push((canonical, Arc::new(dir)));
        }
    }
    roots
}

fn strip_skills_prefix<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    if let Ok(rest) = path.strip_prefix(root) {
        return Some(rest);
    }
    let plain_root = platform::display_path(root);
    path.strip_prefix(Path::new(&plain_root)).ok()
}

impl Tools {
    async fn browser_call(&self, args: &Value) -> crate::Result<String> {
        let action = args["action"].as_str().unwrap_or("");
        match action {
            "navigate" => self.browser.navigate(args["url"].as_str().unwrap()).await,
            "text" => {
                self.browser
                    .text(args.get("selector").and_then(Value::as_str))
                    .await
            }
            "click" => self.browser.click(args["selector"].as_str().unwrap()).await,
            "type" => {
                self.browser
                    .type_text(
                        args["selector"].as_str().unwrap(),
                        args["text"].as_str().unwrap(),
                    )
                    .await
            }
            "eval" => self.browser.eval(args["js"].as_str().unwrap()).await,
            "screenshot" => {
                if !self.write || self.sandbox == SandboxPolicy::ReadOnly {
                    return Err("tool permission denied".into());
                }
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("screenshot.png");
                // Query the live page, not a model-supplied asset list. Return only a
                // boolean, never resource URLs (which may contain signed parameters).
                let resource_state = self.browser.eval(r#"(() => {
                    const test = /(?:fixture|mock|test[-_]?floor|test[-_]?scene|harness|sandbox|placeholder|\/tests?\/|debug=)/i;
                    const visual = /\.(?:png|jpe?g|webp|gif|svg|avif|glb|gltf|ktx2?)$/i;
                    const auxiliary = /\.(?:woff2?|atlas|css)$/i;
                    // A failed resource lookup is not proof of a self-contained page.
                    const local = (location.protocol === 'file:' && !location.hostname) ||
                        ['127.0.0.1', 'localhost', '[::1]'].includes(location.hostname);
                    const entries = performance.getEntriesByType('resource');
                    if (local && !test.test(location.href) && entries.every(r => r.name.startsWith('data:') || r.name.startsWith('blob:')) &&
                        !document.querySelector('iframe,object,embed,link[href],script[src]') &&
                        Array.from(document.images).every(i => i.complete && i.naturalWidth > 0 && /^(data|blob):/.test(i.currentSrc))) return 2;
                    let loaded = false;
                    for (const r of entries) {
                        const path = r.name.split(/[?#]/, 1)[0];
                        const isVisual = visual.test(path);
                        if (!isVisual && !auxiliary.test(path)) continue;
                        if (test.test(r.name) || r.responseStatus >= 400) return false;
                        if (isVisual && r.responseStatus >= 200 && r.responseStatus < 300 &&
                            r.decodedBodySize > 0) loaded = true;
                    }
                    return loaded && !test.test(location.href) && Array.from(document.images).every(i =>
                        !i.getClientRects().length || (i.complete && i.naturalWidth > 0 && i.naturalHeight > 0));
                })()"#).await.unwrap_or_default();
                let resources = resource_state == "true";
                let inline = resource_state == "2";
                let png = self.browser.screenshot_png().await?;
                let bytes = png.len();
                let (dir, name) = self.parent(path, true, false)?;
                let _lock = dir.lock()?;
                let mode = dir.open_file(&name)?.map(|(_, mode)| mode);
                dir.write(&name, &png, mode)?;
                use sha2::{Digest, Sha256};
                let digest = Sha256::digest(&png);
                Ok(format!("Screenshot saved to {path} ({bytes} bytes) inline={inline} production={resources} sha256={digest:x}"))
            }
            _ => Err("browser: unknown action".into()),
        }
    }

    /// Fetches a public HTTPS page: the host is resolved here, filtered, and pinned so the
    /// connection cannot be re-resolved to a private address.
    async fn web_fetch(&self, args: &Value) -> crate::Result<String> {
        let url = web_url(args["url"].as_str().unwrap_or(""))?;
        let max_chars = args["max_chars"]
            .as_u64()
            .unwrap_or(WEB_DEFAULT_CHARS as u64) as usize;
        let client = Self::pinned_client(&url).await?;
        fetch_pinned(client, url, max_chars).await
    }

    async fn pinned_client(url: &Url) -> crate::Result<Client> {
        let host = url
            .host_str()
            .unwrap_or("")
            .trim_matches(['[', ']'])
            .to_owned();
        let port = url.port_or_known_default().unwrap_or(443);
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(WEB_TIMEOUT)
            .timeout(WEB_TIMEOUT);
        match host.parse::<IpAddr>() {
            Ok(ip) => {
                if !is_public(ip) {
                    return Err("web_fetch: address is not public".into());
                }
            }
            Err(_) => {
                let resolved = tokio::time::timeout(
                    WEB_TIMEOUT,
                    tokio::net::lookup_host((host.as_str(), port)),
                )
                .await
                .map_err(|_| "web_fetch: DNS lookup timed out")?
                .map_err(|_| "web_fetch: host not found")?;
                let addrs: Vec<SocketAddr> = resolved.filter(|addr| is_public(addr.ip())).collect();
                if addrs.is_empty() {
                    return Err("web_fetch: address is not public".into());
                }
                builder = builder.resolve_to_addrs(&host, &addrs);
            }
        }
        builder
            .build()
            .map_err(|_| "web_fetch: request failed".into())
    }
}

/// Accepts only `https` URLs without credentials or control characters.
pub(crate) fn web_url(raw: &str) -> crate::Result<Url> {
    if raw.len() > WEB_URL_LIMIT || raw.chars().any(char::is_control) {
        return Err("web_fetch: invalid URL".into());
    }
    let url = Url::parse(raw).map_err(|_| "web_fetch: invalid URL")?;
    if url.scheme() != "https" {
        return Err("web_fetch: only https URLs are allowed".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("web_fetch: URL must not contain credentials".into());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("web_fetch: invalid URL".into());
    }
    Ok(url)
}

/// False for every address that is not globally reachable unicast: the local machine, private
/// and special-purpose networks, and the IPv6 forms that embed or translate such an IPv4
/// address (mapped, compatible, 6to4, NAT64). Only `2000::/3` counts as global IPv6.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            // `::ffff:a.b.c.d` (mapped) and `::a.b.c.d` (the deprecated compatible form).
            if let Some(v4) = ip.to_ipv4() {
                return is_public_v4(v4);
            }
            let s = ip.segments();
            if s[0] & 0xe000 != 0x2000 {
                return false;
            }
            match (s[0], s[1]) {
                (0x2001, 0x0000..=0x01ff) => false, // IETF protocol assignments, Teredo included
                (0x2001, 0x0db8) => false,          // documentation
                (0x2002, _) => is_public_v4(Ipv4Addr::new(
                    (s[1] >> 8) as u8,
                    s[1] as u8,
                    (s[2] >> 8) as u8,
                    s[2] as u8,
                )), // 6to4 carries the IPv4 address
                (0x3fff, 0x0000..=0x0fff) => false, // documentation (RFC 9637)
                _ => true,
            }
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || o[0] == 0 // "this network"
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // shared address space (CGNAT)
        || (o[0] == 192 && o[1] == 0 && matches!(o[2], 0 | 2)) // IETF assignments, TEST-NET-1
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 6to4 relay anycast, deprecated
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // TEST-NET-2
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // TEST-NET-3
        || o[0] >= 240) // reserved
}

/// What the approval prompt and the tool line show for a `web_fetch`: scheme, host, port
/// and path. The query, where signatures and tokens travel, and the fragment are left out,
/// and a credential-shaped token in the path is redacted. The raw URL is never displayed.
pub(crate) fn web_summary(url: &Url) -> String {
    let mut out = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
    if let Some(port) = url.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(url.path());
    if url.query().is_some() {
        out.push_str("?…");
    }
    crate::progress::redact_shapes(&out)
}

/// The summary for a URL that passes the gate, otherwise the gate's reason.
pub(crate) fn web_label(raw: &str) -> String {
    match web_url(raw) {
        Ok(url) => web_summary(&url),
        Err(reason) => reason
            .to_string()
            .split_once(": ")
            .map_or_else(|| reason.to_string(), |(_, why)| why.to_owned()),
    }
}

/// Performs one request with a client whose resolver is already pinned and turns the body
/// into bounded plain text; the body of an error status is never read.
pub(crate) async fn fetch_pinned(
    client: Client,
    url: Url,
    max_chars: usize,
) -> crate::Result<String> {
    let response = match client.get(url).send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            return Err("web_fetch: timed out (15s)".into());
        }
        Err(_) => return Err("web_fetch: request failed".into()),
    };
    if !response.status().is_success() {
        return Err(format!("web_fetch: HTTP status {}", response.status().as_u16()).into());
    }
    let kind = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let html = matches!(kind.as_str(), "text/html" | "application/xhtml+xml");
    let textual = html
        || kind.starts_with("text/")
        || matches!(
            kind.as_str(),
            "application/json" | "application/xml" | "application/javascript"
        )
        || kind.ends_with("+json")
        || kind.ends_with("+xml");
    if !textual {
        return Err("web_fetch: unsupported content type".into());
    }
    let body = web_body(response).await?;
    let text = String::from_utf8_lossy(&body);
    let text = if html {
        html_to_text(&text)
    } else {
        tidy_text(&text)
    };
    // A page may print somebody's key; it is not passed on to the model, the screen or the store.
    Ok(clip_chars(
        &crate::progress::redact_shapes(&text),
        max_chars,
    ))
}

async fn web_body(response: reqwest::Response) -> crate::Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "web_fetch: response interrupted")?;
        if chunk.len() > WEB_BODY - body.len() {
            return Err("web_fetch: response exceeds 512 KiB".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The tag that starts at `<`: its name, whether it closes (`</`), and the index just past
/// its `>` (the whole input when the `>` is missing). A quoted attribute value may hold `<`
/// and `>`. The name runs to the first byte that is neither a letter, a digit, `-` nor `_`,
/// so `</script-foo>` and `<script_widget>` are not the `script` element. `delimited` records
/// whether that byte is whitespace, `/` or `>`; callers matching a name must require it.
struct Tag<'a> {
    name: &'a str,
    closing: bool,
    end: usize,
    delimited: bool,
}

/// `tail` must start with `<`; `None` when this `<` is literal text (`a < b`).
fn tag_at(tail: &str) -> Option<Tag<'_>> {
    let bytes = tail.as_bytes();
    let second = *bytes.get(1)?;
    if !(second.is_ascii_alphabetic() || matches!(second, b'/' | b'!' | b'?')) {
        return None;
    }
    let closing = second == b'/';
    let start = usize::from(closing) + 1;
    let name_end = bytes[start..]
        .iter()
        .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        .map_or(bytes.len(), |at| start + at);
    let mut quote = 0u8;
    let end = bytes[start..]
        .iter()
        .position(|&b| {
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
                false
            } else if matches!(b, b'"' | b'\'') {
                quote = b;
                false
            } else {
                b == b'>'
            }
        })
        .map_or(bytes.len(), |at| start + at + 1);
    let delimited = bytes
        .get(name_end)
        .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'));
    Some(Tag {
        name: &tail[start..name_end],
        closing,
        end,
        delimited,
    })
}

/// Where a comment starting at `<!--` ends: just past its `-->`, or past the `>` of an empty
/// comment closed abruptly (`<!-->` or `<!--->`); the whole input when it never closes.
/// `None` when `html` does not start with `<!--`.
fn comment_end(html: &str) -> Option<&str> {
    let rest = html.strip_prefix("<!--")?;
    if let Some(after) = rest.strip_prefix("->").or_else(|| rest.strip_prefix('>')) {
        return Some(after);
    }
    Some(rest.find("-->").map_or("", |end| &rest[end + 3..]))
}

/// Where a `<script>` or `<style>` block ends given the input after its opening tag: just
/// past the `>` of its own end tag (`</name` followed by whitespace, `/` or `>`), the whole
/// input when the `>` is missing, or `None` when the block is never closed. A quoted
/// attribute value on the end tag may hold `>`; the tag ends after its real `>`. The name is
/// compared bytewise, so a `</` followed by a multi-byte character is only a candidate that
/// does not match, not the end of the scan.
fn raw_end<'a>(rest: &'a str, name: &str) -> Option<&'a str> {
    let mut scan = rest;
    while let Some(at) = scan.find("</") {
        let tail = &scan[at..];
        // Too short to hold any close tag from here on. The slice behind the name is a
        // char boundary only once the ASCII name has matched, so it is checked second.
        let after = tail.as_bytes()[2..].get(..name.len())?;
        if after.eq_ignore_ascii_case(name.as_bytes())
            && tail[2 + name.len()..]
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
        {
            // The name is matched first, at a bounded cost per candidate, so the
            // quote-aware scan of the tag runs once and the block scan stays linear.
            return tag_at(tail).map(|tag| &tail[tag.end..]);
        }
        scan = &tail[2..];
    }
    None
}

/// Whether dropping this tag leaves a line break: closing block elements and `<br>`.
fn block_break(tag: &Tag<'_>) -> bool {
    if tag.closing {
        ["p", "div", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6"]
            .iter()
            .any(|name| tag.name.eq_ignore_ascii_case(name))
    } else {
        tag.name.eq_ignore_ascii_case("br")
    }
}

fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some('\u{a0}'),
        _ if name.starts_with("#x") || name.starts_with("#X") => {
            u32::from_str_radix(&name[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        _ if name.starts_with('#') => name[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

/// Decodes the handful of entities that matter; an unknown or invalid one stays literal.
/// The lookahead for `;` is bounded to the longest entity, so a page of bare `&` is linear.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        let (before, tail) = rest.split_at(at);
        out.push_str(before);
        let decoded = tail.as_bytes()[1..]
            .iter()
            .take(13)
            .position(|&b| b == b';')
            .and_then(|end| decode_entity(&tail[1..1 + end]).map(|char| (char, end + 2)));
        match decoded {
            Some((char, consumed)) => {
                out.push(char);
                rest = &tail[consumed..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Visible text of an HTML page in one pass: a comment, a `<script>` or `<style>` block is
/// skipped where it starts, so a `<script>` inside a comment does not swallow the text after
/// the comment and a comment inside a script does not end it early; an empty comment closed
/// abruptly ends at its `>`; tags are dropped with block breaks kept as newlines; entities
/// are decoded last so escaped markup stays literal.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    loop {
        let Some(at) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = comment_end(rest) {
            rest = after;
            continue;
        }
        let Some(tag) = tag_at(rest) else {
            out.push('<');
            rest = &rest[1..];
            continue;
        };
        rest = &rest[tag.end..];
        let name = tag.name;
        if !tag.closing
            && (name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style"))
        {
            rest = raw_end(
                rest,
                if name.eq_ignore_ascii_case("script") {
                    "script"
                } else {
                    "style"
                },
            )
            .unwrap_or("");
        } else if block_break(&tag) {
            out.push('\n');
        }
    }
    tidy_text(&decode_entities(&out))
}

/// Control characters dropped (tabs become spaces), whitespace inside each line collapsed,
/// empty lines removed.
fn tidy_text(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let clean: String = line
            .chars()
            .map(|c| if c == '\t' { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect();
        let collapsed = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    lines.join("\n")
}

/// At most `max_chars` characters and `OUTPUT_LIMIT - 16` bytes, with a marker when cut.
fn clip_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    let mut out: String = text.chars().take(max_chars).collect();
    let limit = OUTPUT_LIMIT - 16;
    let cut_bytes = out.len() > limit;
    if cut_bytes {
        let mut end = limit;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    if cut_bytes || total > max_chars {
        out.push_str("\n[truncated]");
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::platform::{atomic_config, config_lock, open_absolute, open_absolute_dir};
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
        time::Instant,
    };

    struct Root(std::path::PathBuf);
    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "lyon-tools-test-{}-{}",
                std::process::id(),
                platform::serial()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn tools(&self, write: bool, shell: bool) -> Tools {
            Tools::new(&self.0, write, shell).unwrap()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[tokio::test]
    async fn multimodal_odf_shared_strings_and_frames() -> crate::Result<()> {
        use std::process::Command;
        let root = Root::new();
        let tools = root.tools(false, false);
        let package = |path: &str, parts: &[(&str, &str)]| -> crate::Result<()> {
            let mut zip = zip::ZipWriter::new(File::create(root.0.join(path))?);
            for (name, xml) in parts {
                zip.start_file(*name, zip::write::FileOptions::default())?;
                std::io::Write::write_all(&mut zip, xml.as_bytes())?;
            }
            zip.finish()?;
            Ok(())
        };
        for (path, kind) in [
            ("example.odt", "text"),
            ("example.ods", "spreadsheet"),
            ("example.odp", "presentation"),
        ] {
            let mimetype = format!("application/vnd.oasis.opendocument.{kind}");
            package(
                path,
                &[
                    ("mimetype", mimetype.as_str()),
                    (
                        "content.xml",
                        "<office:document-content><office:body><text:h>标题</text:h><text:p>A &amp; B</text:p><table:table><table:table-row><table:table-cell><text:p>42</text:p></table:table-cell></table:table-row></table:table></office:body></office:document-content>",
                    ),
                ],
            )?;
            let data = call(&tools, "read_file", json!({"path":path})).await?;
            assert!(data.contains("标题") && data.contains("A & B") && data.contains("| 42 |"));
        }
        package(
            "r.xlsx",
            &[
                (
                    "[Content_Types].xml",
                    "<Types><Override PartName='/xl/workbook.xml' ContentType='application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml'/></Types>",
                ),
                (
                    "_rels/.rels",
                    "<Relationships><Relationship Id='rId1' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument' Target='xl/workbook.xml'/></Relationships>",
                ),
                (
                    "xl/workbook.xml",
                    "<workbook><sheets><sheet name='Budget' r:id='rId2'/></sheets></workbook>",
                ),
                (
                    "xl/_rels/workbook.xml.rels",
                    "<Relationships><Relationship Id='rId2' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet' Target='worksheets/sheet7.xml'/></Relationships>",
                ),
                (
                    "xl/sharedStrings.xml",
                    "<sst><si><r><t>Tea</t></r><r><t>m</t></r></si></sst>",
                ),
                (
                    "xl/worksheets/sheet7.xml",
                    "<worksheet><sheetData><row><c r='A1' t='s'><v>0</v></c><c r='B1'><f>2+2</f><v>4</v></c></row></sheetData></worksheet>",
                ),
            ],
        )?;
        let data = call(
            &tools,
            "read_file",
            json!({"path":"r.xlsx","content_layers":["data"]}),
        )
        .await?;
        assert!(data.contains("A1: Team") && data.contains("B1: 4") && !data.contains("2+2"));
        if ["ffmpeg", "ffprobe"]
            .iter()
            .any(|cmd| Command::new(cmd).arg("-version").output().is_err())
        {
            return Ok(());
        }
        let status = Command::new("ffmpeg")
            .current_dir(&root.0)
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=blue:size=96x64:duration=1",
                "-an",
                "-vcodec",
                "mpeg4",
                "-movflags",
                "+faststart",
                "video.mp4",
            ])
            .status()?;
        assert!(status.success());
        let (info, images) = tools
            .media_call("read_file", &json!({"path":"video.mp4","frames":1}))?
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&info)?["streams"][0]["width"],
            96
        );
        assert_eq!(images.len(), 1);
        assert!(images[0].starts_with("data:image/png;base64,iVBOR"));
        Ok(())
    }

    #[tokio::test]
    async fn office_create_multimodal_roundtrip_and_recalculation() -> crate::Result<()> {
        use std::process::Command;
        let root = Root::new();
        let tools = root.tools(true, false);
        let table = json!({"headers":["Name","Units"],"rows":[["R&D",42]]});
        let doc = json!({"path":"a.docx","format":"docx","title":"Report","sections":[{"type":"heading","level":2,"text":"Overview"},{"paragraph":"A < B"},{"bullets":["first"]},{"table":table},{"callout":"Important"}]});
        let xls = json!({"path":"b.xlsx","format":"xlsx","sheets":[{"name":"Expenses","rows":[["Item","Price","Units","Total"],["Alpha",2,3,"=B2*C2"],["Beta",3,5,"=B3*C3"],["Gamma",7,8,"=B4*C4"],[true,null,null,"=SUM(D2:D4)"]]},{"name":"Copy","rows":[["=Expenses!D5"]]}]});
        let ppt = json!({"path":"c.pptx","format":"pptx","slides":[{"title":"Overview","subtitle":"Quarterly","bullets":["Alpha"],"table":table,"notes":"private summary"},{"title":"Conclusion","notes":"next steps"}]});
        assert!(
            call(&root.tools(false, false), "office_create", doc.clone())
                .await
                .is_err()
        );
        let mut bad = doc.clone();
        bad["path"] = json!("../escape.docx");
        assert!(call(&tools, "office_create", bad).await.is_err());
        symlink("..", root.0.join("link"))?;
        bad = doc.clone();
        bad["path"] = json!("link/escape.docx");
        assert!(call(&tools, "office_create", bad).await.is_err());
        let external = ["soffice", "pdftotext"]
            .iter()
            .all(|c| Command::new(c).arg("--version").output().is_ok());
        for (args, expected, pdf, check) in [
            (
                doc,
                vec!["## Overview", "- first", "| R&D | 42 |", "A < B"],
                "a.pdf",
                "Overview",
            ),
            (
                xls,
                vec!["=SUM(D2:D4)", "=Expenses!D5", "A5: TRUE"],
                "b.pdf",
                "77",
            ),
            (
                ppt,
                vec![
                    "# Overview",
                    "private summary",
                    "| R&D | 42 |",
                    "next steps",
                ],
                "c.pdf",
                "Overview",
            ),
        ] {
            let path = args["path"].as_str().unwrap();
            let start = Instant::now();
            for _ in 0..100 {
                std::hint::black_box(office_write::create(&args)?);
            }
            eprintln!("OOXML {path}: {:?} mean (100 runs)", start.elapsed() / 100);
            let start = Instant::now();
            call(&tools, "office_create", args.clone()).await?;
            eprintln!("office_create {path}: {:?}", start.elapsed());
            let read = call(
                &tools,
                "read_file",
                json!({"path":path,"content_layers":["data","formulas"]}),
            )
            .await?;
            for text in expected {
                assert!(read.contains(text), "{read}");
            }
            if !external {
                continue;
            }
            if path.ends_with(".xlsx")
                && cfg!(target_os = "linux")
                && !Path::new("/usr/lib/libreoffice/program/libsclo.so").exists()
            {
                continue;
            }
            let output = Command::new("soffice")
                .current_dir(&root.0)
                .arg(format!(
                    "-env:UserInstallation=file://{}/office",
                    root.0.display()
                ))
                .args(["--headless", "--convert-to", "pdf", path])
                .output()?;
            // Reopen the produced package independently of our own reader: a valid ZIP
            // with its XML parts must exist even where LibreOffice is unavailable.
            {
                let mut z = zip::ZipArchive::new(std::fs::File::open(root.0.join(path))?)?;
                let main = match path.rsplit('.').next().unwrap() {
                    "docx" => "word/document.xml",
                    "xlsx" => "xl/worksheets/sheet1.xml",
                    _ => "ppt/slides/slide1.xml",
                };
                let mut xml = String::new();
                std::io::Read::read_to_string(&mut z.by_name(main)?, &mut xml)?;
                assert!(xml.contains('<') && xml.contains("</"), "{main}: {xml}");
                if path.ends_with(".xlsx") {
                    assert!(xml.contains("<f>SUM(D2:D4)</f>"), "{xml}");
                }
            }
            assert!(
                output.status.success() && root.0.join(pdf).is_file(),
                "{output:?}"
            );
            let body = call(
                &tools,
                "read_file",
                json!({"path":pdf,"content_layers":["page_text"]}),
            )
            .await?;
            eprintln!("{pdf}: {body}");
            assert!(body.contains(check), "{body}");
            if pdf == "b.pdf" {
                assert_eq!(
                    body.split_whitespace().filter(|word| *word == "77").count(),
                    2,
                    "{body}"
                );
            }
            if Command::new("pdftoppm").arg("-v").output().is_err() {
                continue;
            }
            let (_,images)=tools.media_call("read_file",&json!({"path":pdf,"start_page":1,"end_page":1,"content_layers":["page_image"]}))?.unwrap();
            assert!(images[0].starts_with("data:image/png;base64,iVBOR"));
            if let Ok(dir) = std::env::var("LYON_TEST_OFFICE_ARTIFACTS") {
                std::fs::copy(root.0.join(pdf), PathBuf::from(dir).join(pdf))?;
            }
        }
        let range=call(&tools,"read_file",json!({"path":"b.xlsx","visible_cells":"D5:D5","sheet_index":1,"content_layers":["data","formulas"]})).await?;
        assert!(
            range.contains("D5: =SUM(D2:D4)")
                && !range.contains("A5:")
                && !range.contains("=Expenses")
        );
        Ok(())
    }
    async fn call(tools: &Tools, name: &str, args: Value) -> crate::Result<String> {
        tools.call(name, &args.to_string()).await
    }

    /// [LHE-P2-2] The cutoff follows the command's class, not one universal 30 s: a
    /// build, test suite, render, install or container build gets room to finish, a
    /// probe stays short, and the slowest segment of a pipeline decides. An explicit
    /// `timeout_secs` always wins, bounded by `MAX_SHELL_TIMEOUT`.
    #[test]
    fn lhe_p2_2_shell_timeout_follows_the_command_class_and_an_explicit_value_wins() {
        let heavy = |command: &str| assert_eq!(shell_timeout_for(command, None), HEAVY_SHELL_TIMEOUT, "{command}");
        let short = |command: &str| assert_eq!(shell_timeout_for(command, None), SHELL_TIMEOUT, "{command}");
        for command in [
            "cargo test --bin lyon-rust",
            "cargo build --release",
            "/home/u/.cargo/bin/cargo check",
            "npm install",
            "pnpm run build",
            "yarn test",
            "bun x vitest run",
            "npx playwright test",
            "pytest -x tests/",
            "python3 -m pytest",
            "go test ./...",
            "go build ./...",
            "docker build -t app .",
            "docker compose up -d",
            "ffmpeg -i in.mp4 -vf scale=1280:-1 out.mp4",
            "blender -b scene.blend -o //render_ -a",
            "magick input.png -resize 50% output.png",
            "git clone https://example.com/repo.git",
            "git fetch --all",
            "pip install -r requirements.txt",
            "uv sync",
            "make",
            "cmake --build build",
            "xcodebuild -scheme App build",
            "cd app && cargo build && ./bin",
            "ls; npm run build",
            "echo start | docker run -i alpine",
            "CARGO_TARGET_DIR=target cargo.exe build",
            "env FOO=1 pytest tests",
            "FOO=bar; npm run build",
        ] {
            heavy(command);
        }
        for command in [
            "ls -la",
            "cat README.md",
            "echo hello && cat a.txt",
            "git status",
            "git commit -m x",
            "npm ls",
            "npm view left-pad version",
            "python3 script.py",
            "cargo.exe --version",
            "ls | grep foo",
            "",
        ] {
            short(command);
        }
        assert_eq!(shell_timeout_for("cargo build", Some(5)), Duration::from_secs(5), "an explicit timeout wins over the class default");
        assert_eq!(shell_timeout_for("ls", Some(200)), Duration::from_secs(200));
        assert_eq!(shell_timeout_for("ls", Some(10_000)), Duration::from_secs(MAX_SHELL_TIMEOUT), "never above the maximum");
        assert_eq!(HEAVY_SHELL_TIMEOUT.as_secs(), 120);
        assert!(HEAVY_SHELL_TIMEOUT.as_secs() <= MAX_SHELL_TIMEOUT);
        let root = Root::new();
        let tools = root.tools(false, true);
        let shell = tools.definitions().into_iter().find(|d| d["function"]["name"] == "shell").unwrap();
        let description = shell["function"]["description"].as_str().unwrap();
        assert!(description.contains("120") && description.contains("cargo") && description.contains("ffmpeg"), "{description}");
    }

    /// [LHE-P2-2] A real heavy-class command runs past the short default without being
    /// cut, because its class gives it the longer cutoff; the same command with an
    /// explicit short timeout is cut at that timeout.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lhe_p2_2_heavy_command_survives_past_the_short_default_and_an_explicit_timeout_still_cuts() {
        let root = Root::new();
        let tools = root.tools(false, true);
        // The class is judged by the program name; a `cargo` that is only a sleep
        // keeps the heavy cutoff and finishes well after the 30 s short default
        // would have killed it. It runs only a few seconds: the point is the cutoff,
        // not the wait.
        std::fs::create_dir_all(root.0.join("bin")).unwrap();
        std::fs::write(root.0.join("bin/cargo"), "#!/bin/sh\nsleep 3\necho built\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.0.join("bin/cargo"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let fake = root.0.join("bin/cargo");
        let started = std::time::Instant::now();
        let result: Value = serde_json::from_str(
            &call(&tools, "shell", json!({"command": format!("{} build", fake.display())}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(3), "the command was not cut short");
        assert_eq!(result["status"], 0, "{result}");
        assert!(result["stdout"].as_str().unwrap().contains("built"), "{result}");
        // An explicit short timeout still cuts the same command and reports the cutoff.
        let error = call(&tools, "shell", json!({"command": format!("{} build", fake.display()), "timeout_secs": 1}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("timed out") || error.contains("timeout"), "{error}");
    }

    #[tokio::test]
    async fn lnx_p2_4_non_utf8_osstr_paths() {
        use std::os::unix::ffi::OsStrExt;
        // A name that is not UTF-8 is listed percent-encoded, and that spelling
        // opens the same file; a literal `%` in a real name is still spelled apart.
        let root = Root::new();
        let bad = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
        std::fs::write(root.0.join(bad), "hi").unwrap();
        std::fs::write(root.0.join("a%20b.txt"), "literal").unwrap();
        std::fs::create_dir(root.0.join("d%FF")).unwrap();
        let tools = root.tools(false, false);
        let listed = call(&tools, "list_dir", json!({ "path": "." })).await.unwrap();
        assert!(listed.contains("bad%FF.txt"), "{listed}");
        assert!(listed.contains("a%2520b.txt"), "{listed}");
        let read = call(&tools, "read_file", json!({ "path": "bad%FF.txt" })).await.unwrap();
        assert!(read.contains("hi"), "{read}");
        let read = call(&tools, "read_file", json!({ "path": "a%2520b.txt" })).await.unwrap();
        assert!(read.contains("literal"), "{read}");
        let mut entries = tools.root_entries().unwrap();
        entries.sort();
        assert_eq!(entries, [("a%2520b.txt".to_string(), false), ("bad%FF.txt".to_string(), false), ("d%25FF".to_string(), true)]);
        // The literal directory named `d%FF` opens as itself, never as a `d\xff` directory.
        let listed = call(&tools, "list_dir", json!({ "path": "d%25FF" })).await.unwrap();
        assert_eq!(listed, "[]", "{listed}");
        // The pure name codec is exercised on its own as well.
        assert_eq!(platform::printable_name(bad), "bad%FF.txt");
        assert_eq!(platform::printable_name(std::ffi::OsStr::new("plain.txt")), "plain.txt");
        assert_eq!(platform::printable_name(std::ffi::OsStr::new("100%")), "100%25");
        assert_eq!(platform::resolve_name(std::ffi::OsStr::new("bad%FF.txt")).as_bytes(), b"bad\xff.txt");
        assert_eq!(platform::resolve_name(std::ffi::OsStr::new("100%25")).as_bytes(), b"100%");
        assert_eq!(platform::resolve_name(std::ffi::OsStr::new("a%zz")).as_bytes(), b"a%zz");
        assert_eq!(platform::resolve_name(std::ffi::OsStr::new("a%2")).as_bytes(), b"a%2");
    }

    /// LNX-P2-4: through the real tools, a path component whose `%XX` spelling decodes
    /// to a separator, a parent, or a NUL is refused, and never reaches the directory
    /// that holds the workspace.
    #[tokio::test]
    async fn lnx_p2_4_decoded_separators_and_parents_cannot_escape() {
        let root = Root::new();
        let outside = root.0.with_file_name(format!(
            "lyon-tools-outside-{}-{}",
            std::process::id(),
            platform::serial()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        struct Guard(std::path::PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Guard(outside.clone());
        std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
        std::fs::write(root.0.join("inside.txt"), "hello").unwrap();
        let tools = root.tools(true, false);
        let secret = outside.file_name().unwrap().to_string_lossy().into_owned();

        for path in [
            "..%2fsecret.txt".to_owned(),
            format!("..%2f{secret}%2fsecret.txt"),
            "..%2Fsecret.txt".to_owned(),
            "%2e%2e%2fsecret.txt".to_owned(),
            "..%2f".to_owned(),
            "%2e%2e".to_owned(),
            "inside.txt%00.txt".to_owned(),
            "inside.txt%00".to_owned(),
        ] {
            let read = call(&tools, "read_file", json!({ "path": path })).await;
            let err = read.err().unwrap_or_else(|| panic!("read of {path:?} succeeded"));
            assert!(!err.to_string().contains("top secret"), "{path:?}: {err}");
            let written = call(&tools, "write_file", json!({ "path": path, "content": "x" })).await;
            assert!(written.is_err(), "write of {path:?} succeeded");
            assert_eq!(std::fs::read_to_string(outside.join("secret.txt")).unwrap(), "top secret");
            assert!(!outside.join("x").exists() && !outside.join("inside.txt%00.txt").exists());
        }
        // A plain read still works.
        let read = call(&tools, "read_file", json!({ "path": "inside.txt" })).await.unwrap();
        assert!(read.contains("hello"), "{read}");
    }
    fn names(tools: &Tools) -> Vec<String> {
        tools
            .definitions()
            .iter()
            .map(|definition| definition["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    }
    fn list(items: &[&str]) -> String {
        json!(items).to_string()
    }

    fn tree(root: &Root) {
        for dir in [
            "src/nested",
            "docs",
            ".git",
            "target/debug",
            "node_modules/m",
        ] {
            std::fs::create_dir_all(root.0.join(dir)).unwrap();
        }
        for (path, content) in [
            ("Cargo.toml", "[package]\n"),
            ("build.rs", "fn build() {}\n"),
            ("src/main.rs", "fn main() {}\nfn helper() {}\n"),
            ("src/lib.rs", "pub fn library() {}\n"),
            ("src/nested/util.rs", "fn util() {}\n"),
            ("src/notes.txt", "no functions here\n"),
            ("src/linked.rs", "fn linked() {}\n"),
            ("docs/readme.md", "# Readme\n"),
            (".git/config", "fn hidden()\n"),
            ("target/debug/bin", "fn built()\n"),
            ("node_modules/m/i.js", "fn js()\n"),
        ] {
            std::fs::write(root.0.join(path), content).unwrap();
        }
        std::fs::write(root.0.join("bin.dat"), b"fn\x00binary\n").unwrap();
        symlink("main.rs", root.0.join("src/link.rs")).unwrap();
        std::fs::hard_link(root.0.join("src/linked.rs"), root.0.join("hard.rs")).unwrap();
    }

    async fn find(tools: &Tools, pattern: &str) -> String {
        call(tools, "find_files", json!({"pattern": pattern}))
            .await
            .unwrap()
    }

    async fn grep(tools: &Tools, args: Value) -> String {
        call(tools, "grep_search", args).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires a launchable Chromium"]
    async fn screenshot_requires_a_successful_nonempty_visual_resource() {
        let root = Root::new();
        let tools = root.tools(true, false);
        for (asset, status, size, expected) in [
            ("theme.css?name=x.png", 200, 300, false),
            ("font.woff2", 200, 300, false),
            ("scene.glb", 200, 0, false),
            ("scene.glb", 404, 300, false),
            ("tile.png", 0, 300, false),
            ("placeholder.png", 200, 300, false),
            ("tile.png?v=1", 200, 300, true),
            ("scene.glb", 200, 300, true),
        ] {
            let entries = json!([
                {"name":"base.css", "responseStatus":200, "decodedBodySize":80},
                {"name":asset, "responseStatus":status, "decodedBodySize":size}
            ]);
            tools.browser.eval(&format!("performance.getEntriesByType = () => {entries}; true"))
                .await.unwrap();
            let result = tools.browser_call(&json!({"action":"screenshot"})).await.unwrap();
            assert!(result.contains(&format!(" production={expected} sha256=")), "{asset}: {result}");
        }
    }

    #[tokio::test]
    async fn permissions_are_independent_and_enforced() {
        let root = Root::new();
        for write in [false, true] {
            for shell in [false, true] {
                let tools = root.tools(write, shell);
                assert_eq!(tools.can_write(), write);
                assert_eq!(tools.can_shell(), shell);
                let definitions = tools.definitions();
                assert_eq!(names(&tools), {
                    let mut expected = vec![
                        "read_file",
                        "view_image",
                        "list_dir",
                        "find_files",
                        "grep_search",
                        "load_skill",
                        "code_definition",
                        "code_references",
                        "code_symbols",
                        "code_hover",
                        "code_diagnostics",
                        "repo_map",
                    ];
                    if write {
                        expected.extend([
                            "apply_patch",
                            "office_create",
                            "write_file",
                            "edit_file",
                            "ast_edit",
                        ]);
                    }
                    if shell {
                        expected.extend([
                            "shell",
                            "desktop_windows",
                            "desktop_observe",
                            "desktop_act",
                            "desktop_reflex",
                        ]);
                    }
                    expected
                });
                for definition in &definitions {
                    assert_eq!(definition["type"], "function");
                    assert_eq!(
                        definition["function"]["parameters"]["additionalProperties"],
                        false
                    );
                    for key in definition["function"]["parameters"]["required"]
                        .as_array()
                        .unwrap()
                    {
                        assert!(
                            definition["function"]["parameters"]["properties"]
                                .get(key.as_str().unwrap())
                                .is_some()
                        );
                    }
                }
                assert_eq!(
                    definition_required(&tools, "read_file"),
                    json!(["path"]).to_string()
                );
                if write {
                    assert_eq!(
                        definition_required(&tools, "edit_file"),
                        json!(["path"]).to_string()
                    );
                }
                if shell {
                    assert_eq!(
                        definition_required(&tools, "shell"),
                        json!(["command"]).to_string()
                    );
                }
                let marker = root.0.join(format!("shell-{write}-{shell}"));
                let _ = std::fs::remove_file(&marker);
                let write_result = call(
                    &tools,
                    "write_file",
                    json!({"path":"file", "content":"hello"}),
                )
                .await;
                if write {
                    write_result.unwrap();
                    assert_eq!(std::fs::read_to_string(root.0.join("file")).unwrap(), "hello");
                } else {
                    assert_eq!(write_result.unwrap_err().to_string(), "tool permission denied");
                    assert!(!root.0.join("file").exists(), "denied write must leave no file");
                }
                let edit_result = if write {
                    call(
                        &tools,
                        "edit_file",
                        json!({"path":"file", "target":"hello", "replacement":"hi"}),
                    )
                    .await
                } else {
                    std::fs::write(root.0.join("edit-denied-target"), "hello").unwrap();
                    call(
                        &tools,
                        "edit_file",
                        json!({"path":"edit-denied-target", "target":"hello", "replacement":"hi"}),
                    )
                    .await
                };
                if write {
                    edit_result.unwrap();
                    assert_eq!(std::fs::read_to_string(root.0.join("file")).unwrap(), "hi");
                } else {
                    assert_eq!(edit_result.unwrap_err().to_string(), "tool permission denied");
                    assert_eq!(
                        std::fs::read_to_string(root.0.join("edit-denied-target")).unwrap(),
                        "hello",
                        "denied edit must not change bytes"
                    );
                }
                let shell_result = call(
                    &tools,
                    "shell",
                    json!({"command": format!("printf hello; printf x > '{}'", marker.display())}),
                )
                .await;
                if shell {
                    let output = shell_result.unwrap();
                    assert!(output.contains("hello"), "{output}");
                    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "x");
                } else {
                    assert_eq!(shell_result.unwrap_err().to_string(), "tool permission denied");
                    assert!(!marker.exists(), "denied shell must not execute");
                }
                for (name, args) in [
                    ("find_files", json!({"pattern":"file"})),
                    ("grep_search", json!({"query":"hi"})),
                ] {
                    assert!(call(&tools, name, args).await.is_ok(), "{name}");
                }
            }
        }
        assert_eq!(
            call(&root.tools(true, true), "unknown", json!({}))
                .await
                .unwrap_err()
                .to_string(),
            "unknown tool"
        );
        assert!(
            call(
                &root.tools(true, true),
                "desktop_act",
                json!({"action":"open_app","target":"calc","confirmed":true})
            )
            .await
            .is_err()
        );
        assert!(
            call(
                &root.tools(true, true),
                "read_file",
                json!({"path":"file", "extra":true})
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn desktop_reflex_validates_arguments_without_desktop_action() {
        let root = Root::new();
        let denied = call(
            &root.tools(false, false),
            "desktop_reflex",
            json!({"command":"下一页"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(denied, "tool permission denied");
        let tools = root.tools(false, true);
        for (args, expected) in [
            (json!({}), "desktop_reflex: command must be a string"),
            (
                json!({"command":7}),
                "desktop_reflex: command must be a string",
            ),
            (
                json!({"command":"下一页","extra":true}),
                "desktop_reflex: unknown argument extra",
            ),
        ] {
            assert_eq!(
                call(&tools, "desktop_reflex", args)
                    .await
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
        // A model-supplied `confirmed` grants nothing and is not a validation error:
        // the page-down reflex is Safe, so it runs (or fails on the headless display)
        // without ever consulting a flag the model controls.
        let with_flag = call(
            &tools,
            "desktop_reflex",
            json!({"command":"下一页","confirmed":true}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            !with_flag.contains("unknown argument"),
            "{with_flag}"
        );
    }

    #[tokio::test]
    async fn desktop_gate_routes_sensitive_actions_to_the_host() {
        let root = Root::new();
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let rx = std::sync::Arc::new(tokio::sync::Mutex::new(rx));
        let tools = root.tools(false, true).with_approvals(tx);
        let sensitive = json!({"action":"open_app","target":"calc","confirmed":true});
        // Allow: the action runs (and on this headless host fails on the missing
        // display/tool, never on an approval error). The call is awaited in a task so the
        // host can answer while the tool is parked on the gate.
        let run = tokio::spawn({
            let tools = tools.clone();
            let sensitive = sensitive.clone();
            async move { call(&tools, "desktop_act", sensitive).await.unwrap_err().to_string() }
        });
        let approval = rx.lock().await.recv().await.unwrap();
        assert_eq!(approval.name, "desktop desktop_act");
        assert!(approval.once_only);
        assert!(approval.summary.contains("open_app"), "{}", approval.summary);
        approval.reply.send(crate::engine::Decision::Once).expect("tool still waiting");
        let out = run.await.unwrap();
        assert!(!out.contains("approval"), "{out}");
        // Deny: refused, not executed, never retried.
        let host = tokio::spawn({
            let rx = rx.clone();
            async move {
                let approval = rx.lock().await.recv().await.unwrap();
                approval.reply.send(crate::engine::Decision::Deny).expect("tool still waiting");
            }
        });
        let denied = call(&tools, "desktop_act", sensitive.clone()).await.unwrap_err().to_string();
        host.await.unwrap();
        assert!(denied.contains("denied by the host approval gate"), "{denied}");
        assert!(denied.contains("not executed"), "{denied}");
        // Cancel (prompt dropped): a refusal, never a silent approval.
        let host = tokio::spawn({
            let rx = rx.clone();
            async move {
                drop(rx.lock().await.recv().await.unwrap());
            }
        });
        let cancelled = call(&tools, "desktop_act", sensitive.clone()).await.unwrap_err().to_string();
        host.await.unwrap();
        assert!(cancelled.contains("approval prompt was cancelled"), "{cancelled}");
        // Without a gate the sensitive action is refused; the model's flag is irrelevant.
        let bare = Root::new().tools(false, true);
        let out = call(&bare, "desktop_act", sensitive).await.unwrap_err().to_string();
        assert!(out.contains("not attached here"), "{out}");
    }

    /// The allow leg proven by its side effect: a host-approved sensitive action reaches
    /// the driver, and a denied one never does. A fake `gnome-calculator` first on PATH
    /// records its argv; the approval decides which of the two identical calls ran.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn desktop_approved_action_runs_and_denied_never_reaches_the_driver() {
        if crate::run_env_fixture_in_child() { return; }
        use std::ffi::OsString;

        struct EnvGuard {
            previous: Vec<(&'static str, Option<OsString>)>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: this test runs with --test-threads=1 and restores every variable.
                unsafe {
                    for (name, value) in &self.previous {
                        match value {
                            Some(v) => std::env::set_var(name, v),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            }
        }

        let root = Root::new();
        let bin = root.0.join("bin");
        let ran = root.0.join("calculator-ran");
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("gnome-calculator");
        std::fs::write(
            &tool,
            format!("#!/bin/sh\nprintf '%s' \"$@\" > '{}'\n", ran.display()),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = EnvGuard { previous: Vec::new() };
        for name in ["PATH", "DISPLAY", "WAYLAND_DISPLAY", "LYONFALL_DESKTOP_SOCKET"] {
            env.previous.push((name, std::env::var_os(name)));
        }
        // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
        unsafe {
            std::env::set_var("PATH", &bin);
            std::env::set_var("DISPLAY", ":99");
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let tools = root.tools(false, true).with_approvals(tx);
        let open = json!({"command":"open calculator"});
        // Allowed once: the driver runs and the call succeeds with its own summary.
        let run = tokio::spawn({
            let tools = tools.clone();
            let open = open.clone();
            async move { call(&tools, "desktop_reflex", open).await.map_err(|e| e.to_string()) }
        });
        let approval = rx.recv().await.unwrap();
        assert!(approval.once_only && approval.summary.contains("open_app"), "{}", approval.summary);
        approval.reply.send(crate::engine::Decision::Once).expect("tool still waiting");
        let out = run.await.unwrap().expect("an approved action succeeds");
        assert!(out.contains("calculator"), "{out}");
        // The driver is launched asynchronously: poll for its marker instead of racing it.
        let mut marker = None;
        for _ in 0..20 {
            if let Ok(text) = std::fs::read_to_string(&ran) {
                marker = Some(text);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(marker.as_deref(), Some(""), "the driver was launched with no arguments");
        // The same call again prompts again: a grant is once-only, so deny it and the
        // driver is not launched a second time.
        std::fs::remove_file(&ran).unwrap();
        let run = tokio::spawn({
            let tools = tools.clone();
            let open = open.clone();
            async move { call(&tools, "desktop_reflex", open).await.map_err(|e| e.to_string()) }
        });
        let approval = rx.recv().await.expect("a second identical call prompts again");
        approval.reply.send(crate::engine::Decision::Deny).expect("tool still waiting");
        let refused = run.await.unwrap().expect_err("a denied action fails");
        assert!(refused.contains("denied by the host approval gate") && refused.contains("not executed"), "{refused}");
        assert!(!ran.exists(), "a denied action reached the driver");
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn desktop_tools_do_not_block_the_async_runtime() {
        if crate::run_env_fixture_in_child() { return; }
        use std::ffi::OsString;
        use std::time::{Duration, Instant};

        struct EnvGuard {
            previous: Vec<(&'static str, Option<OsString>)>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: this test runs with --test-threads=1 and restores every variable.
                unsafe {
                    for (name, value) in &self.previous {
                        match value {
                            Some(v) => std::env::set_var(name, v),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            }
        }

        let root = Root::new();
        let bin = root.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let wmctrl = bin.join("wmctrl");
        std::fs::write(
            &wmctrl,
            "#!/bin/sh\n/bin/sleep 0.5\nprintf '0x1 1 fakeapp Fake Window\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&wmctrl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = EnvGuard { previous: Vec::new() };
        for name in ["PATH", "DISPLAY", "WAYLAND_DISPLAY", "LYONFALL_DESKTOP_SOCKET"] {
            env.previous.push((name, std::env::var_os(name)));
        }
        // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
        unsafe {
            std::env::set_var("PATH", &bin);
            std::env::set_var("DISPLAY", ":99");
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
        }
        let tools = root.tools(false, true);
        for (name, args) in [
            ("desktop_windows", json!({})),
            ("desktop_observe", json!({"include_image": false})),
        ] {
            let started = Instant::now();
            let tick = tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                Instant::now()
            });
            let out = call(&tools, name, args).await.unwrap();
            let finished = started.elapsed();
            let tick_at = tick.await.unwrap();
            let tick_delay = tick_at.duration_since(started);
            assert!(out.contains("fakeapp"), "{name}: {out}");
            assert!(
                finished >= Duration::from_millis(400),
                "{name}: fake wmctrl did not run for its full duration: {finished:?}"
            );
            assert!(
                tick_delay < Duration::from_millis(200),
                "{name}: async runtime was blocked for {tick_delay:?} while the desktop tool ran for {finished:?}"
            );
        }
        drop(env);
    }

    #[test]
    fn cancelled_pending_desktop_job_skips_side_effect() {
        let root = Root::new();
        let marker = root.0.join("pending-job-ran");
        let cancel = crate::desktop::DesktopCancel::new();
        cancel.cancel();
        let result = run_desktop_job(cancel, |_| {
            std::fs::write(&marker, b"ran")?;
            Ok(())
        });
        assert!(result.is_err());
        assert!(
            !marker.exists(),
            "queued desktop job executed its side effect after cancellation"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn cancelled_desktop_act_kills_fake_driver_before_side_effect() {
        if crate::run_env_fixture_in_child() { return; }
        use std::ffi::OsString;
        use std::time::Duration;

        struct EnvGuard {
            previous: Vec<(&'static str, Option<OsString>)>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: this test runs with --test-threads=1 and restores every variable.
                unsafe {
                    for (name, value) in &self.previous {
                        match value {
                            Some(v) => std::env::set_var(name, v),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            }
        }

        let root = Root::new();
        let bin = root.0.join("bin");
        let started = root.0.join("act-started");
        let done = root.0.join("act-done");
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("xdotool");
        std::fs::write(
            &tool,
            format!(
                "#!/bin/sh\nprintf started > '{}'\n/bin/sleep 0.8\nprintf done > '{}'\n",
                started.display(),
                done.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = EnvGuard { previous: Vec::new() };
        for name in ["PATH", "DISPLAY", "WAYLAND_DISPLAY", "LYONFALL_DESKTOP_SOCKET"] {
            env.previous.push((name, std::env::var_os(name)));
        }
        // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
        unsafe {
            std::env::set_var("PATH", &bin);
            std::env::set_var("DISPLAY", ":99");
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
        }
        let tools = root.tools(false, true);
        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            call(&tools, "desktop_act", json!({"action":"page_down"})),
        )
        .await;
        assert!(
            outcome.is_err(),
            "desktop_act must stop when its caller future is dropped"
        );
        assert!(started.exists(), "fake xdotool should have started");
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            !done.exists(),
            "cancelled desktop action executed its side effect"
        );
        drop(env);
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn cancelled_desktop_observe_kills_fake_screenshot_driver() {
        if crate::run_env_fixture_in_child() { return; }
        use std::ffi::OsString;
        use std::time::Duration;

        struct EnvGuard {
            previous: Vec<(&'static str, Option<OsString>)>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: this test runs with --test-threads=1 and restores every variable.
                unsafe {
                    for (name, value) in &self.previous {
                        match value {
                            Some(v) => std::env::set_var(name, v),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            }
        }

        let root = Root::new();
        let bin = root.0.join("bin");
        let tmp = root.0.join("tmp");
        let started = root.0.join("shot-started");
        let done = root.0.join("shot-done");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&tmp).unwrap();
        let tool = bin.join("grim");
        std::fs::write(
            &tool,
            format!(
                "#!/bin/sh\nprintf started > '{}'\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\n/bin/sleep 0.8\nprintf done > '{}'\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'fake-png' > \"$out\"\n",
                started.display(),
                done.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = EnvGuard { previous: Vec::new() };
        for name in [
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
        ] {
            env.previous.push((name, std::env::var_os(name)));
        }
        // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
        unsafe {
            std::env::set_var("TMPDIR", &tmp);
            std::env::set_var("PATH", &bin);
            std::env::set_var("DISPLAY", ":99");
            std::env::set_var("WAYLAND_DISPLAY", "wayland-test");
            std::env::set_var("XDG_SESSION_TYPE", "wayland");
            std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
        }
        let tools = root.tools(false, true);
        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            call(
                &tools,
                "desktop_observe",
                json!({"include_image": true}),
            ),
        )
        .await;
        assert!(
            outcome.is_err(),
            "desktop_observe must stop when its caller future is dropped"
        );
        assert!(started.exists(), "fake grim should have started");
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            !done.exists(),
            "cancelled desktop_observe ran its capture side effect"
        );
        assert_eq!(
            std::fs::read_dir(&tmp).unwrap().count(),
            0,
            "cancelled capture must clean up its private temp dir"
        );
        drop(env);
    }

    #[test]
    fn queued_tokio_blocking_job_skips_side_effect_after_cancel() {
        let root = Root::new();
        let marker = root.0.join("queued-tokio-ran");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let gate = std::sync::Arc::new((
            std::sync::Mutex::new(false),
            std::sync::Condvar::new(),
        ));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        rt.block_on(async {
            let gate_clone = gate.clone();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = entered_tx.send(());
                let (lock, cv) = &*gate_clone;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
            });
            entered_rx.recv().unwrap();
            let marker_clone = marker.clone();
            let job = tokio::spawn(run_desktop_blocking(move |_cancel| {
                std::fs::write(&marker_clone, b"ran")?;
                Ok(())
            }));
            tokio::task::yield_now().await;
            job.abort();
            let _ = job.await;
            {
                let (lock, cv) = &*gate;
                let mut released = lock.lock().unwrap();
                *released = true;
                cv.notify_all();
            }
            let _ = blocker.await;
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let _ = done_tx.send(());
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), done_rx)
                .await
                .expect("queued job should run after the blocker releases")
                .unwrap();
        });
        assert!(
            !marker.exists(),
            "queued Tokio blocking job executed its side effect after cancellation"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn dropping_slow_save_note_future_returns_without_blocking_on_drop() {
        if crate::run_env_fixture_in_child() { return; }
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStrExt;
        use std::time::{Duration, Instant};

        struct EnvGuard {
            previous: Vec<(&'static str, Option<OsString>)>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: this test runs with --test-threads=1 and restores every variable.
                unsafe {
                    for (name, value) in &self.previous {
                        match value {
                            Some(v) => std::env::set_var(name, v),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            }
        }

        let root = Root::new();
        let data = root.0.join("data");
        let note_dir = data.join("lyon");
        std::fs::create_dir_all(&note_dir).unwrap();
        let notes = note_dir.join("notes.md");
        let c_notes = std::ffi::CString::new(notes.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_notes.as_ptr(), 0o600) }, 0);
        let watchdog_notes = c_notes.clone();
        let watchdog = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1000));
            let fd = unsafe { libc::open(watchdog_notes.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
            if fd >= 0 {
                std::thread::sleep(Duration::from_millis(150));
                unsafe { libc::close(fd) };
            }
        });
        let mut env = EnvGuard { previous: Vec::new() };
        for name in ["XDG_DATA_HOME", "LYONFALL_DESKTOP_SOCKET"] {
            env.previous.push((name, std::env::var_os(name)));
        }
        // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
        unsafe {
            std::env::set_var("XDG_DATA_HOME", &data);
            std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
        }
        let tools = root.tools(false, true);
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            call(
                &tools,
                "desktop_act",
                json!({"action":"save_note","target":"slow-note"}),
            ),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(outcome.is_err(), "slow save_note should be cancelled by the timeout");
        assert!(
            elapsed < Duration::from_millis(700),
            "dropping the slow save_note future blocked on cancellation: {elapsed:?}"
        );
        let fd = unsafe { libc::open(c_notes.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        assert!(fd >= 0, "open FIFO reader");
        tokio::time::sleep(Duration::from_millis(150)).await;
        unsafe { libc::close(fd) };
        drop(env);
        let _ = watchdog.join();
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn cancelled_desktop_windows_kills_fake_wmctrl_output() {
        if crate::run_env_fixture_in_child() { return; }
        use std::ffi::OsString;
        use std::time::Duration;

        struct EnvGuard {
            previous: Vec<(&'static str, Option<OsString>)>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: this test runs with --test-threads=1 and restores every variable.
                unsafe {
                    for (name, value) in &self.previous {
                        match value {
                            Some(v) => std::env::set_var(name, v),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            }
        }

        let root = Root::new();
        let bin = root.0.join("bin");
        let started = root.0.join("windows-started");
        let done = root.0.join("windows-done");
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("wmctrl");
        std::fs::write(
            &tool,
            format!(
                "#!/bin/sh\nprintf started > '{}'\n/bin/sleep 0.8\nprintf done > '{}'\nprintf '0x1 1 fakeapp Fake Window\\n'\n",
                started.display(),
                done.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = EnvGuard { previous: Vec::new() };
        for name in ["PATH", "DISPLAY", "WAYLAND_DISPLAY", "LYONFALL_DESKTOP_SOCKET"] {
            env.previous.push((name, std::env::var_os(name)));
        }
        // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
        unsafe {
            std::env::set_var("PATH", &bin);
            std::env::set_var("DISPLAY", ":99");
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
        }
        let tools = root.tools(false, true);
        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            call(&tools, "desktop_windows", json!({})),
        )
        .await;
        assert!(
            outcome.is_err(),
            "desktop_windows must stop when its caller future is dropped"
        );
        assert!(started.exists(), "fake wmctrl should have started");
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            !done.exists(),
            "cancelled window-list helper completed its fake command"
        );
        drop(env);
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn async_desktop_reflex_inspect_screen_stays_local_without_bridge() {
        if crate::run_env_fixture_in_child() { return; }
        use std::ffi::OsString;
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct EnvGuard {
            previous: Vec<(&'static str, Option<OsString>)>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: this test runs with --test-threads=1 and restores every variable.
                unsafe {
                    for (name, value) in &self.previous {
                        match value {
                            Some(v) => std::env::set_var(name, v),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            }
        }

        let root = Root::new();
        let bin = root.0.join("bin");
        let marker = root.0.join("async-reflex-local-ran");
        std::fs::create_dir_all(&bin).unwrap();
        let wmctrl = bin.join("wmctrl");
        std::fs::write(
            &wmctrl,
            format!(
                "#!/bin/sh\nprintf x > '{}'\nprintf '0x1 1 localapp host LocalWindow\\n'\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wmctrl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock = std::path::PathBuf::from("/tmp")
            .join(format!("lyon047-async-reflex-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let accepted = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let accepted = accepted.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            accepted.store(true, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(800));
                            drop(stream);
                            break;
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        let mut env = EnvGuard { previous: Vec::new() };
        for name in [
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
        ] {
            env.previous.push((name, std::env::var_os(name)));
        }
        // SAFETY: this test runs with --test-threads=1 and EnvGuard restores every variable.
        unsafe {
            std::env::set_var("PATH", &bin);
            std::env::set_var("DISPLAY", ":99");
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("XDG_SESSION_TYPE");
            std::env::set_var("LYONFALL_DESKTOP_SOCKET", &sock);
        }
        let tools = root.tools(false, true);
        let out = call(&tools, "desktop_reflex", json!({"command":"看看屏幕"}))
            .await
            .unwrap();
        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
        assert!(
            !accepted.load(Ordering::SeqCst),
            "async desktop_reflex submitted an InspectScreen request to the bridge"
        );
        assert!(marker.exists(), "async reflex did not use the local window helper");
        assert!(out.contains("LocalWindow"), "{out}");
        let _ = std::fs::remove_file(&sock);
        drop(env);
    }

    fn definition_required(tools: &Tools, name: &str) -> String {
        tools
            .definitions()
            .iter()
            .find(|definition| definition["function"]["name"] == name)
            .unwrap()["function"]["parameters"]["required"]
            .to_string()
    }

    #[tokio::test]
    async fn files_stay_within_root_and_reject_links() {
        let root = Root::new();
        let outside = Root::new();
        std::fs::write(outside.0.join("secret"), "untouched").unwrap();
        symlink(&outside.0, root.0.join("escape")).unwrap();
        symlink(outside.0.join("secret"), root.0.join("link")).unwrap();
        std::fs::hard_link(outside.0.join("secret"), root.0.join("hardlink")).unwrap();
        let tools = root.tools(true, false);
        for path in [
            "../secret",
            "/etc/passwd",
            "escape/secret",
            "link",
            "hardlink",
        ] {
            assert!(
                call(&tools, "read_file", json!({"path":path}))
                    .await
                    .is_err(),
                "{path}"
            );
            assert!(
                call(
                    &tools,
                    "write_file",
                    json!({"path":path,"content":"changed"})
                )
                .await
                .is_err(),
                "{path}"
            );
            assert!(
                call(
                    &tools,
                    "edit_file",
                    json!({"path":path,"target":"untouched","replacement":"changed"})
                )
                .await
                .is_err(),
                "{path}"
            );
        }
        assert!(
            call(
                &tools,
                "write_file",
                json!({"path":"hardlink","content":"changed"})
            )
            .await
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(outside.0.join("secret")).unwrap(),
            "untouched"
        );
        assert!(
            call(&tools, "list_dir", json!({"path":"escape"}))
                .await
                .is_err()
        );
        assert!(
            call(
                &tools,
                "grep_search",
                json!({"query":"untouched", "path":"escape"})
            )
            .await
            .is_err()
        );
        assert_eq!(
            call(&tools, "grep_search", json!({"query":"untouched"}))
                .await
                .unwrap(),
            "No matches."
        );
        assert_eq!(find(&tools, "secret").await, list(&[]));
        assert!(
            call(
                &tools,
                "write_file",
                json!({"path":".","content":"changed"})
            )
            .await
            .is_err()
        );
        call(
            &tools,
            "write_file",
            json!({"path":"sub/file","content":"hello λ"}),
        )
        .await
        .unwrap();
        assert_eq!(
            call(&tools, "read_file", json!({"path":"sub/file"}))
                .await
                .unwrap(),
            "1: hello λ\n"
        );
        assert_eq!(
            call(&tools, "list_dir", json!({"path":"sub"}))
                .await
                .unwrap(),
            "[\"file\"]"
        );
        assert_eq!(find(&tools, "file").await, list(&["sub/file"]));
        assert_eq!(find(&tools, "b/fi").await, list(&["sub/file"]));
        assert_eq!(
            grep(&tools, json!({"query":"hello λ"})).await,
            "sub/file:1: hello λ\n"
        );
        call(
            &tools,
            "write_file",
            json!({"path":"sub/file","content":"replacement"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.0.join("sub/file")).unwrap(),
            "replacement"
        );
    }

    #[tokio::test]
    async fn output_and_write_sizes_are_bounded() {
        let root = Root::new();
        let tools = root.tools(true, true);
        std::fs::write(root.0.join("large"), vec![b'a'; FILE_LIMIT + 1]).unwrap();
        assert!(
            call(&tools, "read_file", json!({"path":"large"}))
                .await
                .is_err()
        );
        assert!(
            call(
                &tools,
                "write_file",
                json!({"path":"new","content":"a".repeat(WRITE_LIMIT+1)})
            )
            .await
            .is_err()
        );
        assert!(!root.0.join("new").exists());
        assert!(
            call(&tools, "shell", json!({"command":"yes x","timeout_secs":1}))
                .await
                .is_err()
        );
        std::fs::create_dir(root.0.join("crowded")).unwrap();
        let stem = "n".repeat(250);
        for index in 0..=OUTPUT_LIMIT / 256 {
            std::fs::write(root.0.join("crowded").join(format!("{stem}{index:04}")), "").unwrap();
        }
        let error = call(&tools, "list_dir", json!({"path":"crowded"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("limit"), "{error}");
        std::fs::write(root.0.join("lines"), "\n".repeat(FILE_LIMIT)).unwrap();
        // Every line carries a `N: ` prefix, so FILE_LIMIT empty lines number well past
        // the output limit; a read of all of them is refused like any oversized file
        // while a bounded range still comes back, and the read without a range answers
        // with the outline a long file gets by default.
        let outline = call(&tools, "read_file", json!({"path":"lines"}))
            .await
            .unwrap();
        assert!(
            outline.contains("lines (over 400): showing lines 1-60"),
            "{outline}"
        );
        assert!(outline.ends_with("60: \n"), "{outline}");
        assert!(outline.len() < 4096, "{} bytes", outline.len());
        for args in [
            json!({"path":"lines", "full":true}),
            json!({"path":"lines", "start_line":1}),
        ] {
            let error = call(&tools, "read_file", args.clone())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("limit"), "{args}: {error}");
        }
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"lines", "start_line":1, "end_line":2})
            )
            .await
            .unwrap(),
            "1: \n2: \n"
        );
    }

    #[tokio::test]
    async fn edit_file_failure_quotes_the_closest_passages() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("main.rs");
        let original = "fn main() {\n    let rows = load();\n    rows.iter().for_each(|row| {\n        println!(\"{row}\");\n    }) }),\n    finish(rows);\n}\n";
        std::fs::write(&path, original).unwrap();
        // One `)` short of the file's `}) }),`, and wrongly indented.
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"main.rs","target":"        }) }));\n    finish(rows);","replacement":"x"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("found 0 times"), "{error}");
        assert!(error.contains("closest passages"), "{error}");
        assert!(error.contains("candidate 1: lines 5-6"), "{error}");
        assert!(error.contains("2:     let rows = load();"), "{error}");
        assert!(error.contains("5:     }) }),"), "{error}");
        assert!(
            error.contains("brackets: line 5 has `)` 2 vs 3 (file vs target)"),
            "{error}"
        );
        assert!(error.len() <= 2048, "{} bytes: {error}", error.len());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // A target that is not in the file at all gets no invented candidate.
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"main.rs","target":"entirely unrelated words here","replacement":"x"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("found 0 times"), "{error}");
        assert!(error.contains("no similar passage"), "{error}");
        // A whitespace-only target that is not in the file fails just as plainly.
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"main.rs","target":"\t","replacement":"x"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("found 0 times") && error.contains("no similar passage"),
            "{error}"
        );
        // Two occurrences: their lines are named, and a line range picks one of them.
        let path = root.0.join("pair.rs");
        std::fs::write(&path, "a {\n    go(1);\n}\nb {\n    go(2);\n}\n").unwrap();
        let error = call(&tools, "edit_file", json!({"path":"pair.rs","target":"}\n","replacement":"x"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("found at least 2 times"), "{error}");
        assert!(error.contains("occurrences start at lines 3, 6"), "{error}");
        assert!(error.contains("start_line/end_line"), "{error}");
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"pair.rs","start_line":6,"end_line":6,"replacement":"} // b\n"})
            )
            .await
            .unwrap(),
            "File edited. Line 6 replaced."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "a {\n    go(1);\n}\nb {\n    go(2);\n} // b\n"
        );
    }

    #[tokio::test]
    async fn fs_p2_g4_c01_1_edit_crlf_and_ambiguity() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("crlf.rs");
        let read = || std::fs::read(&path).unwrap();
        std::fs::write(&path, b"fn a() {\r\n    b();\r\n}\r\n").unwrap();
        // Exact match: a multi-line replacement keeps CRLF, never a bare LF.
        call(
            &tools,
            "edit_file",
            json!({"path":"crlf.rs","target":"    b();","replacement":"    b();\n    c();"}),
        )
        .await
        .unwrap();
        assert_eq!(read(), b"fn a() {\r\n    b();\r\n    c();\r\n}\r\n");
        // A target spanning a line ending is found through its own CRLF spelling...
        call(
            &tools,
            "edit_file",
            json!({"path":"crlf.rs","target":"    c();\r\n}","replacement":"    c();\r\n    d();\r\n}"}),
        )
        .await
        .unwrap();
        assert_eq!(read(), b"fn a() {\r\n    b();\r\n    c();\r\n    d();\r\n}\r\n");
        // ...and through the LF spelling the model usually sends (tolerant path).
        call(
            &tools,
            "edit_file",
            json!({"path":"crlf.rs","target":"    b();\n    c();","replacement":"    b();\n    cc();"}),
        )
        .await
        .unwrap();
        assert_eq!(read(), b"fn a() {\r\n    b();\r\n    cc();\r\n    d();\r\n}\r\n");
        assert!(!read().windows(2).any(|w| w == b"\n\r"), "mixed endings");

        // Ambiguity through whitespace variants reports the real count and lines, never 0:
        // no literal match exists, and the tolerant spelling occurs twice.
        std::fs::write(&path, b"a {\n  x(  1  );\n}\nb {\n   x(\t1\t);\n}\n").unwrap();
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"crlf.rs","target":"x( 1 );\n}","replacement":"y"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("found at least 2 times"), "{error}");
        assert!(error.contains("lines 2, 5"), "{error}");
        assert!(error.contains("start_line/end_line"), "{error}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"a {\n  x(  1  );\n}\nb {\n   x(\t1\t);\n}\n",
            "nothing changed"
        );
        // Genuinely absent stays 0.
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"crlf.rs","target":"zzz();","replacement":"y"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("found 0 times"), "{error}");
    }

    #[tokio::test]
    async fn edit_file_matches_whitespace_tolerantly_when_unique() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("lib.rs");
        let read = || std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            "mod a;\n\nimpl Tool {\n    fn run(&self) {\n        self.step(1,  2);\n    }\n}\n",
        )
        .unwrap();
        // Indented two spaces instead of four and spaced differently inside: nothing
        // else differs, so the edit goes through and says how it was matched.
        let out = call(
            &tools,
            "edit_file",
            json!({"path":"lib.rs","target":"  fn run(&self) {\n    self.step(1, 2);\n  }","replacement":"  fn run(&self) {\n    self.step(3, 4);\n  }"}),
        )
        .await
        .unwrap();
        assert!(out.contains("File edited."), "{out}");
        assert!(out.contains("edit 1 已按空白容错匹配"), "{out}");
        // A replacement written in the target's indentation is shifted to the file's.
        assert_eq!(
            read(),
            "mod a;\n\nimpl Tool {\n    fn run(&self) {\n      self.step(3, 4);\n    }\n}\n"
        );
        // One already written in the file's indentation is taken as is.
        let out = call(
            &tools,
            "edit_file",
            json!({"path":"lib.rs","target":"  fn run(&self) {\n    self.step(3, 4);\n  }","replacement":"    fn run(&self) {\n        self.step(5, 6);\n    }"}),
        )
        .await
        .unwrap();
        assert!(out.contains("已按空白容错匹配"), "{out}");
        assert_eq!(
            read(),
            "mod a;\n\nimpl Tool {\n    fn run(&self) {\n        self.step(5, 6);\n    }\n}\n"
        );
        // CRLF against LF, and a blank line the target left out, are whitespace too.
        std::fs::write(&path, "fn a() {\r\n\r\n    b();\r\n}\r\n").unwrap();
        let out = call(
            &tools,
            "edit_file",
            json!({"path":"lib.rs","target":"fn a() {\n    b();\n}\n","replacement":"fn a() {\n    c();\n}\n"}),
        )
        .await
        .unwrap();
        assert!(out.contains("已按空白容错匹配"), "{out}");
        assert_eq!(read(), "fn a() {\r\n    c();\r\n}\r\n");
        // Two places that differ from the target only in whitespace: still ambiguous.
        std::fs::write(&path, "a {\n\tx();\n}\nb {\nx();\n}\n").unwrap();
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"lib.rs","target":"  x();\n}","replacement":"y"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("found at least 2 times") && error.contains("after whitespace normalization"),
            "{error}"
        );
        assert!(error.contains("occurrences start at lines 2, 5"), "{error}");
        assert_eq!(read(), "a {\n\tx();\n}\nb {\nx();\n}\n");
    }

    #[tokio::test]
    async fn edit_file_replaces_a_line_range() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("range.txt");
        let read = || std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, "one\ntwo\nthree\nfour\nfive\n").unwrap();
        // Without a target the range alone says what to replace; the missing final
        // newline is added so the following line stays on its own.
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"range.txt","start_line":2,"end_line":3,"replacement":"TWO\nTHREE"})
            )
            .await
            .unwrap(),
            "File edited. Lines 2-3 replaced."
        );
        assert_eq!(read(), "one\nTWO\nTHREE\nfour\nfive\n");
        // end_line defaults to start_line.
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"range.txt","start_line":5,"replacement":"FIVE!"})
            )
            .await
            .unwrap(),
            "File edited. Line 5 replaced."
        );
        assert_eq!(read(), "one\nTWO\nTHREE\nfour\nFIVE!\n");
        // A target verifies the range before anything changes.
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"range.txt","start_line":1,"end_line":2,"target":"one\nTWO\n","replacement":"1\n2\n"})
            )
            .await
            .unwrap(),
            "File edited. Lines 1-2 replaced."
        );
        assert_eq!(read(), "1\n2\nTHREE\nfour\nFIVE!\n");
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"range.txt","start_line":3,"end_line":3,"target":"two","replacement":"x"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("edit_file: lines 3-3 do not match target"), "{error}");
        // An empty replacement deletes the lines.
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"range.txt","start_line":4,"end_line":5,"replacement":""})
            )
            .await
            .unwrap(),
            "File edited. Lines 4-5 replaced."
        );
        assert_eq!(read(), "1\n2\nTHREE\n");
        for args in [
            json!({"path":"range.txt","start_line":3,"end_line":2,"replacement":"x"}),
            json!({"path":"range.txt","start_line":3,"end_line":4,"replacement":"x"}),
            json!({"path":"range.txt","start_line":0,"replacement":"x"}),
            json!({"path":"range.txt","end_line":1,"replacement":"x"}),
            json!({"path":"range.txt","start_line":1}),
            json!({"path":"range.txt","start_line":1,"replacement":"x","edits":[{"target":"1","replacement":"y"}]}),
            json!({"path":"range.txt","start_line":1,"replacement":1}),
            json!({"path":"range.txt","start_line":"1","replacement":"x"}),
            json!({"path":"range.txt","start_line":1,"end_line":2.5,"replacement":"x"}),
        ] {
            let error = call(&tools, "edit_file", args.clone())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("edit_file"), "{args}: {error}");
        }
        assert_eq!(read(), "1\n2\nTHREE\n");
        // A last line without a newline keeps it that way; CRLF files keep their endings.
        std::fs::write(&path, "a\nb").unwrap();
        call(
            &tools,
            "edit_file",
            json!({"path":"range.txt","start_line":2,"replacement":"B"}),
        )
        .await
        .unwrap();
        assert_eq!(read(), "a\nB");
        std::fs::write(&path, "a\r\nb\r\n").unwrap();
        call(
            &tools,
            "edit_file",
            json!({"path":"range.txt","start_line":1,"end_line":2,"replacement":"x\ny\n"}),
        )
        .await
        .unwrap();
        assert_eq!(read(), "x\r\ny\r\n");
        // The schema advertises the range as plain optional properties.
        let definition = tools
            .definitions()
            .into_iter()
            .find(|d| d["function"]["name"] == "edit_file")
            .unwrap();
        assert_eq!(definition["function"]["parameters"]["type"], "object");
        assert_eq!(
            definition["function"]["parameters"]["properties"]["start_line"],
            json!({"type":"integer","minimum":1})
        );
        assert_eq!(
            definition["function"]["parameters"]["properties"]["end_line"],
            json!({"type":"integer","minimum":1})
        );
        assert!(!definition.to_string().contains("oneOf"));
        assert!(!definition.to_string().contains("anyOf"));
    }

    #[test]
    fn contract51_bounded_text_and_binary_spill() {
        let root = Root::new();
        let path = root.0.join("large.txt");
        for first in [0, 255, b'x'] {
            let mut data = vec![b'x'; super::SPILL_LIMIT + 8192];
            data[0] = first;
            std::fs::write(&path, &data).unwrap();
            let open = || std::fs::File::open(&path).unwrap();
            assert!(super::read_whole(open()).is_err());
            let spilled = super::numbered_lines(open(), 1, u64::MAX, true);
            assert_eq!(spilled.is_ok(), first == b'x');
            assert_eq!(std::fs::read(&path).unwrap(), data);
        }
        std::fs::write(&path, "中文🧰".repeat(500000)).unwrap();
        let s = super::numbered_lines(std::fs::File::open(&path).unwrap(), 1, u64::MAX, true).unwrap();
        assert!(!s.contains('�'));
    }

    #[tokio::test]
    async fn read_file_outlines_long_files_by_default() {
        let root = Root::new();
        let tools = root.tools(false, false);
        let path = root.0.join("long.rs");
        let mut text = String::new();
        for number in 1..=450 {
            text.push_str(&match number {
                1 => "// crate".to_owned(),
                10 => "pub struct Config {".to_owned(),
                11 => "}".to_owned(),
                30 => "impl Config {".to_owned(),
                35 => "    fn new() -> Self {".to_owned(),
                100 => "def helper():".to_owned(),
                200 => "export function run() {".to_owned(),
                300 => "## Usage".to_owned(),
                301 => "#hashtag and #include <x.h> are not headings".to_owned(),
                _ => format!("    filler {number};"),
            });
            if number < 450 {
                text.push('\n');
            }
        }
        std::fs::write(&path, &text).unwrap();
        let outline = call(&tools, "read_file", json!({"path":"long.rs"}))
            .await
            .unwrap();
        assert!(
            outline.starts_with(
                "File has 450 lines (over 400): showing lines 1-60 and 6 declaration/heading lines. Read the part you need with start_line/end_line, or pass full=true for the whole file.\n"
            ),
            "{outline}"
        );
        assert!(outline.contains("\n1: // crate\n"), "{outline}");
        assert!(outline.contains("\n60:     filler 60;\n"), "{outline}");
        assert!(!outline.contains("61: "), "{outline}");
        assert!(!outline.contains("filler 61;"), "{outline}");
        assert!(
            outline.contains(
                "--- declaration and heading lines ---\n10: pub struct Config {\n30: impl Config {\n35:     fn new() -> Self {\n100: def helper():\n200: export function run() {\n300: ## Usage\n"
            ),
            "{outline}"
        );
        assert!(!outline.contains("301:"), "{outline}");
        // A range, or full=true, still reads the text itself.
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"long.rs","start_line":61,"end_line":62})
            )
            .await
            .unwrap(),
            "61:     filler 61;\n62:     filler 62;\n"
        );
        let full = call(&tools, "read_file", json!({"path":"long.rs","full":true}))
            .await
            .unwrap();
        assert!(full.starts_with("1: // crate\n"), "{full}");
        assert!(full.ends_with("450:     filler 450;\n"), "{full}");
        assert!(!full.contains("declaration"), "{full}");
        let tail = call(&tools, "read_file", json!({"path":"long.rs","start_line":449}))
            .await
            .unwrap();
        assert!(
            tail.starts_with("449:     filler 449;\n450:     filler 450;\n"),
            "{tail}"
        );
        // 400 lines is still read whole; 401 is outlined.
        std::fs::write(&path, "x\n".repeat(400)).unwrap();
        let whole = call(&tools, "read_file", json!({"path":"long.rs"}))
            .await
            .unwrap();
        assert!(whole.contains("\n400: x\n"), "{whole}");
        assert!(!whole.contains("File has"), "{whole}");
        std::fs::write(&path, "x\n".repeat(401)).unwrap();
        let brief = call(&tools, "read_file", json!({"path":"long.rs"}))
            .await
            .unwrap();
        assert!(brief.contains("File has 401 lines"), "{brief}");
        assert!(!brief.contains("401: "), "{brief}");
        // An outline stays small even for a file too big to read whole.
        std::fs::write(&path, format!("{}\n", "y".repeat(600)).repeat(450)).unwrap();
        let big = call(&tools, "read_file", json!({"path":"long.rs"}))
            .await
            .unwrap();
        assert!(big.contains("File has 450 lines"), "{big}");
        assert!(big.contains("1: yyyyyyyyyy"), "{big}");
        assert!(big.len() < 20_000, "{} bytes", big.len());
        let error = call(&tools, "read_file", json!({"path":"long.rs","full":true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("limit"), "{error}");
        // `full` is a flag; the schema keeps a plain object shape.
        for args in [
            json!({"path":"long.rs","full":"yes"}),
            json!({"path":"long.rs","full":1}),
            json!({"path":"long.rs","full":null}),
        ] {
            let error = call(&tools, "read_file", args.clone())
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("read_file: full must be a boolean"),
                "{args}: {error}"
            );
        }
        let definition = tools
            .definitions()
            .into_iter()
            .find(|d| d["function"]["name"] == "read_file")
            .unwrap();
        assert_eq!(definition["function"]["parameters"]["type"], "object");
        assert_eq!(
            definition["function"]["parameters"]["properties"]["full"],
            json!({"type":"boolean"})
        );
        assert_eq!(
            definition["function"]["parameters"]["required"],
            json!(["path"])
        );
        assert!(!definition.to_string().contains("oneOf"));
        assert!(!definition.to_string().contains("anyOf"));
    }

    #[tokio::test]
    async fn read_file_ranges_are_numbered() {
        let root = Root::new();
        let tools = root.tools(false, false);
        // `1: ` + the long line + `\n` + `2: tail\n` numbers to exactly FILE_LIMIT bytes.
        std::fs::write(
            root.0.join("long"),
            format!("{}\ntail", "a".repeat(FILE_LIMIT - 12)),
        )
        .unwrap();
        assert_eq!(
            call(&tools, "read_file", json!({"path":"long"}))
                .await
                .unwrap()
                .len(),
            FILE_LIMIT
        );
        assert_eq!(
            call(&tools, "read_file", json!({"path":"long","start_line":2}))
                .await
                .unwrap(),
            "2: tail\n"
        );
        // One more byte than the limit is refused whole, yet its tail stays readable.
        std::fs::write(
            root.0.join("over"),
            format!("{}\ntail", "a".repeat(FILE_LIMIT - 11)),
        )
        .unwrap();
        assert!(
            call(&tools, "read_file", json!({"path":"over"}))
                .await
                .is_err()
        );
        assert_eq!(
            call(&tools, "read_file", json!({"path":"over","start_line":2}))
                .await
                .unwrap(),
            "2: tail\n"
        );
        std::fs::write(root.0.join("lines.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        std::fs::write(root.0.join("bare.txt"), "a\nb").unwrap();
        std::fs::write(root.0.join("empty.txt"), "").unwrap();
        // A whole-file read is numbered just like a range.
        assert_eq!(
            call(&tools, "read_file", json!({"path":"lines.txt"}))
                .await
                .unwrap(),
            "1: one\n2: two\n3: three\n4: four\n"
        );
        assert_eq!(
            call(&tools, "read_file", json!({"path":"bare.txt"}))
                .await
                .unwrap(),
            "1: a\n2: b\n"
        );
        assert_eq!(
            call(&tools, "read_file", json!({"path":"empty.txt"}))
                .await
                .unwrap(),
            ""
        );
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"lines.txt", "start_line":2})
            )
            .await
            .unwrap(),
            "2: two\n3: three\n4: four\n"
        );
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"lines.txt", "end_line":2})
            )
            .await
            .unwrap(),
            "1: one\n2: two\n"
        );
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"lines.txt", "start_line":2, "end_line":3})
            )
            .await
            .unwrap(),
            "2: two\n3: three\n"
        );
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"lines.txt", "start_line":2, "end_line":2})
            )
            .await
            .unwrap(),
            "2: two\n"
        );
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"lines.txt", "start_line":9})
            )
            .await
            .unwrap(),
            ""
        );
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"bare.txt", "end_line":9})
            )
            .await
            .unwrap(),
            "1: a\n2: b\n"
        );
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"empty.txt", "start_line":1})
            )
            .await
            .unwrap(),
            ""
        );
        for args in [
            json!({"path":"lines.txt", "start_line":0}),
            json!({"path":"lines.txt", "end_line":-1}),
            json!({"path":"lines.txt", "end_line":1.5}),
            json!({"path":"lines.txt", "start_line":"1"}),
            json!({"path":"lines.txt", "start_line":null}),
            json!({"path":"lines.txt", "start_line":3, "end_line":2}),
        ] {
            let error = call(&tools, "read_file", args.clone()).await.unwrap_err();
            assert!(error.to_string().contains("read_file"), "{args}: {error}");
        }
        let error = call(
            &tools,
            "read_file",
            json!({"path":"missing.txt", "start_line":1}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("exist"), "{error}");
    }

    #[tokio::test]
    async fn write_file_gives_non_ascii_ps1_scripts_a_utf8_bom_for_powershell_5_1() {
        let root = Root::new();
        let tools = root.tools(true, false);
        call(&tools, "write_file", json!({"path":"Install.PS1","content":"Write-Host '安装完成'\n"})).await.unwrap();
        assert_eq!(
            std::fs::read(root.0.join("Install.PS1")).unwrap(),
            b"\xEF\xBB\xBFWrite-Host '\xE5\xAE\x89\xE8\xA3\x85\xE5\xAE\x8C\xE6\x88\x90'\n"
        );
        // Plain ASCII, other extensions and a script that already carries one are left alone.
        for (path, content) in [("ascii.ps1", "Write-Host 'ok'\n"), ("notes.txt", "安装完成\n"), ("bom.ps1", "\u{feff}Write-Host '完成'\n")] {
            call(&tools, "write_file", json!({"path":path,"content":content})).await.unwrap();
            assert_eq!(std::fs::read_to_string(root.0.join(path)).unwrap(), content, "{path}");
        }
    }

    #[tokio::test]
    async fn write_file_creates_missing_directories_without_following_links() {
        let root = Root::new();
        let outside = Root::new();
        symlink(&outside.0, root.0.join("escape")).unwrap();
        symlink(root.0.join("real"), root.0.join("alias")).unwrap();
        let tools = root.tools(true, false);
        call(
            &tools,
            "write_file",
            json!({"path":"a/b/c.txt","content":"deep"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.0.join("a/b/c.txt")).unwrap(),
            "deep"
        );
        let mode = std::fs::metadata(root.0.join("a/b"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode & 0o700, 0o700, "{mode:o}");
        assert_eq!(
            call(&tools, "list_dir", json!({"path":"a"})).await.unwrap(),
            "[\"b\"]"
        );
        call(
            &tools,
            "write_file",
            json!({"path":"a/b/./d.txt","content":"dot"}),
        )
        .await
        .unwrap();
        assert!(root.0.join("a/b/d.txt").is_file());
        for path in ["escape/new/x.txt", "alias/x.txt", "a/b/c.txt/x.txt"] {
            assert!(
                call(&tools, "write_file", json!({"path":path,"content":"x"}))
                    .await
                    .is_err(),
                "{path}"
            );
        }
        assert_eq!(std::fs::read_dir(&outside.0).unwrap().count(), 0);
        assert!(
            std::fs::symlink_metadata(root.0.join("alias"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!root.0.join("real").exists());
        assert!(
            call(
                &tools,
                "write_file",
                json!({"path":"skipped/dir/file","content":"a".repeat(WRITE_LIMIT + 1)})
            )
            .await
            .is_err()
        );
        assert!(!root.0.join("skipped").exists());
        std::fs::set_permissions(root.0.join("a/b/c.txt"), PermissionsExt::from_mode(0o600))
            .unwrap();
        call(
            &tools,
            "write_file",
            json!({"path":"a/b/c.txt","content":"again"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::metadata(root.0.join("a/b/c.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(root.0.join("a/b/d.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writes_also_work_on_a_multi_thread_runtime() {
        let root = Root::new();
        let tools = root.tools(true, false);
        call(
            &tools,
            "write_file",
            json!({"path":"deep/dir/file","content":"one two"}),
        )
        .await
        .unwrap();
        call(
            &tools,
            "edit_file",
            json!({"path":"deep/dir/file","target":"two","replacement":"three"}),
        )
        .await
        .unwrap();
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path":"deep/dir/file","start_line":1})
            )
            .await
            .unwrap(),
            "1: one three\n"
        );
        assert_eq!(find(&tools, "deep/**").await, list(&["deep/dir/file"]));
    }

    #[tokio::test]
    async fn concurrent_edits_preserve_both_replacements() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("shared");
        std::fs::write(&path, format!("left{}right", " ".repeat(500_000))).unwrap();
        let edit = |target: &str| {
            call(
                &tools,
                "edit_file",
                json!({"path":"shared","target":target,"replacement":target.to_uppercase()}),
            )
        };
        tokio::try_join!(edit("left"), edit("right")).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("LEFT{}RIGHT", " ".repeat(500_000))
        );
    }

    #[tokio::test]
    async fn fs_p1_048_edit_file_matches_first_line_and_preserves_bom() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("bom.txt");
        std::fs::write(&path, "\u{feff}first line\nsecond line\n").unwrap();
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"bom.txt","target":"first line","replacement":"changed line"}),
            )
            .await
            .unwrap(),
            "File edited."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}changed line\nsecond line\n"
        );
        // A target and replacement copied from read_file carry the BOM too; it stays one BOM.
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"bom.txt","target":"\u{feff}changed line","replacement":"\u{feff}copied line"}),
            )
            .await
            .unwrap(),
            "File edited."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}copied line\nsecond line\n"
        );
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"bom.txt","start_line":1,"end_line":1,"target":"copied line","replacement":"range line"}),
            )
            .await
            .unwrap(),
            "File edited. Line 1 replaced."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}range line\nsecond line\n"
        );
    }

    #[tokio::test]
    async fn fs_p1_048_return_literal_bom_line_two_edit() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("literal.txt");
        std::fs::write(&path, "\u{feff}header\n\u{feff}needle\nneedle\n").unwrap();
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"literal.txt","target":"\u{feff}needle","replacement":"\u{feff}found"}),
            )
            .await
            .unwrap(),
            "File edited."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}header\n\u{feff}found\nneedle\n"
        );
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"literal.txt","start_line":2,"end_line":2,"target":"\u{feff}found","replacement":"\u{feff}line two"}),
            )
            .await
            .unwrap(),
            "File edited. Line 2 replaced."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}header\n\u{feff}line two\nneedle\n"
        );
        let insert = root.0.join("insert.txt");
        std::fs::write(&insert, "\u{feff}header\nsecond\nthird\n").unwrap();
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"insert.txt","target":"second","replacement":"\u{feff}second"}),
            )
            .await
            .unwrap(),
            "File edited."
        );
        assert_eq!(
            std::fs::read_to_string(&insert).unwrap(),
            "\u{feff}header\n\u{feff}second\nthird\n"
        );
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"insert.txt","start_line":3,"end_line":3,"target":"third","replacement":"\u{feff}third"}),
            )
            .await
            .unwrap(),
            "File edited. Line 3 replaced."
        );
        assert_eq!(
            std::fs::read_to_string(&insert).unwrap(),
            "\u{feff}header\n\u{feff}second\n\u{feff}third\n"
        );
    }

    #[tokio::test]
    async fn fs_p1_048_return_edit_ambiguity() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("ambiguous.txt");
        let original = "\u{feff}needle\n\u{feff}needle\n";
        std::fs::write(&path, original).unwrap();
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"ambiguous.txt","target":"\u{feff}needle","replacement":"changed"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("start_line/end_line"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Explicit range picks the literal second line.
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"ambiguous.txt","start_line":2,"end_line":2,"target":"\u{feff}needle","replacement":"\u{feff}second"}),
            )
            .await
            .unwrap(),
            "File edited. Line 2 replaced."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}needle\n\u{feff}second\n"
        );
        // Explicit range picks the first line's copied marker too.
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path":"ambiguous.txt","start_line":1,"end_line":1,"target":"\u{feff}needle","replacement":"\u{feff}first"}),
            )
            .await
            .unwrap(),
            "File edited. Line 1 replaced."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}first\n\u{feff}needle\n"
        );
    }

    #[tokio::test]
    async fn fs_p1_048_return_edit_ambiguity_line3() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("ambiguous-line3.txt");
        let original = "\u{feff}needle\nneedle\n\u{feff}needle\n";
        std::fs::write(&path, original).unwrap();
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"ambiguous-line3.txt","target":"\u{feff}needle","replacement":"changed"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("start_line/end_line"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn fs_p1_048_return_tolerant_first_line_bom() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("tolerant-bom.txt");
        std::fs::write(&path, "\u{feff}a  b\na  b\n").unwrap();
        let out = call(
            &tools,
            "edit_file",
            json!({"path":"tolerant-bom.txt","target":"\u{feff}a b","replacement":"\u{feff}a b!"}),
        )
        .await
        .unwrap();
        assert!(out.contains("已按空白容错匹配"), "{out}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}a b!\na  b\n"
        );
    }

    #[tokio::test]
    async fn fs_p1_048_return_edit_multiple_tolerant_literal_bom() {
        let root = Root::new();
        let tools = root.tools(true, false);
        let path = root.0.join("multiple-tolerant.txt");
        let original = "\u{feff}a  b\n\u{feff}a   b\n\u{feff}a    b\n";
        std::fs::write(&path, original).unwrap();
        let error = call(
            &tools,
            "edit_file",
            json!({"path":"multiple-tolerant.txt","target":"\u{feff}a b","replacement":"\u{feff}a b!"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("start_line/end_line"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Without literal U+FEFF alternatives, the copied BOM still matches line 1.
        std::fs::write(&path, "\u{feff}a  b\nother\n").unwrap();
        let out = call(
            &tools,
            "edit_file",
            json!({"path":"multiple-tolerant.txt","target":"\u{feff}a b","replacement":"\u{feff}a b!"}),
        )
        .await
        .unwrap();
        assert!(out.contains("已按空白容错匹配"), "{out}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}a b!\nother\n"
        );
    }

    #[tokio::test]
    async fn edit_file_is_exact_and_all_or_nothing() {
        let root = Root::new();
        let path = root.0.join("code.rs");
        std::fs::write(&path, "alpha beta alpha\n").unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o640)).unwrap();
        let tools = root.tools(true, false);
        let edit = |args: Value| call(&tools, "edit_file", args);
        assert_eq!(
            edit(json!({"path":"code.rs","target":"beta","replacement":"gamma"}))
                .await
                .unwrap(),
            "File edited."
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha gamma alpha\n"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let error = edit(json!({"path":"code.rs","target":"alpha","replacement":"x"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("2 times"), "{error}");
        let error = edit(json!({"path":"code.rs","target":"Alpha","replacement":"x"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("0 times"), "{error}");
        assert_eq!(
            edit(json!({"path":"code.rs","edits":[{"target":"alpha gamma","replacement":"first"},{"target":"alpha","replacement":"second"}]}))
                .await
                .unwrap(),
            "File edited."
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first second\n");
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(edit(json!({"path":"code.rs","edits":[{"target":"first","replacement":"aaa"},{"target":"aa","replacement":"b"}]})).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let error = edit(json!({"path":"code.rs","edits":[{"target":"first","replacement":"1"},{"target":"missing","replacement":"2"}]}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("edit 2"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(
            edit(json!({"path":"code.rs","target":" ","replacement":""}))
                .await
                .unwrap(),
            "File edited."
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "firstsecond\n");
        for args in [
            json!({"path":"code.rs"}),
            json!({"path":"code.rs","target":"a"}),
            json!({"path":"code.rs","target":"a","replacement":"b","edits":[{"target":"c","replacement":"d"}]}),
            json!({"path":"code.rs","target":"","replacement":"b"}),
            json!({"path":"code.rs","edits":[]}),
            json!({"path":"code.rs","edits":[{"target":"first"}]}),
            json!({"path":"code.rs","edits":[{"target":"","replacement":"b"}]}),
            json!({"path":"code.rs","edits":"x"}),
            json!({"path":"code.rs","target":"first","replacement":1}),
        ] {
            let error = edit(args.clone()).await.unwrap_err();
            assert!(error.to_string().contains("edit_file"), "{args}: {error}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "firstsecond\n");
        assert!(
            edit(json!({"path":"nope/x.rs","target":"a","replacement":"b"}))
                .await
                .is_err()
        );
        assert!(!root.0.join("nope").exists());
        let outside = Root::new();
        std::fs::write(outside.0.join("secret"), "keep me\n").unwrap();
        symlink(outside.0.join("secret"), root.0.join("link.rs")).unwrap();
        std::fs::hard_link(outside.0.join("secret"), root.0.join("hard.rs")).unwrap();
        for path in ["link.rs", "hard.rs"] {
            assert!(
                edit(json!({"path":path,"target":"keep","replacement":"lost"}))
                    .await
                    .is_err(),
                "{path}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(outside.0.join("secret")).unwrap(),
            "keep me\n"
        );
        let error = call(
            &root.tools(false, false),
            "edit_file",
            json!({"path":"code.rs","target":"first","replacement":"never"}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("permission"), "{error}");
        let full = format!("{}MARKER", "x".repeat(WRITE_LIMIT - 100));
        std::fs::write(&path, &full).unwrap();
        let error = edit(json!({"path":"code.rs","target":"MARKER","replacement":"y".repeat(200)}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("limit"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
        std::fs::write(&path, "b".repeat(WRITE_LIMIT + 1)).unwrap();
        let error = edit(json!({"path":"code.rs","target":"c","replacement":"d"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("limit"), "{error}");
        let mut left: Vec<_> = std::fs::read_dir(&root.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["code.rs", "hard.rs", "link.rs"],
            "temporary files left behind"
        );
    }

    #[tokio::test]
    async fn find_files_matches_sorted_and_skips_unsafe_trees() {
        let root = Root::new();
        tree(&root);
        let tools = root.tools(false, false);
        let sources = list(&[
            "build.rs",
            "src/lib.rs",
            "src/main.rs",
            "src/nested/util.rs",
        ]);
        let under_src = list(&[
            "src/lib.rs",
            "src/main.rs",
            "src/nested/util.rs",
            "src/notes.txt",
        ]);
        assert_eq!(find(&tools, "*.rs").await, sources);
        assert_eq!(find(&tools, "**/*.rs").await, sources);
        assert_eq!(find(&tools, "?ain.rs").await, list(&["src/main.rs"]));
        assert_eq!(
            find(&tools, "src/*.rs").await,
            list(&["src/lib.rs", "src/main.rs"])
        );
        assert_eq!(
            find(&tools, "src/**/*.rs").await,
            list(&["src/lib.rs", "src/main.rs", "src/nested/util.rs"])
        );
        assert_eq!(find(&tools, "src/**").await, under_src);
        assert_eq!(
            find(&tools, "**").await,
            list(&[
                "Cargo.toml",
                "bin.dat",
                "build.rs",
                "docs/readme.md",
                "src/lib.rs",
                "src/main.rs",
                "src/nested/util.rs",
                "src/notes.txt"
            ])
        );
        assert_eq!(find(&tools, "**/*.md").await, list(&["docs/readme.md"]));
        assert_eq!(find(&tools, "*.toml").await, list(&["Cargo.toml"]));
        assert_eq!(find(&tools, "main").await, list(&["src/main.rs"]));
        assert_eq!(find(&tools, "readme").await, list(&["docs/readme.md"]));
        assert_eq!(find(&tools, "src/").await, under_src);
        assert_eq!(
            find(&tools, "nested/util").await,
            list(&["src/nested/util.rs"])
        );
        assert_eq!(find(&tools, "bin").await, list(&["bin.dat"]));
        for hidden in [
            "config",
            "hidden",
            "built",
            "debug",
            "node_modules",
            "link",
            "linked",
            "hard",
            "no-such-file",
        ] {
            assert_eq!(find(&tools, hidden).await, list(&[]), "{hidden}");
        }
        for args in [
            json!({"pattern":""}),
            json!({"pattern":"x","path":"src"}),
            json!({"query":"x"}),
            json!({"pattern":1}),
        ] {
            let error = call(&tools, "find_files", args.clone()).await.unwrap_err();
            assert!(error.to_string().contains("find_files"), "{args}: {error}");
        }
    }

    #[tokio::test]
    async fn symbol_search_keeps_definitions_ahead_of_many_callers() {
        let root = Root::new();
        std::fs::write(root.0.join("a.py"), "scan_all()\nscan()\n".repeat(60)).unwrap();
        std::fs::write(root.0.join("z.rs"), "pub(crate) async fn scan() {}\n").unwrap();
        let tools = root.tools(false, false);
        let hits = grep(&tools, json!({"query":"scan","symbol":true})).await;
        assert!(hits.starts_with("Likely declarations:\nz.rs:1: pub(crate) async fn scan()"));
        assert!(hits.contains("References:\n") && hits.contains("20 more matches"));
        assert!(!hits.contains("scan_all"));
        assert!(call(&tools, "grep_search", json!({"query":"s.*","symbol":true})).await.is_err());
    }

    #[tokio::test]
    async fn grep_search_reports_lines_and_skips_unsafe_files() {
        let root = Root::new();
        for dir in SKIPPED_NAMES {
            std::fs::create_dir_all(root.0.join("nested").join(dir)).unwrap();
            let path = format!("nested/{dir}/skip.txt");
            std::fs::write(root.0.join(&path), "excluded").unwrap();
            // The search's own policy names the tree it never enters instead of
            // answering "No matches." for a search that did not happen.
            assert_eq!(
                grep(
                    &root.tools(false, false),
                    json!({"query":"excluded","path":path})
                )
                .await,
                format!("Not searching \"{path}\": the search never enters {dir}.")
            );
        }
        tree(&root);
        std::fs::write(root.0.join("big.log"), vec![b'z'; WRITE_LIMIT + 1]).unwrap();
        std::fs::write(root.0.join("edge.txt"), "fn first\nfn second\r\nlast fn").unwrap();
        let tools = root.tools(false, false);
        let hits = concat!(
            "build.rs:1: fn build() {}\n",
            "edge.txt:1: fn first\n",
            "edge.txt:2: fn second\n",
            "src/lib.rs:1: pub fn library() {}\n",
            "src/main.rs:1: fn main() {}\n",
            "src/main.rs:2: fn helper() {}\n",
            "src/nested/util.rs:1: fn util() {}\n",
        );
        let note = format!(
            "[skipped 1 files larger than {} MiB]\n",
            WRITE_LIMIT / (1024 * 1024)
        );
        assert_eq!(
            grep(&tools, json!({"query":"fn "})).await,
            format!("{hits}{note}")
        );
        let bare = hits.replacen(
            "edge.txt:2: fn second\n",
            "edge.txt:2: fn second\nedge.txt:3: last fn\n",
            1,
        );
        assert_eq!(
            grep(&tools, json!({"query":"fn"})).await,
            format!("{bare}{note}")
        );
        assert_eq!(
            grep(&tools, json!({"query":"fn ","path":"src"})).await,
            "src/lib.rs:1: pub fn library() {}\nsrc/main.rs:1: fn main() {}\nsrc/main.rs:2: fn helper() {}\nsrc/nested/util.rs:1: fn util() {}\n"
        );
        assert_eq!(
            grep(&tools, json!({"query":"fn ","path":"./src/nested"})).await,
            "src/nested/util.rs:1: fn util() {}\n"
        );
        assert_eq!(
            grep(&tools, json!({"query":"fn ","path":"src/main.rs"})).await,
            "src/main.rs:1: fn main() {}\nsrc/main.rs:2: fn helper() {}\n"
        );
        assert_eq!(grep(&tools, json!({"query":"LIBRARY"})).await, note.clone());
        assert_eq!(
            grep(&tools, json!({"query":"LIBRARY","path":"src"})).await,
            "No matches."
        );
        assert_eq!(
            grep(&tools, json!({"query":"LiBrArY","case_insensitive":true})).await,
            format!("src/lib.rs:1: pub fn library() {{}}\n{note}")
        );
        assert_eq!(
            grep(
                &tools,
                json!({"query":"fn ","case_insensitive":true,"path":"src/main.rs"})
            )
            .await,
            "src/main.rs:1: fn main() {}\nsrc/main.rs:2: fn helper() {}\n"
        );
        for hidden in ["hidden", "built", "js(", "linked", "binary", "zzzz"] {
            assert_eq!(
                grep(&tools, json!({"query": hidden})).await,
                note,
                "{hidden}"
            );
        }
        for args in [
            json!({"query":""}),
            json!({"query":"fn","case_insensitive":"true"}),
            json!({"query":"fn","path":1}),
            json!({"query":"fn","pattern":"x"}),
            json!({"fn":"fn"}),
        ] {
            let error = call(&tools, "grep_search", args.clone()).await.unwrap_err();
            assert!(error.to_string().contains("grep_search"), "{args}: {error}");
        }
    }

    #[tokio::test]
    async fn grep_search_truncates_floods_instead_of_failing() {
        let root = Root::new();
        std::fs::create_dir_all(root.0.join("d")).unwrap();
        // 100 files x 10 matches = 1000 matches; one line is longer than the line cap.
        for file in 0..100 {
            let text: String = (0..10)
                .map(|line| {
                    if (file, line) == (0, 0) {
                        format!("needle {}\n", "y".repeat(1000))
                    } else {
                        format!("needle hit {line}\n")
                    }
                })
                .collect();
            std::fs::write(root.0.join("d").join(format!("f{file:03}.txt")), text).unwrap();
        }
        // 200 matches whose full lines alone would overflow OUTPUT_LIMIT.
        std::fs::write(
            root.0.join("wide.txt"),
            format!("wide {}\n", "z".repeat(500)).repeat(200),
        )
        .unwrap();
        let tools = root.tools(false, false);
        let hits = grep(&tools, json!({"query":"needle"})).await;
        let kept: Vec<&str> = hits.lines().filter(|line| line.starts_with("d/f")).collect();
        assert_eq!(kept.len(), GREP_MAX_LINES, "{hits}");
        let files: std::collections::BTreeSet<&str> =
            kept.iter().map(|line| line.split(':').next().unwrap()).collect();
        assert!(files.len() <= GREP_MAX_FILES, "{hits}");
        assert!(
            hits.contains(&format!(
                "showing {GREP_MAX_LINES} of 1000 matches; {} omitted",
                1000 - GREP_MAX_LINES
            )),
            "{hits}"
        );
        assert_eq!(hits.lines().filter(|line| line.starts_with("  d/")).count(), GREP_FILE_SUMMARY);
        assert!(hits.contains("Narrow the search"), "{hits}");
        assert!(hits.len() <= OUTPUT_LIMIT);
        let single = grep(&tools, json!({"query":"needle","path":"d/f000.txt"})).await;
        assert_eq!(single.lines().count(), 10, "{single}");
        let long = single.lines().next().unwrap();
        assert!(
            long.ends_with('…') && long.chars().count() == "d/f000.txt:1: ".len() + GREP_LINE_CHARS + 1,
            "{long}"
        );
        let wide = grep(&tools, json!({"query":"wide","path":"wide.txt"})).await;
        assert!(wide.contains("of 200 matches;") && wide.contains("omitted"), "{wide}");
        assert!(wide.lines().filter(|line| line.starts_with("wide.txt:")).count() < 200);
        assert!(wide.len() <= OUTPUT_LIMIT);
        let fitted = fit_output("a\n".repeat(OUTPUT_LIMIT));
        assert!(fitted.len() <= OUTPUT_LIMIT && fitted.ends_with("size limit]\n"));
    }

    #[tokio::test]
    async fn grep_search_matches_regex_and_falls_back_to_literal() {
        let root = Root::new();
        std::fs::write(
            root.0.join("words.txt"),
            "foo one\nbar two\nbaz three\nfoobar\n",
        )
        .unwrap();
        std::fs::write(
            root.0.join("code.rs"),
            "fn alpha() {}\nfn beta() {}\nfn alpha_beta() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.0.join("meta.txt"),
            "axb\na.b\nready(\nacb\n",
        )
        .unwrap();
        let tools = root.tools(false, false);
        // A query that compiles is a regular expression: alternation and the dot.
        assert_eq!(
            grep(&tools, json!({"query":"foo|bar"})).await,
            "words.txt:1: foo one\nwords.txt:2: bar two\nwords.txt:4: foobar\n"
        );
        assert_eq!(
            grep(&tools, json!({"query":"^fn (alpha|beta)\\(\\)", "path":"code.rs"})).await,
            "code.rs:1: fn alpha() {}\ncode.rs:2: fn beta() {}\n"
        );
        assert_eq!(
            grep(&tools, json!({"query":"a.b","path":"meta.txt"})).await,
            "meta.txt:1: axb\nmeta.txt:2: a.b\nmeta.txt:4: acb\n"
        );
        assert_eq!(
            grep(&tools, json!({"query":"FOO|BAR","case_insensitive":true})).await,
            "words.txt:1: foo one\nwords.txt:2: bar two\nwords.txt:4: foobar\n"
        );
        // `regex: false` searches for the very same text literally.
        assert_eq!(
            grep(&tools, json!({"query":"foo|bar","regex":false})).await,
            "No matches."
        );
        assert_eq!(
            grep(&tools, json!({"query":"a.b","path":"meta.txt","regex":false})).await,
            "meta.txt:2: a.b\n"
        );
        // A query that does not compile is searched for literally instead of failing,
        // whether regex was left on by default or set explicitly.
        for args in [
            json!({"query":"ready("}),
            json!({"query":"ready(","regex":true}),
            json!({"query":"ready(","regex":false}),
        ] {
            assert_eq!(
                grep(&tools, args.clone()).await,
                "meta.txt:3: ready(\n",
                "{args}"
            );
        }
        assert_eq!(
            grep(&tools, json!({"query":"[a-"})).await,
            "No matches."
        );
        for args in [
            json!({"query":"fn","regex":"true"}),
            json!({"query":"fn","regexp":true}),
        ] {
            let error = call(&tools, "grep_search", args.clone())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("grep_search"), "{args}: {error}");
        }
    }

    #[tokio::test]
    async fn searches_are_bounded_in_output_and_depth() {
        let root = Root::new();
        let tools = root.tools(false, false);
        for index in 0..1500 {
            std::fs::write(root.0.join(format!("f{index:04}{}", "x".repeat(48))), "").unwrap();
        }
        let partial = find(&tools, "f").await;
        assert!(partial.len() <= crate::engine::TOOL_BYTES);
        let (list, notes) = partial.split_once('\n').unwrap();
        let paths: Vec<String> = serde_json::from_str(list).unwrap();
        assert!((1..1500).contains(&paths.len()));
        assert!(notes.contains("listing exceeds output limit") && !notes.contains("search stopped"));
        assert_eq!(
            find(&tools, "f0001").await,
            json!([format!("f0001{}", "x".repeat(48))]).to_string()
        );
        let mut many = String::new();
        for _ in 0..2000 {
            many.push_str(&format!("{} needle\n", "y".repeat(40)));
        }
        std::fs::write(root.0.join("many.txt"), many).unwrap();
        // Too many matches are truncated and summarised, never an error.
        let hits = grep(&tools, json!({"query":"needle"})).await;
        assert!(hits.len() <= OUTPUT_LIMIT, "{}", hits.len());
        assert!(
            hits.contains(&format!(
                "showing {GREP_MAX_LINES} of 2000 matches; {} omitted",
                2000 - GREP_MAX_LINES
            )),
            "{hits}"
        );
        let mut deep = root.0.clone();
        for _ in 0..DEPTH_LIMIT + 2 {
            deep.push("d");
            std::fs::create_dir(&deep).unwrap();
        }
        std::fs::write(deep.join("deep.txt"), "bottom").unwrap();
        for (name, args) in [
            ("find_files", json!({"pattern":"deep"})),
            ("grep_search", json!({"query":"bottom"})),
        ] {
            let error = call(&tools, name, args).await.unwrap_err();
            assert!(error.to_string().contains("depth"), "{name}: {error}");
        }
    }

    #[tokio::test]
    async fn searches_report_a_stopped_walk_instead_of_failing() {
        let root = Root::new();
        // Just over the entry bound; a handful of names carry the find pattern, and
        // every file carries the grep query, so both tools hit wherever the directory
        // order put the files.
        for index in 0..SCAN_LIMIT + 20 {
            let hit = index % 10_000 == 0;
            let name = format!("{}{index:05}{}", if hit { "hit" } else { "f" }, ".txt");
            std::fs::write(root.0.join(name), "needle\n").unwrap();
        }
        let tools = root.tools(false, false);
        // The walk stops at the bound, delivers what it saw and records why.
        let (mut visited, mut budget) = (0usize, Budget::default());
        walk(
            &open_absolute_dir(&root.0).unwrap(),
            "",
            0,
            &mut budget,
            &mut |_, _, _| {
                visited += 1;
                Ok(())
            },
        )
        .unwrap();
        assert!(budget.stopped, "the bound must stop the walk");
        assert_eq!(budget.entries, SCAN_LIMIT + 1);
        assert_eq!(visited, SCAN_LIMIT);
        assert_eq!(
            budget.notes("x"),
            format!("[search stopped at the {SCAN_LIMIT}-entry limit; this result is partial, x]\n")
        );
        // Neither tool fails with the bare limit any more; each answers with what was
        // found and says the answer is partial.
        let found = call(&tools, "find_files", json!({"pattern":"hit"})).await.unwrap();
        let broad = call(&tools, "find_files", json!({"pattern":"*"})).await.unwrap();
        assert!(broad.len() <= crate::engine::TOOL_BYTES && broad.contains("listing exceeds output limit") && broad.contains("search stopped"));
        let kept: Vec<String> = serde_json::from_str(broad.lines().next().unwrap()).unwrap();
        assert!(!kept.is_empty());
        let (list, note) = found.split_once("\n[").expect("list then note");
        let files: Vec<String> = serde_json::from_str(list).unwrap();
        assert!((1..=6).contains(&files.len()), "{found}");
        assert!(files.iter().all(|file| file.starts_with("hit")), "{found}");
        assert!(
            note.starts_with(&format!(
                "search stopped at the {SCAN_LIMIT}-entry limit; this result is partial, use list_dir"
            )),
            "{found}"
        );
        let hits = grep(&tools, json!({"query":"needle"})).await;
        assert!(
            hits.contains(&format!("showing {GREP_MAX_FILES} of ")) && hits.contains(" omitted]"),
            "{hits}"
        );
        assert!(
            hits.ends_with(&format!(
                "[search stopped at the {SCAN_LIMIT}-entry limit; this result is partial, pass \"path\" to search one directory]\n"
            )),
            "{hits}"
        );
        assert!(hits.len() <= OUTPUT_LIMIT);
    }

    #[tokio::test]
    async fn searches_report_what_the_system_keeps_from_them() {
        if rustix::process::geteuid().is_root() {
            // Root reads everything; there is no refusal to report.
            return;
        }
        let root = Root::new();
        let (locked, hidden) = (root.0.join("d/locked"), root.0.join("d/hidden.txt"));
        std::fs::create_dir_all(&locked).unwrap();
        for (path, text) in [
            (locked.join("secret.txt"), "needle secret\n"),
            (hidden.clone(), "needle hidden\n"),
            (root.0.join("d/open.txt"), "needle open\n"),
        ] {
            std::fs::write(path, text).unwrap();
        }
        std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&hidden, PermissionsExt::from_mode(0o000)).unwrap();
        let tools = root.tools(false, false);
        let note = "[skipped 2 entries the system would not let the search read (for example d/";
        // Neither tool fails, nothing unread is revealed, and the result says what was
        // missed: the system's refusal, unlike the search's own skips, is reported.
        let found = find(&tools, "**").await;
        assert!(
            found.starts_with(&format!("[\"d/open.txt\"]\n{note}")),
            "{found}"
        );
        assert!(
            found.contains("d/hidden.txt") && found.contains("d/locked"),
            "{found}"
        );
        assert!(found.ends_with("; results under them are missing]\n"), "{found}");
        let hits = grep(&tools, json!({"query":"needle"})).await;
        assert!(hits.starts_with("d/open.txt:1: needle open\n"), "{hits}");
        assert!(hits.contains(note) && !hits.contains("secret"), "{hits}");
        assert!(
            hits.lines().all(|line| !line.starts_with("d/hidden.txt:")),
            "{hits}"
        );
        // With nothing found, the note alone is the answer: "No matches." is kept for
        // a walk that saw the whole tree.
        let miss = grep(&tools, json!({"query":"nothing"})).await;
        assert!(miss.starts_with(note) && !miss.contains("No matches"), "{miss}");
        let none = find(&tools, "nothing").await;
        assert!(none.starts_with(&format!("[]\n{note}")), "{none}");
        // Naming the locked directory is an error, as it always was.
        assert!(
            call(&tools, "grep_search", json!({"query":"needle","path":"d/locked"}))
                .await
                .is_err()
        );
        std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&hidden, PermissionsExt::from_mode(0o644)).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sandbox_shell_grants_only_pinned_roots() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .canonicalize()
            .unwrap();
        if base.starts_with("/tmp") {
            eprintln!("workspace-write allows /tmp; run from a checkout outside /tmp");
            return;
        }
        let path = base.join(format!(
            ".lyon-sandbox-{}-{}",
            std::process::id(),
            platform::serial()
        ));
        std::fs::create_dir(&path).unwrap();
        let fixture = Root(path);
        let workspace = fixture.0.join("workspace");
        let extra = fixture.0.join("extra");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&extra).unwrap();
        let tools = Tools::new(&workspace, false, true)
            .unwrap()
            .with_dir(&extra)
            .unwrap();
        async fn succeeds(tools: &Tools, command: &str) -> bool {
            let result = call(tools, "shell", json!({"command":command}))
                .await
                .unwrap();
            serde_json::from_str::<Value>(&result).unwrap()["status"] == 0
        }
        let off = tools.clone().with_sandbox(SandboxPolicy::Off);
        assert!(succeeds(&off, "echo control > ../outside").await);
        if SandboxPolicy::WorkspaceWrite.backend() == "unavailable" {
            assert!(tools.shell_command("echo fallback > ../outside").is_err());
            return;
        }
        assert!(succeeds(&tools, "echo ok > local && echo ok > ../extra/file").await);
        assert!(!succeeds(&tools, "echo denied > ../outside").await);
        assert_eq!(
            std::fs::read_to_string(fixture.0.join("outside")).unwrap(),
            "control\n"
        );
        assert!(!succeeds(&tools, "touch ../forbidden").await);
        assert!(!fixture.0.join("forbidden").exists());
        assert!(succeeds(&tools, "echo ok > /dev/zero").await);
        let ro = tools.clone().with_sandbox(SandboxPolicy::ReadOnly);
        assert!(succeeds(&ro, "cat ../outside local ../extra/file > /dev/null").await);
        assert!(!succeeds(&ro, "echo denied > local").await);
        assert_eq!(
            std::fs::read_to_string(workspace.join("local")).unwrap(),
            "ok\n"
        );
        assert!(!succeeds(&ro, "touch blocked").await);
        assert!(!workspace.join("blocked").exists());
        assert!(!succeeds(&ro, "rm ../extra/file").await);
        std::fs::rename(&extra, fixture.0.join("old-extra")).unwrap();
        symlink(&fixture.0, &extra).unwrap();
        assert!(tools.shell_command("true").is_err());
        std::fs::remove_file(&extra).unwrap();
        std::fs::rename(fixture.0.join("old-extra"), &extra).unwrap();
        std::fs::rename(&workspace, fixture.0.join("old-workspace")).unwrap();
        symlink(&fixture.0, &workspace).unwrap();
        assert!(tools.shell_command("true").is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn workspace_write_uses_private_tmp_and_leaves_no_residue() {
        let root = Root::new();
        let tools = root.tools(true, true).with_sandbox(SandboxPolicy::WorkspaceWrite);
        if SandboxPolicy::WorkspaceWrite.backend() == "unavailable" {
            return;
        }
        let sentinel = std::env::temp_dir().join(format!("lyon-host-sentinel-{}", std::process::id()));
        std::fs::write(&sentinel, "host").unwrap();
        let value: Value = serde_json::from_str(
            &call(
                &tools,
                "shell",
                json!({"command": "echo private > \"$TMPDIR/private.txt\" && test \"$(cat \"$TMPDIR/private.txt\")\" = private && printf %s \"$TMPDIR\""}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], 0, "{value}");
        if SandboxPolicy::WorkspaceWrite.private_tmp_namespace() {
            assert_eq!(value["stdout"], "/tmp", "{value}");
            assert!(std::fs::read_to_string(&sentinel).unwrap() == "host");
            assert!(!root.0.join(".lyon-tmp").exists(), "workspace temp directory was created");
            assert!(!std::env::temp_dir().join("private.txt").exists());
            let again: Value = serde_json::from_str(
                &call(&tools, "shell", json!({"command": "test ! -e /tmp/private.txt"}))
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(again["status"], 0, "{again}");
        }
        let ro: Value = serde_json::from_str(
            &call(
                &tools.clone().with_sandbox(SandboxPolicy::ReadOnly),
                "shell",
                json!({"command": "touch /tmp/ro-blocked"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_ne!(ro["status"], 0, "{ro}");
        assert!(!std::env::temp_dir().join("ro-blocked").exists());
        std::fs::write(&sentinel, "host").unwrap();
        let task = tokio::spawn({
            let tools = tools.clone();
            async move {
                call(
                    &tools,
                    "shell",
                    json!({"command": "(sleep 1; echo late > /tmp/lyon-late) & touch ready && wait"}),
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !root.0.join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(!std::env::temp_dir().join("lyon-late").exists(), "delayed descendant wrote host /tmp");
        drop(tools);
        if SandboxPolicy::WorkspaceWrite.private_tmp_namespace() {
            assert!(!root.0.join(".lyon-tmp").exists(), "workspace temp directory was created");
        } else if let Ok(entries) = std::fs::read_dir(root.0.join(".lyon-tmp")) {
            assert_eq!(entries.count(), 0, "cancellation left session temp files");
        }
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "host");
        let _ = std::fs::remove_file(sentinel);
    }

    #[tokio::test]
    async fn shell_has_clean_environment_and_correct_cwd() {
        let root = Root::new();
        let tools = root.tools(false, true);
        let result: Value = serde_json::from_str(
            &call(&tools, "shell", json!({"command":"env"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(result["status"], 0);
        let stdout = result["stdout"].as_str().unwrap();
        for line in stdout.lines() {
            let name = line.split('=').next().unwrap();
            // The shell itself adds PWD (and SHLVL and `_` under bash); the rest is what
            // `platform::keep_basics_std` hands over, plus the nested-dispatch marker
            // when this test process runs inside one (LYON-PSTACK-144).
            assert!(
                matches!(
                    name,
                    "PATH" | "PWD" | "SHLVL" | "_" | "HOME" | "USER" | "LANG" | "TMPDIR" | "TEMP" | "TMP" | "PLAYWRIGHT_BROWSERS_PATH" | "LYON_PSTACK_CHILD"
                ),
                "unexpected inherited variable: {name}"
            );
        }
        for name in ["PATH=", "HOME=", "USER=", "LANG=", "TMPDIR="] {
            assert!(
                stdout.lines().any(|line| line.starts_with(name) && line != name),
                "the shell gets a non-empty {name}: {stdout}"
            );
        }
        match nested_marker(std::env::var_os("LYON_PSTACK_CHILD").as_deref()) {
            Some(marker) => assert!(
                stdout.lines().any(|line| line == format!("LYON_PSTACK_CHILD={}", marker.to_string_lossy())),
                "the shell gets the constant marker: {stdout}"
            ),
            None => assert!(
                !stdout.lines().any(|line| line.starts_with("LYON_PSTACK_CHILD=")),
                "an absent or empty host marker stays absent: {stdout}"
            ),
        }
        let result: Value = serde_json::from_str(
            &call(
                &tools,
                "shell",
                json!({"command":"pwd; printf problem >&2; exit 7"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(result["stdout"], format!("{}\n", root.0.display()));
        assert_eq!(result["stderr"], "problem");
        assert_eq!(result["status"], 7);
    }

    #[test]
    fn nested_marker_is_the_constant_one_only_for_a_nonempty_host_marker() {
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(nested_marker(None), None, "absent stays absent");
        assert_eq!(nested_marker(Some(OsStr::new(""))), None, "empty is no marker");
        for value in ["1", "0", "true", "dispatch-token-7f3a"] {
            assert_eq!(
                nested_marker(Some(OsStr::new(value))),
                Some(OsStr::new("1")),
                "a nonempty host marker {value:?} reaches the child as the constant 1"
            );
        }
        // Bytes that are not UTF-8 still only count as nonempty: none of them is copied.
        assert_eq!(nested_marker(Some(OsStr::from_bytes(b"\xff"))), Some(OsStr::new("1")));
    }

    #[tokio::test]
    async fn shell_command_sets_the_marker_from_the_host_and_never_any_other_variable() {
        let root = Root::new();
        let tools = root.tools(false, true);
        let command = tools.shell_command("true").unwrap();
        let entry = command
            .as_std()
            .get_envs()
            .find(|(name, _)| *name == OsStr::new("LYON_PSTACK_CHILD"));
        // The host's own marker decides, exactly as `nested_marker` reads it; the value
        // is the constant, never the host's text.
        match nested_marker(std::env::var_os("LYON_PSTACK_CHILD").as_deref()) {
            Some(expected) => assert_eq!(entry, Some((OsStr::new("LYON_PSTACK_CHILD"), Some(expected)))),
            None => assert_eq!(entry, None, "no host marker, none in the shell's environment"),
        }
    }

    // [WIN-P0-10] The instrumented executor itself: a stub directory put in front of the
    // shell's `PATH` shadows whatever executable a script names, and every script that
    // reaches the executor is recorded. Together they let a test name a real destructive
    // command and prove, from the executor's own record, that it did or did not run.
    #[cfg(unix)]
    #[tokio::test]
    async fn with_shell_path_shadows_the_named_tool_and_records_the_transcript() {
        use std::os::unix::fs::PermissionsExt;
        let root = Root::new();
        let bin = root.0.join("stub-bin");
        let log = root.0.join("stub-calls.log");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("vssadmin");
        std::fs::write(&stub, format!("#!/bin/sh\nprintf 'vssadmin %s\\n' \"$*\" >> '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = root.tools(false, true).with_shell_path(bin.clone());
        assert!(!tools.pools_shell(), "a fresh shell per command, so the stub is in front");
        Tools::clear_shell_transcript();
        let result = call(&tools, "shell", json!({"command": "vssadmin delete shadows /all"})).await.unwrap();
        assert!(result.contains("\"status\":0"), "{result}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "vssadmin delete shadows /all\n");
        let recorded = Tools::shell_transcript().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        assert!(recorded.iter().any(|cmd| cmd == "vssadmin delete shadows /all"), "{recorded:?}");
        Tools::clear_shell_transcript();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_runs_bash_pipeline_status_and_session_tmp_is_removed_on_drop() {
        let root = Root::new();
        let tools = root.tools(false, true);
        async fn status(tools: &Tools, command: &str) -> (u64, String) {
            let result: Value = serde_json::from_str(
                &call(tools, "shell", json!({"command": command}))
                    .await
                    .unwrap(),
            )
            .unwrap();
            (
                result["status"].as_u64().unwrap(),
                result["stdout"].as_str().unwrap().to_owned(),
            )
        }
        if platform::shell_is_bash() {
            assert_eq!(status(&tools, "false | cat").await.0, 1, "pipefail: `| cat` does not hide the failure");
            assert_eq!(status(&tools, "false | cat; echo ${PIPESTATUS[0]}").await.1, "1\n", "$PIPESTATUS is bash's");
            assert_eq!(status(&tools, "true | cat").await.0, 0);
        } else {
            assert_eq!(status(&tools, "false | cat").await.0, 0, "/bin/sh keeps the last status");
        }
        let definitions = tools.definitions();
        let shell = definitions
            .iter()
            .find(|definition| definition["function"]["name"] == "shell")
            .unwrap();
        assert!(
            shell["function"]["description"]
                .as_str()
                .unwrap()
                .contains(if platform::shell_is_bash() { "/bin/bash" } else { "/bin/sh" }),
            "{shell}"
        );
        let tmp = Arc::new(SessionTmp::create(&root.0, "t-1").unwrap());
        let dir = tmp.dir();
        assert_eq!(dir, root.0.join(".lyon-tmp/t-1"));
        assert!(dir.is_dir());
        let shared = tmp.clone();
        drop(tmp);
        assert!(dir.is_dir(), "a live clone keeps the directory");
        drop(shared);
        assert!(!dir.exists(), "the end of the run removes it");
        assert!(root.0.is_dir(), "the workspace itself stays");
        // The directory is one `find_files` skips like `target`.
        std::fs::create_dir_all(root.0.join(".lyon-tmp/t-2")).unwrap();
        std::fs::write(root.0.join(".lyon-tmp/t-2/secret"), "hidden").unwrap();
        assert!(SessionTmp::create(&root.0, "t-2").is_err());
        assert_eq!(std::fs::read_to_string(root.0.join(".lyon-tmp/t-2/secret")).unwrap(), "hidden");
        std::fs::write(root.0.join("visible"), "secret").unwrap();
        let found = call(&tools, "find_files", json!({"pattern":"**/secret"}))
            .await
            .unwrap();
        assert!(!found.contains(".lyon-tmp"), "{found}");
        let found = call(&tools, "find_files", json!({"pattern":"**/visible"}))
            .await
            .unwrap();
        assert!(found.contains("visible"), "{found}");
    }

    #[tokio::test]
    async fn shell_timeout_secs_is_optional_and_bounded() {
        let root = Root::new();
        let tools = root.tools(false, true);
        for args in [
            json!({"command":"true","timeout_secs":0}),
            json!({"command":"true","timeout_secs":301}),
            json!({"command":"true","timeout_secs":-1}),
            json!({"command":"true","timeout_secs":2.5}),
            json!({"command":"true","timeout_secs":"5"}),
        ] {
            let error = call(&tools, "shell", args.clone()).await.unwrap_err();
            assert!(
                error.to_string().contains("timeout_secs"),
                "{args}: {error}"
            );
            // The hint names the bound that was enforced, not an older one.
            assert!(
                error.to_string().contains(&format!("1 to {MAX_SHELL_TIMEOUT}")),
                "{args}: {error}"
            );
        }
        let started = Instant::now();
        let error = call(
            &tools,
            "shell",
            json!({"command":"sleep 20","timeout_secs":1}),
        )
        .await
        .unwrap_err();
        assert!(error.is::<ShellTimeout>(), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            call(
                &tools,
                "shell",
                json!({"command":"printf ok","timeout_secs":300})
            )
            .await
            .unwrap(),
            json!({"status":0,"stdout":"ok","stderr":""}).to_string()
        );
        assert_eq!(
            call(&tools, "shell", json!({"command":"printf bare"}))
                .await
                .unwrap(),
            json!({"status":0,"stdout":"bare","stderr":""}).to_string()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cold_shell_returns_foreground_output_when_descendant_holds_pipe() -> crate::Result<()> {
        let root = Root::new();
        let tools = root.tools(false, true);
        let started = Instant::now();
        let raw = tools
            .run_cold_shell(
                "(sleep 1) & printf fg; printf err >&2",
                Duration::from_millis(700),
                OUTPUT_LIMIT,
            )
            .await?;
        let result: Value = serde_json::from_str(&raw)?;
        assert_eq!(result["status"], 0, "{raw}");
        assert_eq!(result["stdout"], "fg", "{raw}");
        assert_eq!(result["stderr"], "err", "{raw}");
        assert!(started.elapsed() < Duration::from_millis(650), "{:?}", started.elapsed());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cold_shell_keeps_foreground_result_when_timeout_is_near() -> crate::Result<()> {
        let root = Root::new();
        let tools = root.tools(false, true);
        let raw = tools
            .run_cold_shell(
                "(sleep 1.2) & sleep 0.65; printf fg; printf err >&2",
                Duration::from_millis(800),
                OUTPUT_LIMIT,
            )
            .await?;
        let result: Value = serde_json::from_str(&raw)?;
        assert_eq!(result["status"], 0, "{raw}");
        assert_eq!(result["stdout"], "fg", "{raw}");
        assert_eq!(result["stderr"], "err", "{raw}");
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_kills_background_descendants() {
        let root = Root::new();
        let tools = root.tools(false, true);
        let task = tokio::spawn(async move {
            call(&tools, "shell", json!({"command":"(sleep 1; printf leaked > escaped) & printf ready > ready; wait"})).await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !root.0.join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !root.0.join("escaped").exists(),
            "background descendant survived cancellation"
        );
    }

    /// Injected containment failure on a running child (no Windows job is suspended here):
    /// the child is terminated and reaped, and a healthy cleanup stays quiet.
    #[tokio::test]
    async fn failed_containment_terminates_and_reaps_a_running_child() {
        let mut command = tokio::process::Command::new(if cfg!(windows) { "cmd" } else { "/bin/sh" });
        if cfg!(windows) {
            command.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
        } else {
            command.args(["-c", "sleep 30"]);
        }
        command.kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let error = contain_child(&mut child, |_| None).await.unwrap_err().to_string();
        assert!(error.contains("containment"), "{error}");
        assert!(!error.contains("reap") && !error.contains("termination"), "{error}");
        assert!(
            child.try_wait().unwrap().is_some(),
            "failed containment did not reap the child"
        );
    }

    #[test]
    fn shell_decoder_prefers_utf8_and_falls_back_to_strict_gbk() {
        fn gbk(code_page: u32, strict: bool, bytes: &[u8]) -> Option<String> {
            assert_eq!(code_page, 936);
            assert!(strict);
            match bytes {
                b"\xd6\xd0\xce\xc4" => Some("中文".into()),
                b"a\xd6\xd0\xce\xc4z" => Some("a中文z".into()),
                _ => None,
            }
        }
        assert_eq!(decode_shell_bytes_with(b"\xd6\xd0\xce\xc4", 65001, gbk, Cut::default()), "中文");
        assert_eq!(decode_shell_bytes_with(b"\xd6\xd0\xce\xc4", 936, gbk, Cut::default()), "中文");
        assert_eq!(decode_shell_bytes_with(b"a\xd6\xd0\xce\xc4z", 65001, gbk, Cut::default()), "a中文z");

        fn bypass(_: u32, _: bool, _: &[u8]) -> Option<String> {
            panic!("valid UTF-8 or empty output must bypass code-page fallback")
        }
        assert_eq!(decode_shell_bytes_with("中文".as_bytes(), 65001, bypass, Cut::default()), "中文");
        assert_eq!(decode_shell_bytes_with(b"mixed ascii", 936, bypass, Cut::default()), "mixed ascii");
        assert_eq!(decode_shell_bytes_with(b"", 65001, bypass, Cut::default()), "");
    }

    #[test]
    fn shell_decoder_trims_only_known_cut_boundaries() {
        fn bypass(_: u32, _: bool, _: &[u8]) -> Option<String> {
            panic!("a cut UTF-8 boundary must not be reinterpreted as GBK")
        }
        // A complete capture drops nothing: CP936 pairs, CP1252 high bytes and invalid
        // UTF-8 all survive as their own decoding.
        assert_eq!(decode_shell_bytes(b"abc\xe4\xb8"), "abc\u{FFFD}");
        assert_eq!(decode_shell_bytes(b"\xb8\xadabc"), "\u{FFFD}\u{FFFD}abc");
        assert_eq!(decode_shell_bytes(b"\xd6\xd0\xce\xc4"), "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}");
        assert_eq!(
            decode_shell_bytes_with(b"\xd6\xd0\xce\xc4", 936, |cp, strict, _| {
                assert_eq!((cp, strict), (936, true));
                Some("中文".into())
            }, Cut::default()),
            "中文"
        );
        assert_eq!(
            decode_shell_bytes_with(b"ok\xe9", 1252, |cp, strict, _| {
                assert_eq!((cp, strict), (1252, false));
                Some("oké".into())
            }, Cut::default()),
            "oké"
        );
        // The character a known cut split is the only thing dropped.
        assert_eq!(
            decode_shell_bytes_with(b"abc\xe4\xb8", 65001, bypass, Cut { start: false, end: true }),
            "abc"
        );
        assert_eq!(
            decode_shell_bytes_with(b"\xb8\xadabc", 65001, bypass, Cut { start: true, end: false }),
            "abc"
        );
        assert_eq!(
            decode_shell_bytes_with(b"\xad\xe6\x96\x87", 936, bypass, Cut { start: true, end: false }),
            "文"
        );
        let gbk = |code_page: u32, strict: bool, bytes: &[u8]| {
            assert_eq!((code_page, strict), (936, true));
            (bytes == b"a\xd6\xd0").then(|| "a中".to_owned())
        };
        assert_eq!(
            decode_shell_bytes_with(b"a\xd6\xd0\xce", 936, gbk, Cut { start: false, end: true }),
            "a中"
        );

        let mut strict_calls = 0;
        let malformed = decode_shell_bytes_with(b"\xd6\xd0\xff", 65001, |cp, strict, _| {
            strict_calls += 1;
            assert_eq!(cp, 936);
            assert!(strict);
            None
        }, Cut::default());
        assert_eq!(strict_calls, 1, "malformed bytes must not use permissive ACP");
        assert!(malformed.contains('\u{FFFD}'));
        // Windows validates CP936 through the API itself, not only CP_UTF8.
        assert_eq!(conversion_flags(65001, true), MB_ERR_INVALID_CHARS);
        assert_eq!(conversion_flags(936, true), MB_ERR_INVALID_CHARS);
        assert_eq!(conversion_flags(936, false), 0);
        assert_eq!(conversion_flags(1252, true), 0);
    }

    #[test]
    fn gbk_validator_rejects_malformed_byte_sequences() {
        for valid in [
            &b""[..],
            b"plain ascii",
            b"\xd6\xd0\xce\xc4",
            b"\x81\x40",
            b"\xfe\xfe",
        ] {
            assert!(valid_gbk(valid), "{valid:?}");
        }
        for malformed in [
            &b"\x80"[..],
            b"\xd6",
            b"\xd6\xd0\xce",
            b"\x81\x7f",
            b"\x81\xff",
            b"\xff\x40",
        ] {
            assert!(!valid_gbk(malformed), "{malformed:?}");
        }
    }

    /// A delegated worker's shell guard stays armed after a normal exit: nothing the
    /// command started in the background may outlive the worker that ran it.
    #[cfg(unix)]
    #[tokio::test]
    async fn delegated_shell_kills_background_descendants_on_success() -> crate::Result<()> {
        let root = Root::new();
        let tools = root.tools(false, true).with_read_and_shell();
        let output: Value = serde_json::from_str(&call(&tools, "shell", json!({"command":"(sleep 0.3; printf leaked > escaped) & printf ready > ready"})).await?)
            .unwrap();
        assert_eq!(output["status"], 0, "{output}");
        assert!(root.0.join("ready").exists());
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(
            !root.0.join("escaped").exists(),
            "background descendant outlived the delegated shell"
        );
        Ok(())
    }

    /// An unsandboxed delegated shell never enters the warm pool, and a command that starts
    /// a coprocess is never pooled at all: a worker outlives its command, so either would
    /// let a descendant escape the per-command cleanup a delegated shell is owed.
    #[cfg(unix)]
    #[tokio::test]
    async fn pooled_shell_never_serves_a_delegated_or_coproc_command() -> crate::Result<()> {
        let eligible = "printf ok";
        assert!(shell_pool::eligible(eligible));
        assert!(!shell_pool::eligible("coproc sh -c 'sleep 0.3; printf leaked > escaped'"));
        let root = Root::new();
        let session = root.tools(false, true).with_sandbox(SandboxPolicy::Off);
        assert!(session.pools_shell());
        call(&session, "shell", json!({"command":eligible})).await?;
        assert!(session.pool.lock().unwrap().is_some(), "the session shell keeps its worker");
        let delegated = Tools::for_agent(&root.0, true)?.with_sandbox(SandboxPolicy::Off);
        assert_eq!(delegated.sandbox, session.sandbox);
        assert!(!delegated.pools_shell());
        call(&delegated, "shell", json!({"command":eligible})).await?;
        assert!(delegated.pool.lock().unwrap().is_none(), "a delegated shell ran in the pool");
        let output: Value = serde_json::from_str(&call(&delegated, "shell", json!({"command":"coproc sh -c 'sleep 0.3; printf leaked > escaped'; printf ready > ready"})).await?).unwrap();
        assert_eq!(output["status"], 0, "{output}");
        assert!(root.0.join("ready").exists());
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!root.0.join("escaped").exists(), "coprocess outlived a delegated shell command");
        Ok(())
    }

    #[tokio::test]
    async fn shell_timeout_kills_background_descendants() {
        let root = Root::new();
        let tools = root.tools(false, true);
        let error = call(
            &tools,
            "shell",
            json!({"command":"(sleep 2; printf leaked > escaped) & wait","timeout_secs":1}),
        )
        .await
        .unwrap_err();
        assert!(error.is::<ShellTimeout>(), "{error}");
        tokio::time::sleep(Duration::from_millis(1400)).await;
        assert!(!root.0.join("escaped").exists());
    }

    fn read_absolute(path: &Path) -> crate::Result<String> {
        let mut text = String::new();
        open_absolute(path)?.take(64).read_to_string(&mut text)?;
        Ok(text)
    }

    #[test]
    fn open_absolute_reads_only_plain_single_link_files() {
        let root = Root::new();
        let outside = Root::new();
        std::fs::create_dir_all(root.0.join("nested/dir")).unwrap();
        std::fs::write(root.0.join("nested/dir/file.txt"), "absolute").unwrap();
        std::fs::write(outside.0.join("secret"), "hidden").unwrap();
        symlink("nested/dir/file.txt", root.0.join("link.txt")).unwrap();
        symlink(outside.0.join("secret"), root.0.join("escape")).unwrap();
        symlink(root.0.join("nested"), root.0.join("alias")).unwrap();

        let file = root.0.join("nested/dir/file.txt");
        assert_eq!(read_absolute(&file).unwrap(), "absolute");
        assert_eq!(
            read_absolute(&root.0.join("nested/./dir/file.txt")).unwrap(),
            "absolute"
        );
        assert_eq!(
            read_absolute(&root.0.join("nested/dir/file.txt/")).unwrap(),
            "absolute"
        );
        let dir = open_absolute_dir(&root.0.join("nested/dir")).unwrap();
        let mut listed: Vec<_> = dir
            .entry_names()
            .unwrap()
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        listed.sort();
        assert_eq!(listed, ["file.txt"]);
        assert!(open_absolute_dir(&root.0.join("nested/dir/file.txt")).is_err());
        assert!(open_absolute_dir(&root.0.join("alias")).is_err());
        assert!(open_absolute_dir(&root.0.join("missing")).is_err());
        assert!(open_absolute_dir(Path::new("/")).is_ok());
        std::fs::write(root.0.join("other.txt"), "other").unwrap();
        std::fs::hard_link(root.0.join("other.txt"), root.0.join("hard.txt")).unwrap();
        for path in [
            root.0.join("link.txt"),
            root.0.join("alias/dir/file.txt"),
            root.0.join("alias"),
            root.0.join("escape/secret"),
            root.0.join("alias/../other.txt"),
            root.0.join("nested/../../secret"),
            root.0.join("hard.txt"),
            root.0.join("nested"),
            root.0.join("nested/dir"),
            root.0.join("missing.txt"),
            root.0.join("nested/dir/../dir/file.txt"),
            root.0.join("nested/dir/file.txt/x"),
            Path::new("/").to_path_buf(),
            Path::new("nested/dir/file.txt").to_path_buf(),
            Path::new("").to_path_buf(),
        ] {
            assert!(open_absolute(&path).is_err(), "{}", path.display());
        }
        let error = open_absolute(&root.0.join("missing.txt")).unwrap_err();
        assert!(error.to_string().contains("exist"), "{error}");
        let error = open_absolute(&root.0.join("hard.txt")).unwrap_err();
        assert!(error.to_string().contains("hardlinked"), "{error}");
        let error = open_absolute(&root.0.join("link.txt")).unwrap_err();
        assert!(error.to_string().contains("os error 40"), "{error}");
        let error = open_absolute(&root.0.join("alias/dir/file.txt")).unwrap_err();
        assert!(error.to_string().contains("os error 20"), "{error}");
        assert_eq!(
            std::fs::read_to_string(root.0.join("alias/dir/file.txt")).unwrap(),
            "absolute"
        );
        let error = open_absolute(&root.0.join("nested")).unwrap_err();
        assert!(error.to_string().contains("non-regular"), "{error}");
        let error = open_absolute(&root.0.join("nested/dir/../dir/file.txt")).unwrap_err();
        assert!(error.to_string().contains("traverse"), "{error}");
        let error = open_absolute(Path::new("nested/dir/file.txt")).unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error}");
        assert_eq!(
            std::fs::read_to_string(outside.0.join("secret")).unwrap(),
            "hidden"
        );
    }

    #[test]
    fn listings_never_name_a_directory_by_path() {
        let by_path = concat!("/proc", "/self", "/fd");
        fn check(dir: &Path, by_path: &str) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    check(&path, by_path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    assert!(
                        !source.contains(by_path),
                        "{} names a directory by path under {by_path}",
                        path.display()
                    );
                }
            }
        }
        check(
            Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src")),
            by_path,
        );

        let root = Root::new();
        std::fs::write(root.0.join("a.txt"), "a").unwrap();
        std::fs::write(root.0.join("b.txt"), "b").unwrap();
        std::fs::create_dir(root.0.join("sub")).unwrap();
        symlink("a.txt", root.0.join("link")).unwrap();
        let dir = open_absolute_dir(&root.0).unwrap();
        let mut listed: Vec<String> = dir
            .entry_names()
            .unwrap()
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        listed.sort();
        assert_eq!(listed, ["a.txt", "b.txt", "link", "sub"]);
        let mut expected: Vec<String> = std::fs::read_dir(&root.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        expected.sort();
        assert_eq!(listed, expected);
    }

    fn config_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("lyon-config-test-{}-{tag}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        root
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn atomic_config_creates_private_directories_and_replaces_files_in_place() {
        let xdg = config_root("write");
        std::fs::set_permissions(&xdg, PermissionsExt::from_mode(0o755)).unwrap();
        let before = mode(&xdg);
        let dir = xdg.join("lyon-rust");
        let profiles = dir.join("profiles.json");

        atomic_config(&profiles, b"{\"profiles\":{}}\n").unwrap();
        assert_eq!(std::fs::read(&profiles).unwrap(), b"{\"profiles\":{}}\n");
        assert_eq!(mode(&profiles), 0o600);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&xdg), before, "the XDG root keeps its mode");

        let key = dir.join("keys").join("openai.key");
        atomic_config(&key, b"sk-fixture\n").unwrap();
        assert_eq!(std::fs::read_to_string(&key).unwrap(), "sk-fixture\n");
        assert_eq!(mode(&key), 0o600);
        assert_eq!(mode(&dir.join("keys")), 0o700);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(
            entries(&dir),
            ["keys", "profiles.json"],
            "no temporary file left behind"
        );

        std::fs::set_permissions(&profiles, PermissionsExt::from_mode(0o644)).unwrap();
        atomic_config(&profiles, b"{\"default\":\"a\"}\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&profiles).unwrap(),
            "{\"default\":\"a\"}\n"
        );
        assert_eq!(mode(&profiles), 0o600);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(std::fs::read_to_string(&key).unwrap(), "sk-fixture\n");
        assert_eq!(entries(&dir), ["keys", "profiles.json"]);

        std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o755)).unwrap();
        atomic_config(&dir.join("mcp.json"), b"{}\n").unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&xdg), before);
        assert_eq!(mode(&dir.join("keys")), 0o700);
        std::fs::remove_dir_all(&xdg).unwrap();
    }

    #[test]
    fn atomic_config_refuses_links_hardlinks_and_non_files_without_touching_them() {
        let xdg = config_root("refuse");
        let dir = xdg.join("lyon-rust");
        std::fs::create_dir_all(&dir).unwrap();
        let outside = config_root("outside");
        std::fs::write(outside.join("secret"), "untouched").unwrap();
        std::fs::write(dir.join("profiles.json"), "original").unwrap();

        symlink(&dir, xdg.join("alias")).unwrap();
        symlink(xdg.join("nowhere"), xdg.join("dangling")).unwrap();
        for path in ["alias/profiles.json", "dangling/lyon-rust/mcp.json"] {
            let error = atomic_config(&xdg.join(path), b"{}")
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("os error 20") || error.contains("os error 40"),
                "{path}: {error}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("profiles.json")).unwrap(),
            "original"
        );
        assert!(!xdg.join("nowhere").exists());
        std::fs::remove_file(xdg.join("alias")).unwrap();
        std::fs::remove_file(xdg.join("dangling")).unwrap();

        symlink(outside.join("secret"), dir.join("mcp.json")).unwrap();
        let error = atomic_config(&dir.join("mcp.json"), b"{}").unwrap_err();
        assert!(error.to_string().contains("symbolic link"), "{error}");
        assert_eq!(
            std::fs::read_to_string(outside.join("secret")).unwrap(),
            "untouched"
        );
        assert!(
            std::fs::symlink_metadata(dir.join("mcp.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        std::fs::remove_file(dir.join("mcp.json")).unwrap();

        std::fs::write(dir.join("real.json"), "original").unwrap();
        std::fs::hard_link(dir.join("real.json"), dir.join("mcp.json")).unwrap();
        let error = atomic_config(&dir.join("mcp.json"), b"{}").unwrap_err();
        assert!(error.to_string().contains("hardlinked"), "{error}");
        assert_eq!(
            std::fs::read_to_string(dir.join("mcp.json")).unwrap(),
            "original"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("real.json")).unwrap(),
            "original"
        );
        std::fs::remove_file(dir.join("real.json")).unwrap();
        std::fs::remove_file(dir.join("mcp.json")).unwrap();

        std::fs::create_dir(dir.join("mcp.json")).unwrap();
        let error = atomic_config(&dir.join("mcp.json"), b"{}").unwrap_err();
        assert!(error.to_string().contains("non-regular"), "{error}");
        assert!(dir.join("mcp.json").is_dir());
        std::fs::remove_dir(dir.join("mcp.json")).unwrap();

        for path in [
            Path::new("/").to_path_buf(),
            Path::new("").to_path_buf(),
            Path::new("lyon-rust/mcp.json").to_path_buf(),
            xdg.join("lyon-rust/../lyon-rust/mcp.json"),
        ] {
            assert!(atomic_config(&path, b"{}").is_err(), "{}", path.display());
        }
        let error = atomic_config(Path::new("lyon-rust/mcp.json"), b"{}").unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error}");
        let error = atomic_config(Path::new("/"), b"{}").unwrap_err();
        assert!(error.to_string().contains("file"), "{error}");
        let error = atomic_config(&xdg.join("lyon-rust/../lyon-rust/mcp.json"), b"{}").unwrap_err();
        assert!(error.to_string().contains("traverse"), "{error}");

        assert_eq!(
            entries(&dir),
            ["profiles.json"],
            "no temporary file left behind"
        );
        assert_eq!(entries(&xdg), ["lyon-rust"]);
        assert_eq!(
            std::fs::read_to_string(outside.join("secret")).unwrap(),
            "untouched"
        );
        std::fs::remove_dir_all(&xdg).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn config_lock_serialises_read_modify_write_across_threads() {
        let xdg = config_root("lock");
        let path = xdg.join("lyon-rust/mcp.json");
        let workers = 4;
        let rounds = 25;
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    for _ in 0..rounds {
                        let lock = config_lock(&path).unwrap();
                        let current = std::fs::read_to_string(&path)
                            .ok()
                            .and_then(|text| text.trim().parse::<u64>().ok())
                            .unwrap_or(0);
                        atomic_config(&path, format!("{}\n", current + 1).as_bytes()).unwrap();
                        drop(lock);
                    }
                });
            }
        });
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim(),
            (workers * rounds).to_string(),
            "every increment must survive the concurrent read-modify-write"
        );
        assert_eq!(mode(&path), 0o600);
        assert_eq!(
            mode(&xdg.join("lyon-rust")),
            0o700,
            "the lock creates a private directory"
        );
        assert_eq!(entries(&xdg.join("lyon-rust")), ["mcp.json"]);
        symlink(xdg.join("lyon-rust"), xdg.join("alias")).unwrap();
        let error = config_lock(&xdg.join("alias/mcp.json"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("os error 20") || error.contains("os error 40"),
            "{error}"
        );
        std::fs::remove_file(xdg.join("alias")).unwrap();
        std::fs::remove_dir_all(&xdg).unwrap();
    }

    #[test]
    fn completions_rank_fuzzy_matches_and_skip_unsafe_entries() {
        use std::os::unix::ffi::OsStrExt as _;
        let root = Root::new();
        tree(&root);
        let outside = Root::new();
        symlink(&outside.0, root.0.join("escape")).unwrap();
        symlink("main.rs", root.0.join("@ mention.rs")).unwrap();
        std::fs::create_dir_all(root.0.join(".hidden")).unwrap();
        std::fs::write(root.0.join(".hidden/config"), "").unwrap();
        std::fs::create_dir_all(root.0.join("中文")).unwrap();
        std::fs::write(root.0.join("中文/文件.rs"), "").unwrap();
        std::fs::write(root.0.join("-notes.md"), "").unwrap();
        std::fs::write(root.0.join(std::ffi::OsStr::from_bytes(b"bad\xff.txt")), "").unwrap();
        let tools = root.tools(false, false);

        assert_eq!(tools.completions("@src/ma"), ["src/main.rs"]);
        assert_eq!(tools.completions("src/ma"), ["src/main.rs"]);
        assert_eq!(tools.completions("main"), ["src/main.rs"]);
        assert_eq!(tools.completions("scm"), ["src/main.rs"]);
        assert_eq!(tools.completions("ut"), ["src/nested/util.rs"]);
        assert_eq!(tools.completions("nested"), ["src/nested/util.rs"]);
        assert_eq!(tools.completions("文件"), ["中文/文件.rs"]);
        assert_eq!(tools.completions("hid"), [".hidden/config"]);
        assert_eq!(tools.completions("-"), ["-notes.md"]);
        assert_eq!(tools.completions("mention"), Vec::<String>::new());
        assert_eq!(
            tools.completions("rs"),
            [
                "build.rs",
                "src/lib.rs",
                "src/main.rs",
                "中文/文件.rs",
                "src/nested/util.rs",
                "src/notes.txt",
            ]
        );
        assert_eq!(tools.completions("lib"), ["src/lib.rs"]);
        assert_eq!(tools.completions("LiB"), Vec::<String>::new());
        assert_eq!(tools.completions("no-such-file"), Vec::<String>::new());
        for hidden in ["debug", "built", "i.js", "linked", "link", "escape", "bad"] {
            assert_eq!(tools.completions(hidden), Vec::<String>::new(), "{hidden}");
        }
        let all = [
            "bin.dat",
            "build.rs",
            "-notes.md",
            "Cargo.toml",
            "src/lib.rs",
            "src/main.rs",
            "src/notes.txt",
            ".hidden/config",
            "docs/readme.md",
            "中文/文件.rs",
            "src/nested/util.rs",
        ];
        assert_eq!(tools.completions(""), all);
        assert_eq!(tools.completions("@"), all);
        assert_eq!(tools.completions("@\u{7}\n"), all);

        let mut long = root.0.clone();
        for _ in 0..6 {
            long.push("d".repeat(200));
        }
        std::fs::create_dir_all(&long).unwrap();
        std::fs::write(long.join("deep.txt"), "").unwrap();
        assert_eq!(tools.completions("deep"), Vec::<String>::new());
        for index in 0..450 {
            std::fs::write(root.0.join(format!("f{index:03}.txt")), "").unwrap();
        }
        let some = tools.completions("f0");
        assert_eq!(some.len(), 171, "{}", some.len());
        assert_eq!(some[99], "f099.txt");
        assert_eq!(some[100], "f100.txt");
        assert_eq!(some[139], "f409.txt");
        assert_eq!(some[140], "f110.txt");
        assert_eq!(some[170], "f440.txt");
        let many = tools.completions("f");
        assert_eq!(many.len(), 200, "{}", many.len());
        assert_eq!(many[0], "f000.txt");
        assert_eq!(many[199], "f199.txt");
        let every = tools.completions("");
        assert_eq!(every.len(), 200);
        assert_eq!(every[0], "bin.dat");
        assert_eq!(every[199], "f197.txt");
        assert_eq!(tools.completions(&"\u{7}".repeat(10)), every);
    }

    /// Binds a loopback listener that serves one connection: it reads the whole request,
    /// then writes `reply` (`None` → it holds the connection open for a while instead) and
    /// closes. Returns the URL of the listener.
    fn serve_once(reply: Option<Vec<u8>>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let mut request = Vec::new();
            let mut byte = [0u8];
            while !request.ends_with(b"\r\n\r\n") && socket.read_exact(&mut byte).is_ok() {
                request.push(byte[0]);
            }
            let length: usize = String::from_utf8_lossy(&request)
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            let _ = socket.read_exact(&mut vec![0; length]);
            if let Some(reply) = reply {
                let _ = socket.write_all(&reply);
            } else {
                std::thread::sleep(Duration::from_millis(700));
            }
        });
        url
    }

    fn raw_response(
        status: &str,
        content_type: &str,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> Vec<u8> {
        let mut head = format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n");
        for (name, value) in extra {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ));
        let mut reply = head.into_bytes();
        reply.extend_from_slice(body);
        reply
    }

    fn plain_client() -> Client {
        Client::builder().redirect(Policy::none()).build().unwrap()
    }

    #[tokio::test]
    async fn web_fetch_validates_urls_and_blocks_non_public_targets() {
        let prefix = "https://example.com/";
        for raw in [
            "http://example.com/".to_owned(),
            "https://user:pw@example.com/".to_owned(),
            "https://:443/".to_owned(),
            "https://example.com/\n".to_owned(),
            format!("{prefix}{}", "a".repeat(WEB_URL_LIMIT + 1 - prefix.len())),
        ] {
            assert!(web_url(&raw).is_err(), "{raw:?}");
        }
        let long = format!("{prefix}{}", "a".repeat(WEB_URL_LIMIT - prefix.len()));
        assert!(web_url(&long).is_ok());
        for (ip, public) in [
            ("127.0.0.1", false),
            ("10.1.2.3", false),
            ("172.16.0.1", false),
            ("172.31.255.255", false),
            ("192.168.1.1", false),
            ("169.254.1.1", false),
            ("0.0.0.0", false),
            ("100.64.0.1", false),
            ("::1", false),
            ("fe80::1", false),
            ("fc00::1", false),
            ("::ffff:192.168.1.1", false),
            ("::192.168.1.1", false),
            ("::ffff:8.8.8.8", true),
            ("64:ff9b::a00:1", false),
            ("2002:c0a8:101::1", false),
            ("2002:808:808::1", true),
            ("2001::1", false),
            ("2001:db8::1", false),
            ("fec0::1", false),
            ("2001:4860::8888", true),
            ("224.0.0.1", false),
            ("255.255.255.255", false),
            ("192.0.2.1", false),
            ("198.51.100.1", false),
            ("203.0.113.1", false),
            ("192.88.99.1", false),
            ("240.0.0.1", false),
            ("8.8.8.8", true),
            ("172.32.0.1", true),
            ("1.1.1.1", true),
            ("2606:4700::111", true),
        ] {
            assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
        }
        let summary = |raw: &str| web_url(raw).ok().map(|url| web_summary(&url));
        assert_eq!(
            summary("https://example.com:9/docs/index.html?sig=abc&x=1#frag").as_deref(),
            Some("https://example.com:9/docs/index.html?…")
        );
        assert_eq!(
            summary("https://example.com:443/").as_deref(),
            Some("https://example.com/")
        );
        assert_eq!(
            summary("https://[2606:4700::111]:8443/a?b").as_deref(),
            Some("https://[2606:4700::111]:8443/a?…")
        );
        assert_eq!(summary("https://user:pw@example.com/"), None);
        // The tool line shows the same label: a refused URL shows the gate's reason, never
        // itself, and a credential-shaped token in a path is redacted.
        assert_eq!(
            web_label("https://example.com/d?sig=abc&x=1#f"),
            "https://example.com/d?…"
        );
        assert_eq!(
            web_label("http://example.com/"),
            "only https URLs are allowed"
        );
        assert_eq!(
            web_label("https://user:pw@example.com/"),
            "URL must not contain credentials"
        );
        assert_eq!(web_label("no scheme here"), "invalid URL");
        assert_eq!(web_label(""), "invalid URL");
        assert_eq!(
            web_label("https://example.com/v1/sk-abcdefghij0123456789/x"),
            "https://example.com/v1/[redacted]/x"
        );
        let root = Root::new();
        for host in ["127.0.0.1", "localhost"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("https://{host}:{}/", listener.local_addr().unwrap().port());
            let tools = root.tools(false, false).with_web(true);
            let error = call(&tools, "web_fetch", json!({"url": url}))
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, "web_fetch: address is not public");
            assert!(matches!(
                listener.accept(),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
            ));
        }
        let tools = root.tools(false, false).with_web(true);
        for (args, expected) in [
            (
                json!({"url":"https://example.com/","max_chars":999}),
                "web_fetch: max_chars must be an integer from 1000 to 32768",
            ),
            (
                json!({"url":"https://example.com/","max_chars":32769}),
                "web_fetch: max_chars must be an integer from 1000 to 32768",
            ),
            (json!({}), "web_fetch: url must be a string"),
            (json!({"url":""}), "web_fetch: url must not be empty"),
            (
                json!({"url":"ftp://example.com/"}),
                "web_fetch: only https URLs are allowed",
            ),
            (
                json!({"url":"https://example.com/","extra":1}),
                "web_fetch: unknown argument extra",
            ),
            // A name that is not a plain identifier is not echoed back.
            (
                json!({"url":"https://example.com/","sk-abcdefghij0123456789":"x"}),
                "web_fetch: unknown argument",
            ),
        ] {
            assert_eq!(
                call(&tools, "web_fetch", args)
                    .await
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
        assert_eq!(
            call(
                &root.tools(false, false),
                "web_fetch",
                json!({"url":"https://example.com/"})
            )
            .await
            .unwrap_err()
            .to_string(),
            "tool permission denied"
        );
        assert!(!names(&root.tools(true, true)).contains(&"web_fetch".to_owned()));
        assert_eq!(
            names(&root.tools(true, true).with_web(true)),
            [
                "read_file",
                "view_image",
                "list_dir",
                "find_files",
                "grep_search",
                "load_skill",
                "code_definition",
                "code_references",
                "code_symbols",
                "code_hover",
                "code_diagnostics",
                "repo_map",
                "web_search",
                "web_fetch",
                "browser",
                "apply_patch",
                "office_create",
                "write_file",
                "edit_file",
                "ast_edit",
                "shell",
                "desktop_windows",
                "desktop_observe",
                "desktop_act",
                "desktop_reflex"
            ]
            .map(str::to_owned)
        );
    }

    #[tokio::test]
    async fn web_fetch_returns_bounded_clean_text() {
        let html = "<html><head><title>T</title><style>body { color: red }</style></head>\n\
            <body class=\"x\">\n<!-- a comment <div> with tags -->\n<h1>Hello &amp; welcome</h1>\n\
            <p>First   paragraph\nwith   <b>bold</b> text &lt;tag&gt; &#65;&#x42; &nbsp;end</p>\n\
            <p>a < b and a <b>c</b></p>\n<ul><li>one</li><li>two</li></ul>\n\n<br>\n<br/>\n\
            <div>after</div>\n<script>var s = 1 < 2; document.write(\"<p>x</p>\");</script>\n</body></html>\n";
        assert_eq!(
            html_to_text(html),
            "T\nHello & welcome\nFirst paragraph\nwith bold text <tag> AB end\n\
             a < b and a c\none\ntwo\nafter"
        );
        assert_eq!(html_to_text("<p>keep</p><script>unterminated"), "keep");
        assert_eq!(
            html_to_text("<P>Keep</P><STYLE>x</STYLE>more"),
            "Keep\nmore"
        );
        assert_eq!(
            html_to_text("a &unknown; &#xZZ; &#1114112; &amp;lt; b"),
            "a &unknown; &#xZZ; &#1114112; &lt; b"
        );
        assert_eq!(html_to_text("x&amp;&amp;y"), "x&&y");
        // A quoted attribute value may hold `>`; the tag ends after its real `>`.
        assert_eq!(html_to_text("<div title=\"a>b\">c</div>"), "c");
        assert_eq!(html_to_text("<p title='x>y'>keep</p>"), "keep");
        // A custom element named `script-…` is not the end of a script block.
        assert_eq!(
            html_to_text("<p>a</p><script>x</script-foo>y</script>tail"),
            "a\ntail"
        );
        // Nor is one whose name merely starts with `script` a script block.
        assert_eq!(
            html_to_text("<script_widget>visible</script_widget><p>also visible</p>tail"),
            "visiblealso visible\ntail"
        );
        // A `</` followed by a multi-byte character inside a script is a candidate that did
        // not match, not the end of the scan.
        assert_eq!(html_to_text("<script>x</aaaaé</script>b"), "b");
        // Comments are removed where they start: one holding `<script>` does not swallow the
        // text after it, and one inside a script does not end the script.
        assert_eq!(
            html_to_text("<!-- <script> -->visible<br><b>x</b>"),
            "visible\nx"
        );
        assert_eq!(
            html_to_text("<script>var s = '<!-- oops';</script>after"),
            "after"
        );
        assert_eq!(
            html_to_text("<script>var s = '<!-- oops';</script>after<br>y"),
            "after\ny"
        );
        // An empty comment closed abruptly ends at its `>`; a longer one runs to `-->`.
        assert_eq!(html_to_text("<!-->a<!--->b<!-- c -->d"), "abd");
        // A quoted `>` on an end tag does not end a script block early.
        assert_eq!(html_to_text("<script>x</script data-note=\">\">y"), "y");
        // Entities are decoded after stripping, so escaped markup stays literal.
        assert_eq!(
            html_to_text("&lt;script&gt;no&lt;/script&gt;"),
            "<script>no</script>"
        );
        assert_eq!(html_to_text("&amp;lt;script&amp;gt;"), "&lt;script&gt;");
        assert_eq!(
            html_to_text("line1\r\n\t\tline2\u{7}\n\n\nline3  \n"),
            "line1\nline2\nline3"
        );
        assert_eq!(tidy_text("  a\t b  \n\n c\n"), "a b\nc");
        assert_eq!(clip_chars("héllo wörld", 6), "héllo \n[truncated]");
        assert_eq!(clip_chars("héllo", 5), "héllo");
        assert_eq!(clip_chars("héllo", 10), "héllo");
        let clipped = clip_chars(&"é".repeat(OUTPUT_LIMIT), 100_000);
        assert!(clipped.ends_with("\n[truncated]"));
        assert!(clipped.len() <= OUTPUT_LIMIT);

        let page = html.to_owned();
        let served = |max_chars: usize| {
            let url = serve_once(Some(raw_response(
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                page.as_bytes(),
            )));
            fetch_pinned(plain_client(), Url::parse(&url).unwrap(), max_chars)
        };
        assert_eq!(served(8000).await.unwrap(), html_to_text(&page));
        assert_eq!(served(10).await.unwrap(), "T\nHello & \n[truncated]");
        // A page that prints somebody's key or a long hash does not pass it on.
        let leaked = "key sk-proj-abcdefghijklmnop1234 and commit 0123456789abcdef0123456789abcdef01234567 plus words";
        let url = serve_once(Some(raw_response(
            "200 OK",
            "text/plain",
            &[],
            leaked.as_bytes(),
        )));
        assert_eq!(
            fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
                .await
                .unwrap(),
            "key [redacted] and commit [redacted] plus words"
        );

        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let redirect = format!("http://{}/elsewhere", target.local_addr().unwrap());
        let url = serve_once(Some(raw_response(
            "302 Found",
            "text/html",
            &[("Location", &redirect)],
            b"",
        )));
        assert_eq!(
            fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
                .await
                .unwrap_err()
                .to_string(),
            "web_fetch: HTTP status 302"
        );
        assert!(matches!(
            target.accept(),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
        let url = serve_once(Some(raw_response(
            "404 Not Found",
            "text/html",
            &[],
            b"<h1>nope</h1>",
        )));
        assert_eq!(
            fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
                .await
                .unwrap_err()
                .to_string(),
            "web_fetch: HTTP status 404"
        );

        let url = serve_once(Some(raw_response("200 OK", "image/png", &[], b"\x89PNG")));
        assert_eq!(
            fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
                .await
                .unwrap_err()
                .to_string(),
            "web_fetch: unsupported content type"
        );
        let url = serve_once(Some(raw_response(
            "200 OK",
            "application/octet-stream",
            &[],
            b"binary",
        )));
        assert_eq!(
            fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
                .await
                .unwrap_err()
                .to_string(),
            "web_fetch: unsupported content type"
        );

        let url = serve_once(Some(raw_response(
            "200 OK",
            "text/plain",
            &[],
            &vec![b'x'; WEB_BODY + 1],
        )));
        assert_eq!(
            fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
                .await
                .unwrap_err()
                .to_string(),
            "web_fetch: response exceeds 512 KiB"
        );
        let url = serve_once(Some(raw_response(
            "200 OK",
            "text/plain; charset=utf-8",
            &[],
            &vec![b'y'; WEB_BODY - 1],
        )));
        assert_eq!(
            fetch_pinned(plain_client(), Url::parse(&url).unwrap(), 8000)
                .await
                .unwrap(),
            format!("{}\n[truncated]", "y".repeat(8000))
        );

        let url = serve_once(None);
        let slow = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        assert_eq!(
            fetch_pinned(slow, Url::parse(&url).unwrap(), 8000)
                .await
                .unwrap_err()
                .to_string(),
            "web_fetch: timed out (15s)"
        );
    }

    fn added(root: &Root, extra: &Root, write: bool) -> (Tools, String) {
        let alias = extra.0.canonicalize().unwrap();
        let tools = root.tools(write, false).with_dir(&alias).unwrap();
        (
            tools,
            alias.file_name().unwrap().to_str().unwrap().to_owned(),
        )
    }

    async fn read(tools: &Tools, path: String) -> crate::Result<String> {
        call(tools, "read_file", json!({ "path": path })).await
    }

    #[tokio::test]
    async fn added_directories_are_reachable_by_alias_and_absolute_prefix_only() {
        let root = Root::new();
        let extra = Root::new();
        let outside = Root::new();
        std::fs::write(root.0.join("main.txt"), "main").unwrap();
        std::fs::create_dir(extra.0.join("sub")).unwrap();
        std::fs::write(extra.0.join("notes.txt"), "extra notes").unwrap();
        std::fs::write(extra.0.join("sub/deep.txt"), "deep").unwrap();
        std::fs::write(outside.0.join("secret"), "SECRET").unwrap();
        symlink(outside.0.join("secret"), extra.0.join("link")).unwrap();
        symlink(&outside.0, extra.0.join("escape")).unwrap();
        std::fs::hard_link(outside.0.join("secret"), extra.0.join("hard")).unwrap();
        let (tools, alias) = added(&root, &extra, true);
        let at = |name: &str| format!("@{alias}/{name}");
        assert_eq!(tools.root_path(), root.0.canonicalize().unwrap());
        assert_eq!(
            tools.extra_dirs(),
            vec![(alias.clone(), extra.0.canonicalize().unwrap())]
        );
        assert_eq!(read(&tools, at("notes.txt")).await.unwrap(), "1: extra notes\n");
        assert_eq!(read(&tools, at("sub/deep.txt")).await.unwrap(), "1: deep\n");
        assert_eq!(read(&tools, at("./sub/deep.txt")).await.unwrap(), "1: deep\n");
        assert_eq!(
            read(
                &tools,
                extra
                    .0
                    .join("sub/deep.txt")
                    .canonicalize()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned()
            )
            .await
            .unwrap(),
            "1: deep\n"
        );
        for path in [
            at("../secret"),
            at("sub/../../secret"),
            at("./sub/../sub/deep.txt"),
            "@nope/notes.txt".to_owned(),
            "@".to_owned(),
            outside.0.join("secret").to_str().unwrap().to_owned(),
            format!("{}/notes.txt", outside.0.canonicalize().unwrap().display()),
            root.0
                .join("main.txt")
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
        ] {
            let error = read(&tools, path.clone()).await.unwrap_err();
            assert!(
                matches!(
                    error.to_string().as_str(),
                    "未知工作区别名" | "path must be relative and cannot traverse parents"
                ) || error.to_string().contains("does not exist"),
                "{path}: {error}"
            );
            assert!(!error.to_string().contains("SECRET"), "{path}");
        }
        for path in [at("link"), at("hard"), at("escape/secret"), at("link/")] {
            assert!(read(&tools, path.clone()).await.is_err(), "{path}");
        }
        assert_eq!(
            std::fs::read_to_string(outside.0.join("secret")).unwrap(),
            "SECRET"
        );
        assert_eq!(
            call(&tools, "list_dir", json!({"path": at(".")}))
                .await
                .unwrap(),
            list(&["escape", "hard", "link", "notes.txt", "sub"])
        );
        assert_eq!(
            call(&tools, "list_dir", json!({"path": format!("@{alias}")}))
                .await
                .unwrap(),
            list(&["escape", "hard", "link", "notes.txt", "sub"])
        );
        assert_eq!(
            call(&tools, "list_dir", json!({"path": at("sub/.")}))
                .await
                .unwrap(),
            list(&["deep.txt"])
        );
        assert!(
            call(&tools, "list_dir", json!({"path": at("escape")}))
                .await
                .is_err()
        );
        assert!(
            call(&tools, "list_dir", json!({"path": at("link")}))
                .await
                .is_err()
        );
        assert_eq!(
            grep(&tools, json!({"query":"deep", "path": at("sub")})).await,
            format!("@{alias}/sub/deep.txt:1: deep\n")
        );
        assert_eq!(
            grep(&tools, json!({"query":"extra", "path": at("notes.txt")})).await,
            format!("@{alias}/notes.txt:1: extra notes\n")
        );
        let absolute = extra.0.join("sub").canonicalize().unwrap();
        assert_eq!(
            grep(&tools, json!({"query":"deep", "path": absolute})).await,
            format!("{}{}deep.txt:1: deep\n", absolute.display(), '/')
        );
        assert_eq!(grep(&tools, json!({"query":"deep"})).await, "No matches.");
        assert_eq!(
            call(
                &tools,
                "grep_search",
                json!({"query":"deep", "path":"@nope"})
            )
            .await
            .unwrap_err()
            .to_string(),
            "未知工作区别名"
        );
        assert_eq!(find(&tools, "notes").await, list(&[]));
        assert_eq!(find(&tools, "main").await, list(&["main.txt"]));
        assert!(tools.completions("notes").is_empty());
        assert_eq!(tools.completions("main"), vec!["main.txt".to_owned()]);

        call(
            &tools,
            "write_file",
            json!({"path": at("new/dir/file.txt"), "content":"written"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(extra.0.join("new/dir/file.txt")).unwrap(),
            "written"
        );
        assert_eq!(
            call(
                &tools,
                "edit_file",
                json!({"path": at("notes.txt"), "target":"extra", "replacement":"EDITED"})
            )
            .await
            .unwrap(),
            "File edited."
        );
        assert_eq!(
            std::fs::read_to_string(extra.0.join("notes.txt")).unwrap(),
            "EDITED notes"
        );
        for path in [at("escape/secret"), at("link"), at("hard"), at("../x")] {
            assert!(
                call(&tools, "write_file", json!({"path": path, "content":"x"}))
                    .await
                    .is_err(),
                "{path}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(outside.0.join("secret")).unwrap(),
            "SECRET"
        );
        assert_eq!(std::fs::read_dir(&outside.0).unwrap().count(), 1);

        let (ro, alias) = added(&root, &extra, false);
        for (name, args) in [
            (
                "write_file",
                json!({"path": format!("@{alias}/ro.txt"), "content":"x"}),
            ),
            (
                "edit_file",
                json!({"path": format!("@{alias}/notes.txt"), "target":"a", "replacement":"b"}),
            ),
        ] {
            let error = call(&ro, name, args).await.unwrap_err();
            assert!(error.to_string().contains("permission"), "{error}");
        }
        assert!(!extra.0.join("ro.txt").exists());
        assert_eq!(
            read(&ro, format!("@{alias}/notes.txt")).await.unwrap(),
            "1: EDITED notes\n"
        );
        assert!(
            call(&ro, "list_dir", json!({"path": format!("@{alias}/link")}))
                .await
                .is_err()
        );
    }

    #[test]
    fn with_dir_rejects_links_files_duplicates_and_alias_conflicts() {
        let root = Root::new();
        let file = Root::new();
        std::fs::write(file.0.join("f"), "x").unwrap();
        symlink(&file.0, root.0.join("dirlink")).unwrap();
        symlink(file.0.join("f"), root.0.join("filelink")).unwrap();
        let tools = root.tools(false, false);
        for (path, expected) in [
            (root.0.join("dirlink"), "附加目录不能是符号链接"),
            (root.0.join("filelink"), "附加目录不能是符号链接"),
            (file.0.join("f"), "附加目录不存在或不是目录"),
            (root.0.join("missing"), "附加目录不存在或不是目录"),
            (root.0.clone(), "目录已在工作区中"),
        ] {
            assert_eq!(
                tools.clone().with_dir(&path).unwrap_err().to_string(),
                expected,
                "{}",
                path.display()
            );
        }
        assert!(tools.extra_dirs().is_empty());
        std::fs::create_dir_all(root.0.join("x/same")).unwrap();
        std::fs::create_dir_all(root.0.join("y/same")).unwrap();
        let tools = tools.with_dir(&root.0.join("x/same")).unwrap();
        assert_eq!(tools.extra_dirs().len(), 1);
        for path in [root.0.join("x/same"), root.0.join("x/./same")] {
            assert_eq!(
                tools.clone().with_dir(&path).unwrap_err().to_string(),
                "目录已在工作区中",
                "{}",
                path.display()
            );
        }
        assert_eq!(
            tools
                .clone()
                .with_dir(&root.0.join("y/same"))
                .unwrap_err()
                .to_string(),
            "工作区别名冲突：@same"
        );
        assert_eq!(tools.extra_dirs().len(), 1);
        let two = tools.with_dir(&root.0.join("y")).unwrap();
        assert_eq!(two.extra_dirs().len(), 2);
        assert_eq!(two.root_path(), root.0.canonicalize().unwrap());
    }

    #[tokio::test]
    async fn shell_drains_output_past_limit_without_killing_child() {
        let root = Root::new();
        let tools = root.tools(true, true);
        let cmd = "printf 'HEAD_MARKER\\n'; i=0; while [ $i -lt 2500 ]; do printf '0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ01234567890123456789\\n'; i=$((i+1)); done; printf 'TAIL_MARKER\\n'; touch completed.txt";
        let raw = call(&tools, "shell", json!({"command": cmd, "timeout_secs": 15}))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["status"], 0, "{raw}");
        let stdout = parsed["stdout"].as_str().unwrap();
        assert!(stdout.starts_with("HEAD_MARKER\n"), "{stdout}");
        assert!(stdout.contains("output truncated:"), "{stdout}");
        assert!(stdout.ends_with("TAIL_MARKER\n"), "{stdout}");
        assert!(
            root.0.join("completed.txt").exists(),
            "child must run to completion without SIGPIPE"
        );

        let err_cmd = "printf 'ERR_HEAD\\n' >&2; i=0; while [ $i -lt 2000 ]; do printf 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\\n' >&2; i=$((i+1)); done; printf 'ERR_TAIL\\n' >&2; exit 7";
        let raw_err = call(
            &tools,
            "shell",
            json!({"command": err_cmd, "timeout_secs": 15}),
        )
        .await
        .unwrap();
        let parsed_err: Value = serde_json::from_str(&raw_err).unwrap();
        assert_eq!(parsed_err["status"], 7, "{raw_err}");
        let stderr = parsed_err["stderr"].as_str().unwrap();
        assert!(stderr.starts_with("ERR_HEAD\n"));
        assert!(stderr.contains("output truncated:"));
        assert!(stderr.ends_with("ERR_TAIL\n"));
    }

    #[tokio::test]
    async fn community_skill_files_cannot_be_created_or_overwritten() {
        let (workspace, home) = (Root::new(), Root::new());
        let dirs: Vec<_> = [".lyon", ".agents", ".claude", ".codex"].map(|dir| home.0.join(dir).join("skills")).into();
        for dir in &dirs {
            std::fs::create_dir_all(dir.join("demo")).unwrap();
            std::fs::write(dir.join("demo/SKILL.md"), "original").unwrap();
        }
        let tools = workspace.tools(true, false).with_skills_roots(dirs.clone());
        for dir in dirs {
            let path = dir.join("demo/SKILL.md");
            assert!(call(&tools, "read_file", json!({"path": path})).await.unwrap().contains("original"));
            for file in [&path, &dir.join("demo/new")] {
                assert!(call(&tools, "write_file", json!({"path":file, "content":"x"})).await.is_err());
            }
            assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
            assert!(!dir.join("demo/new").exists());
        }
    }

    #[tokio::test]
    async fn read_file_allows_multiple_global_skills_roots_readonly() {
        let root = Root::new();
        let codex = Root::new();
        let agents = Root::new();
        std::fs::create_dir_all(codex.0.join("alpha")).unwrap();
        std::fs::write(codex.0.join("alpha/SKILL.md"), "codex skill content").unwrap();
        std::fs::create_dir_all(agents.0.join("beta")).unwrap();
        std::fs::write(agents.0.join("beta/SKILL.md"), "agents skill content").unwrap();

        let tools = root
            .tools(true, false)
            .with_skills_roots(vec![codex.0.clone(), agents.0.clone()]);

        let codex_file = codex.0.canonicalize().unwrap().join("alpha/SKILL.md");
        let agents_file = agents.0.canonicalize().unwrap().join("beta/SKILL.md");
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path": codex_file.to_str().unwrap()})
            )
            .await
            .unwrap(),
            "1: codex skill content\n"
        );
        assert_eq!(
            call(
                &tools,
                "read_file",
                json!({"path": agents_file.to_str().unwrap()})
            )
            .await
            .unwrap(),
            "1: agents skill content\n"
        );
        // Global skills roots must remain read-only.
        assert!(
            call(
                &tools,
                "write_file",
                json!({"path": codex_file.to_str().unwrap(), "content": "nope"})
            )
            .await
            .is_err()
        );
        assert!(
            call(
                &tools,
                "edit_file",
                json!({"path": agents_file.to_str().unwrap(), "target": "agents", "replacement": "hacked"})
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn r64_overwriting_a_file_over_the_write_limit_is_refused_before_any_change() -> crate::Result<()> {
        let root = Root::new();
        let tools = root.tools(true, false);
        let big = vec![b'z'; WRITE_LIMIT + 1];
        std::fs::write(root.0.join("big.txt"), &big).unwrap();
        let error = tools
            .call_recording(
                "write_file",
                &json!({"path":"big.txt","content":"replacement"}).to_string(),
            )
            .await
            .expect_err("the overwrite must be refused");
        assert!(
            error.to_string().contains("refusing to overwrite existing file larger than 1 MiB"),
            "{error}"
        );
        // Nothing was written and no change record was produced that could undo to nothing.
        assert_eq!(std::fs::read(root.0.join("big.txt")).unwrap(), big);
        assert!(!root.0.join("big.txt").to_string_lossy().contains("replacement"));

        // A file exactly at the limit is still overwritten, with its full preimage recorded.
        let edge = vec![b'e'; WRITE_LIMIT];
        std::fs::write(root.0.join("edge.txt"), &edge).unwrap();
        let (out, changes) = tools
            .call_recording(
                "write_file",
                &json!({"path":"edge.txt","content":"small"}).to_string(),
            )
            .await?;
        assert_eq!(out, "File written.");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].before.as_deref(), Some(edge.as_slice()));
        assert_eq!(changes[0].after.as_deref(), Some(b"small".as_slice()));

        // office_create shares the path: an existing oversized target is never clobbered.
        std::fs::write(root.0.join("sheet.xlsx"), &big).unwrap();
        let error = tools
            .call(
                "office_create",
                &json!({"path":"sheet.xlsx","format":"xlsx","sheets":[{"name":"S","rows":[["a"]]}]}).to_string(),
            )
            .await
            .expect_err("the overwrite must be refused");
        assert!(error.to_string().contains("refusing to overwrite"), "{error}");
        assert_eq!(std::fs::read(root.0.join("sheet.xlsx")).unwrap(), big);
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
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
}

fn ambiguous_bom(index: usize, target: &str) -> String {
    let snippet: String = crate::store::redact_output(target).chars().take(60).collect();
    format!(
        "edit {}: target {snippet:?} is ambiguous: it could be the first line's copied file BOM or a literal U+FEFF line; pass start_line/end_line with replacement or give a longer target",
        index + 1
    )
}

/// A BOM the caller copied from `read_file` is the file's own marker only at byte zero;
/// a literal U+FEFF later in the file is content and matches or inserts as is.
fn without_copied_bom(text: &str, bom: bool, at_start: bool) -> &str {
    match bom && at_start {
        true => text.strip_prefix('\u{feff}').unwrap_or(text),
        false => text,
    }
}

/// `replacement` with its LF line endings turned into the CRLF a CRLF `content` uses;
/// a bare `\n` would otherwise leave the file with mixed endings.
fn with_file_newlines<'a>(content: &str, replacement: &'a str) -> std::borrow::Cow<'a, str> {
    match content.contains("\r\n") && replacement.contains('\n') {
        true => std::borrow::Cow::Owned(
            replacement
                .replace("\r\n", "\n")
                .replace('\n', "\r\n"),
        ),
        false => std::borrow::Cow::Borrowed(replacement),
    }
}

/// The `edit_file` error for a target that is not found exactly once: how many there
/// are, and either where the occurrences start (so a line range can name one) or the
/// closest passages in the file with their line numbers.
fn no_match(content: &str, index: usize, target: &str, first: Option<usize>) -> String {
    // A file that spells the target with other spacing more than once is ambiguous,
    // not missing it: the tolerant spellings are the occurrences, never "0 times".
    let tolerant_lines = match first {
        None => patch::tolerant_match_lines(content, target, 9),
        Some(_) => Vec::new(),
    };
    let found = if first.is_some() || tolerant_lines.len() >= 2 {
        "at least 2"
    } else {
        "0"
    };
    let first_line = target.lines().next().unwrap_or("");
    let snippet: String = crate::store::redact_output(first_line).chars().take(60).collect();
    let message = format!(
        "edit {}: target {snippet:?} found {found} times, expected exactly 1",
        index + 1
    );
    if first.is_none() && tolerant_lines.len() >= 2 {
        let shown = tolerant_lines.len().min(8);
        let listed = tolerant_lines[..shown]
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let more = if tolerant_lines.len() > shown { ", ..." } else { "" };
        return format!(
            "{message} (after whitespace normalization); occurrences start at lines {listed}{more} — pass start_line/end_line with replacement to edit the one you mean"
        );
    }
    if let Some(first) = first {
        let mut numbers = Vec::new();
        let mut line = 1 + content[..first].matches('\n').count();
        let mut offset = first;
        while numbers.len() < 8 {
            numbers.push(line);
            let Some(next) = content[offset + target.len()..].find(target) else {
                break;
            };
            let from = offset;
            offset += target.len() + next;
            line += content[from..offset].matches('\n').count();
        }
        let more = if content[offset + target.len()..].contains(target) {
            ", ..."
        } else {
            ""
        };
        let listed = numbers
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "{message}; occurrences start at lines {listed}{more} — pass start_line/end_line with replacement to edit the one you mean"
        );
    }
    let lines: Vec<&str> = content.lines().collect();
    let wanted: Vec<&str> = target.lines().collect();
    match patch::closest_passages(&lines, 1, &wanted) {
        Some(passages) => format!("{message}; closest passages:\n{}", crate::store::redact_output(&passages)),
        None => format!("{message}; no similar passage found, call read_file for the lines you mean"),
    }
}

/// Replaces the whole lines `start..=end` (1-based) of `content` with `replacement`,
/// which takes the place of those lines: a missing final newline is added, and a file
/// with CRLF endings keeps them. With `target`, the range must hold exactly that text
/// (a final newline may be left out) before anything changes.
fn edit_lines(
    content: &mut String,
    start: u64,
    end: u64,
    target: Option<&str>,
    replacement: &str,
) -> crate::Result<String> {
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut position = 0;
    for line in content.split_inclusive('\n') {
        lines.push((position, position + line.len()));
        position += line.len();
    }
    let total = lines.len() as u64;
    if start > total || end > total {
        return Err(format!(
            "edit_file: lines {start}-{end} are past the end of the file ({total} line(s))"
        )
        .into());
    }
    let (from, to) = (lines[start as usize - 1].0, lines[end as usize - 1].1);
    let range = &content[from..to];
    if let Some(target) = target
        && !target.lines().eq(range.lines())
    {
        let shown: String = crate::store::redact_output(range).chars().take(80).collect();
        let hint = no_match(content, 0, target, None);
        return Err(format!(
            "edit_file: lines {start}-{end} do not match target; the range holds {shown:?}; {hint}"
        )
        .into());
    }
    let newline = match range.ends_with(['\r', '\n']) {
        true if range.ends_with("\r\n") => "\r\n",
        true => "\n",
        false => "",
    };
    let mut text = replacement.to_owned();
    if content.contains("\r\n") {
        text = text.replace("\r\n", "\n").replace("\n", "\r\n");
    }
    if !newline.is_empty() && !text.is_empty() && !text.ends_with('\n') {
        text.push_str(newline);
    }
    content.replace_range(from..to, &text);
    Ok(match start == end {
        true => format!("File edited. Line {start} replaced."),
        false => format!("File edited. Lines {start}-{end} replaced."),
    })
}
