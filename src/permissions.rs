pub mod rules;

use crate::sandbox::SandboxPolicy;
use crate::{
    Result,
    platform::{self, Refusal},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    io::Read,
    path::{Path, PathBuf},
};

/// The most a permissions file may hold.
const LIMIT: usize = 64 * 1024;

/// What one class of tools may do: run, run once the user approved it, or never run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Allow,
    Ask,
    Deny,
}

impl Level {
    /// The next level of the cycle allow → ask → deny → allow.
    pub fn next(self) -> Self {
        match self {
            Self::Allow => Self::Ask,
            Self::Ask => Self::Deny,
            Self::Deny => Self::Allow,
        }
    }

    /// The previous level of the cycle.
    pub fn prev(self) -> Self {
        match self {
            Self::Allow => Self::Deny,
            Self::Ask => Self::Allow,
            Self::Deny => Self::Ask,
        }
    }

    /// The level as a permissions file spells it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "allow" => Self::Allow,
            "ask" => Self::Ask,
            "deny" => Self::Deny,
            _ => return None,
        })
    }
}

/// Whether a session may change things or only plans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Plan,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Plan => "plan",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "auto" => Self::Auto,
            "plan" => Self::Plan,
            _ => return None,
        })
    }
}

pub(crate) mod autosafe;

pub const MODE_HINT: &str = "/permissions mode [plan|read-only|auto|autosafe|full-access|reset]";

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Preset {
    Plan,
    ReadOnly,
    Auto,
    #[value(name = "autosafe")]
    AutoSafe,
    FullAccess,
    Reset,
}

impl Preset {
    pub fn policy(self, mut base: Permissions, workspace: &Path, cli: &Change) -> Result<Permissions> {
        if self == Self::Reset {
            return Ok(base);
        }
        let global = global_change(global_path().ok())?;
        let project = read(&project_path(workspace))?;
        if self == Self::FullAccess && base.sandbox != SandboxPolicy::ReadOnly {
            base.sandbox = SandboxPolicy::Off;
        }
        for layer in [&global, &project, cli] {
            base = base.under_global(layer);
        }
        base.autosafe = self == Self::AutoSafe;
        match self {
            Self::Plan => base.mode = Mode::Plan,
            Self::ReadOnly => {
                base.sandbox = SandboxPolicy::ReadOnly;
                base.write = Level::Deny;
                base.shell = Level::Deny;
            }
            Self::Auto | Self::AutoSafe | Self::FullAccess if base.effective_sandbox() != SandboxPolicy::ReadOnly => {
                if matches!(self, Self::Auto | Self::AutoSafe) {
                    base.sandbox = SandboxPolicy::WorkspaceWrite;
                }
                let approve = |level: &mut Level| {
                    if *level == Level::Ask {
                        *level = Level::Allow;
                    }
                };
                approve(&mut base.read);
                approve(&mut base.write);
                approve(&mut base.shell);
                if self != Self::Auto {
                    approve(&mut base.web);
                    approve(&mut base.mcp);
                }
            }
            _ => (),
        }
        Ok(base)
    }
}

/// The effective permissions of a session: the mode and a level per class of tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permissions {
    pub autosafe: bool,
    pub mode: Mode,
    pub sandbox: SandboxPolicy,
    pub read: Level,
    pub write: Level,
    pub shell: Level,
    pub web: Level,
    pub mcp: Level,
}

impl Default for Permissions {
    /// Reads run; everything else waits for the user.
    fn default() -> Self {
        Self {
            autosafe: false,
            mode: Mode::Auto,
            sandbox: SandboxPolicy::WorkspaceWrite,
            read: Level::Allow,
            write: Level::Ask,
            shell: Level::Ask,
            web: Level::Ask,
            mcp: Level::Ask,
        }
    }
}

impl Permissions {
    pub fn restrict(&mut self, base: Self) {
        self.autosafe |= base.autosafe;
        if base.mode == Mode::Plan {
            self.mode = Mode::Plan;
        }
        self.read = self.read.max(base.read);
        self.write = self.write.max(base.write);
        self.shell = self.shell.max(base.shell);
        self.web = self.web.max(base.web);
        self.mcp = self.mcp.max(base.mcp);
        self.sandbox = self.sandbox.max(base.sandbox);
    }

    pub fn cap(mut self, ceiling: &Change) -> Self {
        let ceiling = self.apply(ceiling);
        self.restrict(ceiling);
        self
    }

    pub fn effective_sandbox(self) -> SandboxPolicy {
        if self.mode == Mode::Plan {
            SandboxPolicy::ReadOnly
        } else {
            self.sandbox
        }
    }

    /// Project and in-memory edits cannot lift a global deny. Only the CLI may
    /// override it, after this step.
    fn under_global(mut self, global: &Change) -> Self {
        if global.mode == Some(Mode::Plan) {
            self.mode = Mode::Plan;
        }
        if let Some(minimum) = global.sandbox {
            self.sandbox = self.sandbox.max(minimum);
        }
        for (level, policy) in [
            (&mut self.read, global.read),
            (&mut self.write, global.write),
            (&mut self.shell, global.shell),
            (&mut self.web, global.web),
            (&mut self.mcp, global.mcp),
        ] {
            if policy == Some(Level::Deny) {
                *level = Level::Deny;
            }
        }
        self
    }

    pub fn for_panel(self) -> Result<Self> {
        Ok(self.under_global(&global_change(global_path().ok())?))
    }

    /// These permissions with every field `change` sets replaced.
    pub fn apply(self, change: &Change) -> Self {
        Self {
            autosafe: self.autosafe,
            mode: change.mode.unwrap_or(self.mode),
            sandbox: change.sandbox.unwrap_or(self.sandbox),
            read: change.read.unwrap_or(self.read),
            write: change.write.unwrap_or(self.write),
            shell: change.shell.unwrap_or(self.shell),
            web: change.web.unwrap_or(self.web),
            mcp: change.mcp.unwrap_or(self.mcp),
        }
    }

    pub(crate) fn json(self) -> Value {
        json!({
            "mode": self.mode.label(),
            "sandbox": self.sandbox.label(),
            "read": self.read.label(),
            "write": self.write.label(),
            "shell": self.shell.label(),
            "web": self.web.label(),
            "mcp": self.mcp.label(),
        })
    }
}

/// The fields of [`Permissions`] a configuration file or the command line sets; every
/// other field stays what the layer below has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub mode: Option<Mode>,
    pub sandbox: Option<SandboxPolicy>,
    pub read: Option<Level>,
    pub write: Option<Level>,
    pub shell: Option<Level>,
    pub web: Option<Level>,
    pub mcp: Option<Level>,
}

impl Change {
    /// Whether no field is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The overlay of a permissions file: an object whose known fields name a mode or a
    /// level; `null` and unknown fields set nothing.
    pub(crate) fn parse(value: Value) -> Result<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| crate::t!("顶层必须是对象"))?;
        let mut change = Self::default();
        for (key, value) in object {
            if !matches!(
                key.as_str(),
                "mode" | "sandbox" | "read" | "write" | "shell" | "web" | "mcp"
            ) || value.is_null()
            {
                continue;
            }
            let text = value
                .as_str()
                .ok_or_else(|| crate::t!("{key} 必须是字符串", key = key))?;
            match key.as_str() {
                "sandbox" => {
                    change.sandbox = Some(match text {
                        "workspace-write" => SandboxPolicy::WorkspaceWrite,
                        "read-only" => SandboxPolicy::ReadOnly,
                        "off" => SandboxPolicy::Off,
                        _ => {
                            return Err(crate::t!(
                                "sandbox 必须是 workspace-write、read-only 或 off"
                            )
                            .into());
                        }
                    });
                }
                "mode" => {
                    change.mode = Some(
                        Mode::parse(text).ok_or_else(|| crate::t!("mode 必须是 auto 或 plan"))?,
                    )
                }
                _ => {
                    let level = Level::parse(text)
                        .ok_or_else(|| crate::t!("{key} 必须是 allow、ask 或 deny", key = key))?;
                    match key.as_str() {
                        "read" => change.read = Some(level),
                        "write" => change.write = Some(level),
                        "shell" => change.shell = Some(level),
                        "web" => change.web = Some(level),
                        _ => change.mcp = Some(level),
                    }
                }
            }
        }
        Ok(change)
    }
}

/// The name of the permissions file, below `.lyon` of a project and below the
/// configuration root.
pub const FILE: &str = "permissions.json";

/// `<workspace>/.lyon/permissions.json`: the project's overlay.
pub fn project_path(workspace: &Path) -> PathBuf {
    workspace.join(".lyon").join(FILE)
}

/// The global overlay below the configuration root; `Err` without a configuration
/// directory.
pub fn global_path() -> Result<PathBuf> {
    platform::config_root().map(|root| root.join(FILE))
}

pub fn global_auto() -> bool {
    let Ok(root) = platform::config_root() else { return false };
    let Ok(Some(file)) = platform::open_config(&root.join("auto-approve")) else { return false };
    let mut data = Vec::new();
    file.take(5).read_to_end(&mut data).is_ok()
        && matches!(data.as_slice(), b"on" | b"on\n" | b"on\r\n")
}

pub fn set_global_auto(enabled: bool) -> Result<()> {
    let path = platform::config_root()?.join("auto-approve");
    platform::atomic_config(&path, if enabled { b"on\n" } else { b"off\n" })
}

pub fn auto_label(enabled: bool) -> &'static str {
    match (crate::i18n::current(), enabled) {
        (crate::i18n::Lang::ZhCn, true) => "全局自动批准：开启 (on)",
        (crate::i18n::Lang::ZhCn, false) => "全局自动批准：关闭 (off)",
        (crate::i18n::Lang::ZhTw, true) => "全域自動核准：開啟 (on)",
        (crate::i18n::Lang::ZhTw, false) => "全域自動核准：關閉 (off)",
        (_, true) => "Global auto-approve: on",
        (_, false) => "Global auto-approve: off",
    }
}

/// The overlay stored at `path`. A missing file, or one only reachable through a link,
/// is an empty overlay; a file that exists but cannot be used is an error.
pub fn read(path: &Path) -> Result<Change> {
    let file = match platform::open_config(path) {
        Ok(file) => file,
        Err(error) if platform::refusal(error.as_ref()) == Some(Refusal::Link) => {
            return Ok(Change::default());
        }
        Err(error) => return Err(invalid(path, &error.to_string())),
    };
    let Some(file) = file else {
        return Ok(Change::default());
    };
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| invalid(path, &error.to_string()))?;
    if bytes.len() > LIMIT {
        return Err(invalid(path, crate::t!("超过 64 KiB")));
    }
    let value: Value =
        crate::platform::config_json(&bytes).ok_or_else(|| invalid(path, crate::t!("不是合法 JSON")))?;
    Change::parse(value).map_err(|reason| invalid(path, &reason.to_string()))
}

/// Stores `permissions` at `path` the way [`read`] accepts it: private to the user and
/// in one rename, never through a link and never over a file with other names. Its
/// caller is the permissions editor.
#[allow(dead_code)]
pub fn write(path: &Path, permissions: &Permissions) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(&permissions.json())?;
    bytes.push(b'\n');
    platform::atomic_config(path, &bytes)
}

/// The permissions of a session in `workspace`: the default under the global file, the
/// project file and the command-line overlay, in that order. Without a configuration
/// directory there is no global layer; a file that exists but is invalid is an error, so
/// a broken configuration never grants anything.
pub fn load(workspace: &Path, cli: &Change) -> Result<Permissions> {
    effective(
        global_path().ok(),
        project_path(workspace),
        cli,
        trusted(workspace)?,
    )
}

fn global_change(path: Option<PathBuf>) -> Result<Change> {
    path.as_deref().map_or_else(|| Ok(Change::default()), read)
}

fn effective(
    global: Option<PathBuf>,
    project: PathBuf,
    cli: &Change,
    trusted: bool,
) -> Result<Permissions> {
    let global = global_change(global)?;
    Ok(resolve_layers(global, read(&project)?, trusted, cli))
}

pub(crate) fn resolve_layers(global: Change, project: Change, trusted: bool, cli: &Change) -> Permissions {
    let base = Permissions::default().apply(&global);
    let mut levels = base.apply(&project);
    if trusted {
        levels = levels.under_global(&global);
    } else {
        // The enum order runs from allow to deny. A checkout cannot relax even defaults.
        levels.restrict(base);
    }
    if base.mode == Mode::Plan {
        levels.mode = Mode::Plan;
    }
    levels.apply(cli)
}

fn trust_set(path: &Path) -> Result<BTreeSet<PathBuf>> {
    let Some(file) = platform::open_config(path)? else {
        return Ok(BTreeSet::new());
    };
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(invalid(path, crate::t!("超过 64 KiB")));
    }
    let roots: BTreeSet<PathBuf> =
        crate::platform::config_json(&bytes).ok_or_else(|| invalid(path, crate::t!("不是合法 JSON")))?;
    if roots.iter().any(|root| !root.is_absolute()) {
        return Err(invalid(path, crate::t!("工作区路径必须是绝对路径")));
    }
    Ok(roots)
}

pub fn trusted(workspace: &Path) -> Result<bool> {
    let Ok(config) = platform::config_root() else {
        return Ok(false);
    };
    let roots = match trust_set(&config.join("trusted.json")) {
        Err(error) if platform::refusal(error.as_ref()) == Some(Refusal::Link) => return Ok(false),
        result => result?,
    };
    Ok(!roots.is_empty() && roots.contains(&workspace.canonicalize()?))
}

/// Validate grants first. A broken policy must never block revocation.
pub fn set_trust(workspace: &Path, allow: bool, cli: &Change) -> Result<Permissions> {
    let root = workspace.canonicalize()?;
    let path = platform::config_root()?.join("trusted.json");
    let _guard = platform::config_lock(&path)?;
    let mut roots = trust_set(&path)?;
    let policy = || effective(Some(global_path()?), project_path(&root), cli, allow);
    let grant = allow.then(policy).transpose()?;
    let changed = if allow {
        roots.insert(root.clone())
    } else {
        roots.remove(&root)
    };
    if changed {
        let mut bytes = serde_json::to_vec_pretty(&roots)?;
        bytes.push(b'\n');
        if bytes.len() > LIMIT {
            return Err(invalid(&path, crate::t!("超过 64 KiB")));
        }
        platform::atomic_config(&path, &bytes)?;
    }
    grant.map_or_else(policy, Ok)
}

fn invalid(path: &Path, reason: &str) -> Box<dyn std::error::Error + Send + Sync> {
    let path = platform::display_path(path);
    crate::i18n::render("权限配置 {} 无效：{}", &[&path, &reason], &[]).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fold(global: Option<PathBuf>, project: PathBuf, cli: &Change) -> Result<Permissions> {
        effective(global, project, cli, true)
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lyon-permissions-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn file(path: &Path, text: impl AsRef<[u8]>) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        path.to_path_buf()
    }

    #[test]
    fn exact_rules_serialize_concurrent_changes_and_reject_stale_edits() {
        let dir = Dir::new("rules");
        let root = Some(dir.0.as_path());
        std::thread::scope(|scope| {
            for i in 0..8 {
                scope.spawn(move || rules::change(root, Level::Ask, None, Some(&format!("command(echo {i})"))).unwrap());
            }
        });
        assert_eq!(rules::list(root, Level::Ask).unwrap().len(), 8);
        let old = Some("command(echo 0)");
        rules::change(root, Level::Ask, old, Some("read_file(./src/main.rs)")).unwrap();
        assert!(rules::change(root, Level::Ask, old, None).is_err());
        rules::change(root, Level::Ask, Some("read_file(src/main.rs)"), None).unwrap();
        assert_eq!(rules::list(root, Level::Ask).unwrap().len(), 7);
        assert!(!project_path(&dir.0).exists());
    }

    #[test]
    fn exact_rules_reject_sensitive_and_ambiguous_targets() {
        for command in [r#"bash -o pipefail -c 'pwd; find . -maxdepth 4 -type f -printf "%T@ %p\n" | sort -r | sed -n "1,20p"'"#, "find . -print", "find . -print0"] {
            let args = json!({"command":command}).to_string();
            assert_eq!(rules::target("shell", &args), Some(format!("command({command})")));
        }
        assert_eq!(rules::target("shell", r#"{"command":"git status -sb"}"#).as_deref(), Some("command(git status -sb)"));
        assert_eq!(rules::target("write_file", r#"{"path":"./a","content":"secret"}"#).as_deref(), Some("write_file(a)"));
        assert_eq!(rules::target("mcp__srv__tool", r#"{"token":"secret"}"#).as_deref(), Some("mcp(mcp__srv__tool)"));
        assert_eq!(rules::target("web_fetch", r#"{"url":"https://example.org/doc"}"#).as_deref(), Some("web_fetch(https://example.org/doc)"));
        for command in ["echo sk-proj-123", "curl -u me:pw host", "mysql -pabc", "mysql -p abc", "ls *", "echo ok\nwhoami", "TOKEN=abc run"] {
            assert_eq!(rules::target("shell", &json!({"command":command}).to_string()), None);
        }
        for url in ["https://example.org/?a=1", "https://a:b@example.org/", "https://example.org/#x"] {
            assert_eq!(rules::target("web_fetch", &json!({"url":url}).to_string()), None);
        }
        let dir = Dir::new("invalid-rules");
        for rule in ["shell(*)", "command(curl --token abc)", "read_file(../x)", "mcp(mcp__x__*)"] {
            assert!(rules::change(Some(&dir.0), Level::Allow, None, Some(rule)).is_err());
        }
    }

    #[test]
    fn default_reads_freely_asks_for_the_rest_and_levels_cycle() {
        assert_eq!(
            Permissions::default(),
            Permissions {
                autosafe: false,
                mode: Mode::Auto,
                sandbox: SandboxPolicy::WorkspaceWrite,
                read: Level::Allow,
                write: Level::Ask,
                shell: Level::Ask,
                web: Level::Ask,
                mcp: Level::Ask,
            }
        );
        for (level, next, prev) in [
            (Level::Allow, Level::Ask, Level::Deny),
            (Level::Ask, Level::Deny, Level::Allow),
            (Level::Deny, Level::Allow, Level::Ask),
        ] {
            assert_eq!(level.next(), next);
            assert_eq!(level.prev(), prev);
            assert_eq!(level.next().prev(), level);
        }
        assert_eq!(
            [
                Level::Allow.label(),
                Level::Ask.label(),
                Level::Deny.label()
            ],
            ["allow", "ask", "deny"]
        );
    }

    #[test]
    fn permissions_and_trust_load_utf8_bom() {
        let dir = Dir::new("bom");
        let path = file(&dir.0.join(FILE), "\u{FEFF}{\"write\":\"deny\"}");
        assert_eq!(read(&path).unwrap().write, Some(Level::Deny));
        file(&path, b"{\"write\":\"\xff\"}");
        assert!(read(&path).is_err());
        let roots = serde_json::json!([dir.0]);
        let trust = file(&dir.0.join("trust.json"), format!("\u{FEFF}{roots}"));
        assert!(trust_set(&trust).unwrap().contains(&dir.0));
    }

    #[test]
    fn write_then_read_returns_every_field_and_a_partial_file_only_its_own() {
        let dir = Dir::new("round-trip");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // An existing directory is not Lyon's to close: start it open so the test
            // proves it keeps the mode it already had.
            std::fs::set_permissions(&dir.0, PermissionsExt::from_mode(0o755)).unwrap();
        }
        let path = dir.0.join(FILE);
        let full = Permissions {
            autosafe: false,
            mode: Mode::Plan,
            sandbox: SandboxPolicy::WorkspaceWrite,
            read: Level::Deny,
            write: Level::Allow,
            shell: Level::Deny,
            web: Level::Allow,
            mcp: Level::Deny,
        };
        write(&path, &full).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "{\n  \"mcp\": \"deny\",\n  \"mode\": \"plan\",\n  \"read\": \"deny\",\n  \"sandbox\": \"workspace-write\",\n  \"shell\": \"deny\",\n  \"web\": \"allow\",\n  \"write\": \"allow\"\n}\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            // The parent already existed before the write: only a directory Lyon
            // creates itself is closed.
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
        let change = Change {
            mode: Some(Mode::Plan),
            sandbox: Some(SandboxPolicy::WorkspaceWrite),
            read: Some(Level::Deny),
            write: Some(Level::Allow),
            shell: Some(Level::Deny),
            web: Some(Level::Allow),
            mcp: Some(Level::Deny),
        };
        assert_eq!(read(&path).unwrap(), change);
        assert_eq!(Permissions::default().apply(&change), full);

        std::fs::write(
            &path,
            b"{\"write\": \"deny\", \"web\": null, \"unknown\": [1, 2]}",
        )
        .unwrap();
        let partial = read(&path).unwrap();
        assert_eq!(
            partial,
            Change {
                write: Some(Level::Deny),
                ..Change::default()
            }
        );
        assert!(!partial.is_empty() && Change::default().is_empty());
        assert_eq!(
            Permissions::default().apply(&partial),
            Permissions {
                write: Level::Deny,
                ..Permissions::default()
            }
        );
        assert_eq!(read(&dir.0.join("absent.json")).unwrap(), Change::default());
    }

    #[test]
    fn untrusted_projects_only_tighten_each_field() -> Result<()> {
        let dir = Dir::new("untrusted");
        let global = file(
            &dir.0.join(FILE),
            r#"{"mode":"plan","read":"ask","mcp":"deny","web":"allow"}"#,
        );
        let project = file(
            &project_path(&dir.0),
            r#"{"mode":"auto","sandbox":"off","read":"allow","write":"allow","shell":"deny","web":"ask","mcp":"allow"}"#,
        );
        let levels = effective(
            Some(global.clone()),
            project.clone(),
            &Change::default(),
            false,
        )?;
        assert_eq!(
            levels,
            Permissions {
                mode: Mode::Plan,
                read: Level::Ask,
                shell: Level::Deny,
                mcp: Level::Deny,
                ..Permissions::default()
            }
        );
        let trusted = effective(Some(global), project, &Change::default(), true)?;
        assert_eq!(
            trusted,
            Permissions {
                mode: Mode::Plan,
                sandbox: SandboxPolicy::Off,
                write: Level::Allow,
                shell: Level::Deny,
                mcp: Level::Deny,
                ..Permissions::default()
            }
        );
        Ok(())
    }

    #[test]
    fn restrict_keeps_a_plan_from_either_side() {
        let plan = Permissions {
            mode: Mode::Plan,
            ..Permissions::default()
        };
        let mut auto = Permissions::default();
        auto.restrict(plan);
        assert_eq!(auto.mode, Mode::Plan, "a planning base makes the result plan");
        let mut planning = plan;
        planning.restrict(Permissions::default());
        assert_eq!(planning, plan, "a planning self stays plan under an auto base");
    }

    #[test]
    fn cap_takes_the_stricter_field_and_lifts_nothing() {
        use SandboxPolicy::*;
        let parent = Permissions {
            autosafe: false,
            mode: Mode::Auto,
            sandbox: Off,
            read: Level::Allow,
            write: Level::Ask,
            shell: Level::Ask,
            web: Level::Ask,
            mcp: Level::Ask,
        };
        let capped = parent.cap(&Change {
            mode: Some(Mode::Plan),
            sandbox: Some(ReadOnly),
            read: Some(Level::Deny),
            write: Some(Level::Allow),
            shell: Some(Level::Allow),
            web: Some(Level::Deny),
            mcp: None,
        });
        assert_eq!(
            capped,
            Permissions {
                autosafe: false,
                mode: Mode::Plan,
                sandbox: ReadOnly,
                read: Level::Deny,
                write: Level::Ask,
                shell: Level::Ask,
                web: Level::Deny,
                mcp: Level::Ask,
            },
            "the stricter of each field; an unset field and a looser ceiling change nothing"
        );
        assert_eq!(capped.effective_sandbox(), ReadOnly);
        let plan = Permissions {
            mode: Mode::Plan,
            ..Permissions::default()
        };
        assert_eq!(
            plan.cap(&Change {
                mode: Some(Mode::Auto),
                sandbox: Some(Off),
                ..Change::default()
            }),
            plan,
            "a plan session stays plan and read-only under an auto ceiling"
        );
        assert_eq!(
            parent.cap(&Change::default()),
            parent,
            "an empty ceiling is no ceiling"
        );
        let once = parent.cap(&Change {
            read: Some(Level::Deny),
            ..Change::default()
        });
        assert_eq!(
            once.cap(&Change {
                read: Some(Level::Allow),
                ..Change::default()
            }),
            once,
            "caps compose: a later, looser ceiling lifts nothing"
        );
    }

    #[test]
    fn cap_never_loosens_a_field_under_any_ceiling() {
        use SandboxPolicy::*;
        for (base, ceiling, expected) in [
            (Off, WorkspaceWrite, WorkspaceWrite),
            (WorkspaceWrite, Off, WorkspaceWrite),
            (ReadOnly, WorkspaceWrite, ReadOnly),
            (Off, ReadOnly, ReadOnly),
        ] {
            let parent = Permissions { sandbox: base, ..Default::default() };
            assert_eq!(parent.cap(&Change { sandbox: Some(ceiling), ..Default::default() }).sandbox, expected);
        }
        for level in [Level::Allow, Level::Ask, Level::Deny] {
            let parent = Permissions {
                read: level, write: level, shell: level, web: level, mcp: level, ..Default::default()
            };
            for cap in [Level::Allow, Level::Ask, Level::Deny] {
                let ceiling = Change {
                    read: Some(cap), write: Some(cap), shell: Some(cap), web: Some(cap), mcp: Some(cap),
                    ..Default::default()
                };
                let p = parent.cap(&ceiling);
                assert_eq!([p.read, p.write, p.shell, p.web, p.mcp], [level.max(cap); 5]);
                assert_eq!(p.cap(&ceiling), p);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn trust_file_refuses_links_invalid_and_oversize_data() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = Dir::new("trust-links");
        let path = file(&dir.0.join("trusted.json"), "[]");
        let link = dir.0.join("link");
        symlink(&path, &link)?;
        assert!(trust_set(&link).is_err());
        std::fs::hard_link(&path, dir.0.join("hard"))?;
        assert!(trust_set(&path).is_err());
        for data in [
            "{".to_owned(),
            r#"["relative"]"#.to_owned(),
            " ".repeat(LIMIT) + "[]",
        ] {
            assert!(trust_set(&file(&dir.0.join("invalid"), data)).is_err());
        }
        Ok(())
    }

    #[test]
    fn permission_preset_respects_configured_floors() -> Result<()> {
        let dir = Dir::new("preset");
        let cli = Change { sandbox: Some(SandboxPolicy::Off), shell: Some(Level::Allow), ..Default::default() };
        for preset in [Preset::FullAccess, Preset::Auto] {
            file(&project_path(&dir.0), r#"{"sandbox":"workspace-write","shell":"deny"}"#);
            let p = preset.policy(Permissions::default(), &dir.0, &cli)?;
            assert_eq!(p.shell, Level::Deny);
            assert_eq!(p.effective_sandbox(), SandboxPolicy::WorkspaceWrite);
            for policy in [r#"{"mode":"plan"}"#, r#"{"sandbox":"read-only"}"#] {
                file(&project_path(&dir.0), policy);
                let p = preset.policy(Permissions::default(), &dir.0, &cli)?;
                assert_eq!(p.effective_sandbox(), SandboxPolicy::ReadOnly);
                assert_ne!(p.shell, Level::Allow);
            }
        }
        Ok(())
    }

    #[test]
    fn sandbox_layers_only_tighten_global_policy() {
        use SandboxPolicy::*;
        let dir = Dir::new("sandbox");
        for (global, project, expected) in [
            (ReadOnly, Off, ReadOnly),
            (ReadOnly, WorkspaceWrite, ReadOnly),
            (WorkspaceWrite, Off, WorkspaceWrite),
            (WorkspaceWrite, ReadOnly, ReadOnly),
            (Off, Off, Off),
            (Off, WorkspaceWrite, WorkspaceWrite),
        ] {
            let layer = |path: &Path, policy: SandboxPolicy| {
                file(path, json!({"sandbox":policy.label()}).to_string())
            };
            let policy = fold(
                Some(layer(&dir.0.join(FILE), global)),
                layer(&project_path(&dir.0), project),
                &Change::default(),
            )
            .unwrap();
            assert_eq!(policy.effective_sandbox(), expected);
            assert_eq!(
                Permissions {
                    mode: Mode::Plan,
                    ..policy
                }
                .effective_sandbox(),
                ReadOnly
            );
        }
        assert!(Change::parse(json!({"sandbox":"disabled"})).is_err());
    }

    #[test]
    fn global_denies_survive_project_allow_and_ask_for_every_class() {
        let dir = Dir::new("deny");
        let global = file(
            &dir.0.join(FILE),
            r#"{"read":"deny","write":"deny","shell":"deny","web":"deny","mcp":"deny"}"#,
        );
        let project = file(
            &project_path(&dir.0),
            r#"{"read":"ask","write":"allow","shell":"ask","web":"allow","mcp":"allow"}"#,
        );
        let expected = Permissions::default().apply(&read(&global).unwrap());
        assert_eq!(
            fold(Some(global), project, &Change::default()).unwrap(),
            expected
        );
    }

    #[test]
    fn layers_apply_per_field_from_the_global_file_to_the_command_line() {
        let dir = Dir::new("layers");
        let global = file(
            &dir.0.join("global").join(FILE),
            r#"{"mode": "auto", "write": "deny", "web": "allow", "mcp": "deny"}"#,
        );
        let workspace = dir.0.join("project");
        let project = file(
            &project_path(&workspace),
            r#"{"mode": "plan", "write": "allow"}"#,
        );
        let empty = Change::default();
        assert_eq!(
            fold(Some(global.clone()), project.clone(), &empty).unwrap(),
            Permissions {
                autosafe: false,
                mode: Mode::Plan,
                sandbox: SandboxPolicy::WorkspaceWrite,
                read: Level::Allow,
                write: Level::Deny,
                shell: Level::Ask,
                web: Level::Allow,
                mcp: Level::Deny,
            },
            "the project cannot lift a global deny"
        );
        let cli = Change {
            read: Some(Level::Deny),
            write: Some(Level::Allow),
            ..Change::default()
        };
        assert_eq!(
            fold(Some(global.clone()), project.clone(), &cli).unwrap(),
            Permissions {
                read: Level::Deny,
                write: Level::Allow,
                ..fold(Some(global.clone()), project.clone(), &empty).unwrap()
            },
            "the command line wins over every file"
        );
        std::fs::write(&project, r#"{"write": "deny"}"#).unwrap();
        assert_eq!(
            fold(Some(global.clone()), project.clone(), &cli)
                .unwrap()
                .write,
            Level::Allow,
            "the command line lifts a deny both files set"
        );
        assert_eq!(
            fold(
                Some(global.clone()),
                project_path(&dir.0.join("empty")),
                &empty
            )
            .unwrap()
            .write,
            Level::Deny,
            "the global file applies where the project says nothing"
        );
        assert_eq!(
            fold(None, project_path(&dir.0.join("empty")), &empty).unwrap(),
            Permissions::default(),
            "nothing configured leaves the defaults"
        );
        std::fs::write(&project, r#"{"mode": "plan"}"#).unwrap();
        assert_eq!(
            fold(None, project.clone(), &empty).unwrap(),
            Permissions {
                mode: Mode::Plan,
                ..Permissions::default()
            },
            "without a configuration directory there is no global layer and no error"
        );
        let loaded = load(
            &workspace,
            &Change {
                web: Some(Level::Allow),
                ..Change::default()
            },
        )
        .unwrap();
        assert_eq!(
            (loaded.mode, loaded.web),
            (Mode::Plan, Level::Allow),
            "the files below the configuration root do not change what the project and the command line set"
        );

        std::fs::write(&global, b"{\"write\": \"maybe\"}").unwrap();
        let error = fold(Some(global), project_path(&dir.0.join("empty")), &empty)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!(
                "权限配置 {} 无效：write 必须是 allow、ask 或 deny",
                dir.0.join("global").join(FILE).display()
            )
        );
        std::fs::write(&project, b"{").unwrap();
        assert_eq!(
            fold(None, project, &empty).unwrap_err().to_string(),
            format!(
                "权限配置 {} 无效：不是合法 JSON",
                project_path(&workspace).display()
            ),
            "an invalid project file fails closed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn exact_rules_refuse_links_and_never_overwrite_broken_data() {
        let dir = Dir::new("linked-rules");
        let root = Some(dir.0.as_path());
        let change = || rules::change(root, Level::Allow, None, Some("read_file(a)"));
        let path = file(&dir.0.join(".lyon/permission-rules.json"), "{");
        assert!(change().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
        std::fs::remove_file(&path).unwrap();
        let target = file(&dir.0.join("other"), "{}");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(rules::list(root, Level::Allow).is_err());
        assert!(change().is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&target, &path).unwrap();
        assert!(change().is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn links_read_as_absent_and_are_never_replaced() {
        let dir = Dir::new("links");
        let target = file(&dir.0.join("target.json"), r#"{"write": "allow"}"#);
        let path = dir.0.join(FILE);
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(read(&path).unwrap(), Change::default(), "a link is no file");
        assert!(write(&path, &Permissions::default()).is_err());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            r#"{"write": "allow"}"#
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&target, &path).unwrap();
        assert!(read(&path).is_err(), "a file with other names is refused");
        assert!(write(&path, &Permissions::default()).is_err());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            r#"{"write": "allow"}"#
        );
    }

    #[test]
    fn invalid_files_name_their_path() {
        let dir = Dir::new("invalid");
        let path = dir.0.join(FILE);
        for (text, reason) in [
            ("{", "不是合法 JSON"),
            (r#"["allow"]"#, "顶层必须是对象"),
            (r#"{"write": "maybe"}"#, "write 必须是 allow、ask 或 deny"),
            (r#"{"mode": "yolo"}"#, "mode 必须是 auto 或 plan"),
            (r#"{"shell": 3}"#, "shell 必须是字符串"),
            (r#"{"read": "Allow"}"#, "read 必须是 allow、ask 或 deny"),
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(
                read(&path).unwrap_err().to_string(),
                format!("权限配置 {} 无效：{reason}", path.display()),
                "{text}"
            );
        }
        std::fs::create_dir_all(dir.0.join(".lyon")).unwrap();
        assert!(
            read(&dir.0.join(".lyon")).is_err(),
            "a directory is not a configuration"
        );
        std::fs::write(&path, format!("{{\"note\": \"{}\"}}", "x".repeat(LIMIT))).unwrap();
        assert_eq!(
            read(&path).unwrap_err().to_string(),
            format!("权限配置 {} 无效：超过 64 KiB", path.display())
        );
    }

    #[test]
    fn fs_p2_g4_c04_5_global_auto_exact_crlf_rejects_trailing_and_malformed() -> Result<()> {
        if std::env::var_os("LYON_TEST_GLOBAL_AUTO").is_none() {
            let dir = Dir::new("global-auto-config");
            let status = std::process::Command::new(std::env::current_exe()?)
                .arg("fs_p2_g4_c04_5_global_auto_exact_crlf_rejects_trailing_and_malformed")
                .env("LYON_TEST_GLOBAL_AUTO", "1")
                .env("XDG_CONFIG_HOME", &dir.0)
                .env("APPDATA", &dir.0)
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        let path = platform::config_root()?.join("auto-approve");
        for (bytes, expected) in [
            (b"on\r\n".as_slice(), true),
            (b"on\n".as_slice(), true),
            (b"on".as_slice(), true),
            (b"off".as_slice(), false),
            (b"off\n".as_slice(), false),
            (b"on\r".as_slice(), false),
            (b"ON\n".as_slice(), false),
            (b"on \n".as_slice(), false),
            (b" on\n".as_slice(), false),
            (b"onn\n".as_slice(), false),
            (b"on\n\n".as_slice(), false),
            (b"on\nextra".as_slice(), false),
            (b"on\r\nx".as_slice(), false),
            (b"".as_slice(), false),
            (&[0xff, b'o', b'n', b'\n'], false),
        ] {
            file(&path, bytes);
            assert_eq!(global_auto(), expected, "{bytes:?}");
        }
        std::fs::remove_file(&path)?;
        assert!(!global_auto(), "a missing file is off");
        Ok(())
    }

    #[test]
    fn fs_p2_g4_c04_6_autosafe_restores_workspace_sandbox_and_keeps_controls() -> Result<()> {
        if std::env::var_os("LYON_TEST_AUTOSAFE").is_none() {
            let dir = Dir::new("autosafe-config");
            let status = std::process::Command::new(std::env::current_exe()?)
                .arg("fs_p2_g4_c04_6_autosafe_restores_workspace_sandbox_and_keeps_controls")
                .env("LYON_TEST_AUTOSAFE", "1")
                .env("XDG_CONFIG_HOME", &dir.0)
                .env("APPDATA", &dir.0)
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        let dir = Dir::new("autosafe");
        let workspace = dir.0.join("workspace");
        std::fs::create_dir_all(&workspace)?;
        let cli = Change::default();
        let off = Permissions {
            sandbox: SandboxPolicy::Off,
            ..Permissions::default()
        };
        let safe = Preset::AutoSafe.policy(off, &workspace, &cli)?;
        assert!(safe.autosafe);
        assert_eq!(safe.sandbox, SandboxPolicy::WorkspaceWrite);
        assert_eq!(safe.effective_sandbox(), SandboxPolicy::WorkspaceWrite);

        let denied = Permissions {
            sandbox: SandboxPolicy::Off,
            write: Level::Deny,
            shell: Level::Deny,
            ..Permissions::default()
        };
        let safe = Preset::AutoSafe.policy(denied, &workspace, &cli)?;
        assert_eq!(safe.sandbox, SandboxPolicy::WorkspaceWrite);
        assert_eq!(safe.write, Level::Deny);
        assert_eq!(safe.shell, Level::Deny);

        file(
            &project_path(&workspace),
            r#"{"sandbox":"read-only","write":"deny","shell":"deny"}"#,
        );
        let safe = Preset::AutoSafe.policy(off, &workspace, &cli)?;
        assert_eq!(safe.sandbox, SandboxPolicy::ReadOnly);
        assert_eq!(safe.effective_sandbox(), SandboxPolicy::ReadOnly);
        assert_eq!(safe.write, Level::Deny);
        assert_eq!(safe.shell, Level::Deny);

        std::fs::remove_file(project_path(&workspace))?;
        let global = platform::config_root()?.join(FILE);
        file(&global, r#"{"sandbox":"read-only","shell":"deny","mcp":"deny"}"#);
        let safe = Preset::AutoSafe.policy(off, &workspace, &cli)?;
        assert_eq!(safe.effective_sandbox(), SandboxPolicy::ReadOnly);
        assert_eq!(safe.shell, Level::Deny);
        assert_eq!(safe.mcp, Level::Deny);

        file(&global, r#"{"shell":"deny","web":"deny"}"#);
        let safe = Preset::AutoSafe.policy(off, &workspace, &cli)?;
        assert_eq!(safe.sandbox, SandboxPolicy::WorkspaceWrite);
        assert_eq!(safe.shell, Level::Deny);
        assert_eq!(safe.web, Level::Deny);
        assert_eq!(safe.mcp, Level::Allow);

        let plan = Permissions {
            mode: Mode::Plan,
            sandbox: SandboxPolicy::Off,
            shell: Level::Deny,
            ..Permissions::default()
        };
        let safe = Preset::AutoSafe.policy(plan, &workspace, &cli)?;
        assert_eq!(safe.effective_sandbox(), SandboxPolicy::ReadOnly);
        assert_eq!(safe.shell, Level::Deny);
        Ok(())
    }
}
