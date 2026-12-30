//! The graded checks `/doctor` and `--runtime-info` share: one typed list, six ids in a
//! fixed order, each with a status, a one-line summary and, unless it passes, a fix.
//! A check only reads. Nothing here creates, chmods or writes, and nothing here names a
//! credential, an endpoint or a directory: the summary says what kind each is.
use crate::{
    Execution,
    model::Model,
    permissions::{self, Level, Mode, Permissions},
    platform,
    sandbox::SandboxPolicy,
};
use serde::Serialize;
use std::io;
use std::path::Path;

const WORKSPACE: &str = "workspace";
const SANDBOX: &str = "sandbox";
const PERMISSIONS: &str = "permissions";
const AUDIT_STORAGE: &str = "audit_storage";
const MODEL_CONFIG: &str = "model_config";
const DESKTOP_ENV: &str = "desktop_env";

/// The ids, in the order every surface shows them.
#[cfg(test)]
pub(crate) const IDS: [&str; 6] = [
    WORKSPACE,
    SANDBOX,
    PERMISSIONS,
    AUDIT_STORAGE,
    MODEL_CONFIG,
    DESKTOP_ENV,
];

/// Ordered so the worst grade of a list is its maximum. Serialized as the same word
/// the text surfaces show, `PASS`, `WARN` or `FAIL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum Grade {
    Pass,
    Warn,
    Fail,
}

impl Grade {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Check {
    pub id: &'static str,
    pub status: Grade,
    pub summary: String,
    /// What to do about it; `None` only for a pass, and then not in the JSON at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl Check {
    fn pass(id: &'static str, summary: String) -> Self {
        Self {
            id,
            status: Grade::Pass,
            summary,
            fix: None,
        }
    }

    fn warn(id: &'static str, summary: String, fix: String) -> Self {
        Self {
            id,
            status: Grade::Warn,
            summary,
            fix: Some(fix),
        }
    }

    fn fail(id: &'static str, summary: String, fix: String) -> Self {
        Self {
            id,
            status: Grade::Fail,
            summary,
            fix: Some(fix),
        }
    }
}

/// The checks as both text surfaces show them: `[PASS|WARN|FAIL] id: summary`, then
/// `  fix: ...` under each one that does not pass.
pub(crate) fn text(checks: &[Check]) -> String {
    let mut lines = Vec::with_capacity(checks.len());
    for check in checks {
        lines.push(format!(
            "[{}] {}: {}",
            check.status.label(),
            check.id,
            check.summary
        ));
        if let Some(fix) = &check.fix {
            lines.push(format!("  fix: {fix}"));
        }
    }
    lines.join("\n")
}

/// Whether any check fails: what `--doctor` turns into a nonzero exit, once the whole
/// report is out. A warning alone does not.
pub(crate) fn failed(checks: &[Check]) -> bool {
    checks.iter().any(|check| check.status == Grade::Fail)
}

/// What the checks read about the session; everything else they report comes from the
/// host, and nothing here is written.
pub(crate) struct Subject<'a> {
    /// The workspace, canonical.
    pub root: &'a Path,
    /// The policy as displayed: after plan mode, a read-only sandbox and accept-edits.
    pub policy: Permissions,
    pub execution: Execution,
    /// The session preset in force, as `/permissions mode` spells it.
    pub preset: Option<&'static str>,
    /// The directory the store file lives in, where `execution-audit` is written;
    /// `None` when it cannot be located.
    pub store_dir: Option<&'a Path>,
    /// The selected model; `None` with `model_error` when it could not be resolved.
    pub model: Option<&'a Model>,
    pub model_error: Option<String>,
}

/// The six checks, in [`IDS`] order.
pub(crate) fn inspect(subject: &Subject) -> Vec<Check> {
    let home = platform::home().and_then(|home| home.canonicalize().ok());
    let audit = subject.store_dir.map(|dir| dir.join(AUDIT_STORAGE_DIR));
    #[cfg(target_os = "linux")]
    let runs = platform::data_root().ok().map(|root| root.join(RUNS_DIR));
    let (endpoint, credential) = model_facts(subject.model);
    vec![
        workspace(subject.root, home.as_deref()),
        sandbox(subject.policy.effective_sandbox()),
        permissions(
            &subject.policy,
            subject.execution,
            permissions::global_auto(),
            SandboxPolicy::network_policy(),
            subject.preset,
        ),
        audit_storage(&[
            (AUDIT_STORAGE_DIR, audit.as_deref()),
            #[cfg(target_os = "linux")]
            (RUNS_DIR, runs.as_deref()),
        ]),
        model_config(
            subject.model,
            subject.model_error.as_deref(),
            endpoint,
            credential,
        ),
        desktop_env(display_present()),
    ]
}

const AUDIT_STORAGE_DIR: &str = "execution-audit";
#[cfg(target_os = "linux")]
const RUNS_DIR: &str = "runs";

/// Whether DISPLAY or WAYLAND_DISPLAY is set, which on Linux is the only sign of a
/// desktop session; `None` on the platforms whose desktop is there by default.
fn display_present() -> Option<bool> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let set = |key| std::env::var_os(key).is_some_and(|value| !value.is_empty());
    Some(set("DISPLAY") || set("WAYLAND_DISPLAY"))
}

/// The kind of endpoint the selected model talks to and where its credential comes
/// from, for the summary; never the endpoint or the credential itself.
fn model_facts(model: Option<&Model>) -> (Option<&'static str>, Option<&'static str>) {
    let Some(model) = model else {
        return (None, None);
    };
    match model.profile.as_deref() {
        Some(name) => crate::profiles::facts(name)
            .map(|facts| (Some(facts.endpoint), facts.credential.or_else(|| model.credential_kind())))
            .unwrap_or((
                Some(crate::profiles::CUSTOM),
                model.credential_kind(),
            )),
        None => (
            Some(crate::profiles::endpoint_kind(&model.origin())),
            // Runtime inspection deliberately builds a keyless model. Check the
            // same direct-selection sources without placing a secret in the report.
            model.credential_kind().or_else(|| {
                if model.api == crate::model::Api::Bedrock { return None; }
                crate::direct_key(Some(model.api), &model.origin(), false).map(|_| "API key")
            }),
        ),
    }
}

/// The workspace can be read, and is a project rather than the whole home directory.
fn workspace(root: &Path, home: Option<&Path>) -> Check {
    if std::fs::read_dir(root).is_err() {
        return Check::fail(
            WORKSPACE,
            crate::t!("工作目录不可访问或不是目录").into(),
            crate::t!("确认该目录存在且当前用户可读，或用 -C 指定工作目录").into(),
        );
    }
    if home == Some(root) {
        return Check::warn(
            WORKSPACE,
            crate::t!("工作目录是整个用户主目录，不是具体项目").into(),
            crate::t!("用 /cd <项目目录> 或 -C <目录> 切换到具体项目").into(),
        );
    }
    Check::pass(
        WORKSPACE,
        crate::t!("工作目录可访问，且不是用户主目录").into(),
    )
}

/// The sandbox that would confine a command now, and the backend that enforces it.
fn sandbox(policy: SandboxPolicy) -> Check {
    let backend = policy.backend();
    let summary = match policy.backend_error() {
        // The refusal ends with its own advice to run `/doctor`; that reader has arrived.
        Some(reason) => crate::t!(
            "{} · 后端 {}（{}）",
            policy.status(),
            backend,
            reason.trim_end_matches(" · /doctor")
        ),
        None => crate::t!("{} · 后端 {}", policy.status(), backend),
    };
    if let Some(reason) = policy.preflight() {
        return Check::fail(
            SANDBOX,
            format!("{summary} · {reason}"),
            sandbox_fix(reason).into(),
        );
    }
    if policy == SandboxPolicy::Off {
        return Check::warn(
            SANDBOX,
            summary,
            crate::t!("命令不隔离，以当前用户身份访问整个文件系统；用 --sandbox workspace-write 或 /permissions mode auto 开启")
                .into(),
        );
    }
    Check::pass(SANDBOX, summary)
}

/// What to do about the one refusal [`SandboxPolicy::preflight`] gives.
fn sandbox_fix(reason: &str) -> &'static str {
    if reason.starts_with("LYON_SHELL_NETWORK must be") {
        crate::t!("将 LYON_SHELL_NETWORK 设为 deny、allow 或留空")
    } else if reason.starts_with("LYON_SHELL_NETWORK=deny") {
        crate::t!("此平台不能隔离网络：留空 LYON_SHELL_NETWORK，或在 Linux/macOS 上运行")
    } else if cfg!(windows) {
        crate::t!(
            "Windows 没有目录隔离后端：命令需逐条审批，或用 /permissions trial 在一次性快照中试运行"
        )
    } else {
        crate::t!(
            "安装 bubblewrap 或改用 Landlock ABI 3 及以上的内核；在此之前非 off 策略会拒绝执行命令"
        )
    }
}

/// The mode, each approval default as a command would meet it, and the shell network
/// policy. What bypasses approval is reported, not repaired.
fn permissions(
    policy: &Permissions,
    execution: Execution,
    auto: bool,
    network: &str,
    preset: Option<&str>,
) -> Check {
    let plan = policy.mode == Mode::Plan;
    let interactive = |level: Level| {
        if auto && level == Level::Ask && !plan {
            "auto-approve"
        } else {
            level.label()
        }
    };
    let summary = crate::t!(
        "{} · read {} · write {} · shell {} · web {} · mcp {} · 网络 {}",
        crate::label(if plan { Execution::Plan } else { execution }),
        interactive(policy.read),
        interactive(policy.write),
        interactive(policy.shell),
        interactive(policy.web),
        interactive(policy.mcp),
        network
    );
    if network == "invalid" {
        return Check::fail(
            PERMISSIONS,
            summary,
            crate::t!("LYON_SHELL_NETWORK 只能是 deny、allow 或留空；当前值会让每条命令被拒绝")
                .into(),
        );
    }
    let unchecked = [
        policy.read,
        policy.write,
        policy.shell,
        policy.web,
        policy.mcp,
    ]
    .iter()
    .all(|level| *level == Level::Allow);
    if plan {
        return Check::pass(PERMISSIONS, summary);
    }
    if unchecked {
        return Check::warn(
            PERMISSIONS,
            summary,
            crate::t!("所有工具免审批；如非本意，用 /permissions mode auto 恢复逐类询问").into(),
        );
    }
    if auto {
        return Check::warn(
            PERMISSIONS,
            summary,
            crate::t!("全局自动审批已开启，ask 级别在交互中直接放行；需要逐次确认时用 /permissions global off").into(),
        );
    }
    if preset == Some("full-access") {
        return Check::warn(
            PERMISSIONS,
            summary,
            crate::t!("本会话启用 full-access 预设；用 /permissions mode auto 或 reset 恢复")
                .into(),
        );
    }
    Check::pass(PERMISSIONS, summary)
}

/// One audit directory as the check found it, read with `symlink_metadata` only: what
/// [`platform::strict_private_dir`] will demand when Lyon next writes there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// Nothing by that name yet; the first write creates it `0700`.
    Missing,
    #[cfg(unix)]
    Dir {
        mode: u32,
        uid: u32,
    },
    Link,
    File,
    Other,
    /// Present, but its metadata could not be read.
    Unreadable,
    /// The directory Lyon would put it in cannot be located.
    Unlocated,
    /// A platform without mode bits, where the user's own profile directories protect it.
    #[cfg(not(unix))]
    Ungraded,
}

fn probe(path: Option<&Path>) -> State {
    let Some(path) = path else {
        return State::Unlocated;
    };
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return State::Missing,
        Err(_) => return State::Unreadable,
    };
    let kind = meta.file_type();
    if kind.is_symlink() {
        State::Link
    } else if kind.is_dir() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            State::Dir {
                mode: meta.mode() & 0o7777,
                uid: meta.uid(),
            }
        }
        #[cfg(not(unix))]
        {
            State::Ungraded
        }
    } else if kind.is_file() {
        State::File
    } else {
        State::Other
    }
}

#[cfg(unix)]
fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(not(unix))]
fn euid() -> u32 {
    0
}

/// `(grade, summary, fix)` for one directory against the rule Lyon enforces when it
/// writes: owned by the effective user and exactly `0700`. Nothing is repaired here;
/// the fix names the command for the operator to run.
fn verdict(name: &str, state: State, euid: u32) -> (Grade, String, Option<String>) {
    #[cfg(not(unix))]
    let _ = (name, euid);
    let fail = |summary: String, fix: String| (Grade::Fail, summary, Some(fix));
    match state {
        State::Missing => (
            Grade::Pass,
            crate::t!("尚未创建，首次写入时以 0700 建立").into(),
            None,
        ),
        #[cfg(unix)]
        State::Dir { mode, uid } if mode == 0o700 && uid == euid => {
            (Grade::Pass, "0700".into(), None)
        }
        #[cfg(unix)]
        State::Dir { mode, uid } => fail(
            if uid == euid {
                format!("{mode:04o}，应为 0700")
            } else {
                format!("{mode:04o}，应为 0700，且属主不是当前用户")
            },
            if uid == euid {
                crate::t!(
                    "手动对 {name} 执行 chmod 700；Lyon 只报告，不修改权限",
                    name = name
                )
            } else {
                crate::t!(
                    "由属主或管理员把 {name} 交给当前用户并设为 0700；Lyon 只报告，不修改权限",
                    name = name
                )
            },
        ),
        State::Link => fail(
            crate::t!("是符号链接，不是目录").into(),
            crate::t!("移走该链接，Lyon 会在下次写入时建立 0700 目录").into(),
        ),
        State::File => fail(
            crate::t!("是普通文件，不是目录").into(),
            crate::t!("移走该文件，Lyon 会在下次写入时建立 0700 目录").into(),
        ),
        State::Other => fail(
            crate::t!("不是目录").into(),
            crate::t!("移走该项，Lyon 会在下次写入时建立 0700 目录").into(),
        ),
        State::Unreadable => fail(
            crate::t!("无法读取属性").into(),
            crate::t!("确认其父目录对当前用户可访问").into(),
        ),
        State::Unlocated => (
            Grade::Warn,
            crate::t!("无法定位").into(),
            Some(crate::t!("设置 HOME 或 XDG_DATA_HOME；会话库目录也可用 --store 指定").into()),
        ),
        #[cfg(not(unix))]
        State::Ungraded => (
            Grade::Pass,
            crate::t!("此平台无权限位，由用户配置目录的 ACL 保护").into(),
            None,
        ),
    }
}

/// `execution-audit`, and on Linux `runs`, each read-only: owned by the current user
/// and `0700`, or not yet there. A `0755` directory fails with the `chmod` to run;
/// the check itself never touches a mode.
fn audit_storage(dirs: &[(&str, Option<&Path>)]) -> Check {
    let euid = euid();
    let mut status = Grade::Pass;
    let mut summary = Vec::with_capacity(dirs.len());
    let mut fixes = Vec::new();
    for (name, path) in dirs {
        let (grade, word, fix) = verdict(name, probe(*path), euid);
        status = status.max(grade);
        summary.push(crate::t!("{name}：{word}", name = name, word = word));
        fixes.extend(fix);
    }
    let summary = summary.join(" · ");
    match status {
        Grade::Pass => Check::pass(AUDIT_STORAGE, summary),
        Grade::Warn => Check::warn(AUDIT_STORAGE, summary, fixes.join("；")),
        Grade::Fail => Check::fail(AUDIT_STORAGE, summary, fixes.join("；")),
    }
}

/// The selected model by profile and name, the kind of endpoint, and whether a
/// credential is configured, never which.
fn model_config(
    model: Option<&Model>,
    error: Option<&str>,
    endpoint: Option<&'static str>,
    credential: Option<&'static str>,
) -> Check {
    let Some(model) = model else {
        let summary = match error {
            Some(error) => crate::t!(
                "模型配置不可用：{}",
                crate::progress::safe_text(error, None)
            ),
            None => crate::t!("未配置模型").to_owned(),
        };
        return Check::fail(
            MODEL_CONFIG,
            summary,
            crate::t!("运行 /connect 接入模型，或用 --profile 指定 profiles.json 中的配置").into(),
        );
    };
    let summary = crate::t!(
        "profile {} · 模型 {} · 端点 {} · 凭据 {}",
        model
            .profile
            .as_ref()
            .map(|_| model.diagnostic_profile())
            .unwrap_or_else(|| "无（命令行或环境变量）".into()),
        model.diagnostic_name(),
        endpoint.unwrap_or(crate::profiles::CUSTOM),
        match credential {
            Some(source) => crate::t!("已配置（{source}）", source = source),
            None => crate::t!("未配置").to_owned(),
        }
    );
    match credential {
        Some(_) => Check::pass(MODEL_CONFIG, summary),
        None => Check::warn(
            MODEL_CONFIG,
            summary,
            crate::t!("端点需要认证时，用 /connect 或在 profiles.json 为该配置设置 key_env 或 key_file；本地端点可忽略")
                .into(),
        ),
    }
}

/// Whether a graphical session is reachable: a headless Linux host can run everything
/// but a GUI, which browser and screenshot verification need.
fn desktop_env(present: Option<bool>) -> Check {
    match present {
        None => Check::pass(
            DESKTOP_ENV,
            crate::t!("此平台默认提供桌面会话，无需 DISPLAY 变量").into(),
        ),
        Some(true) => Check::pass(
            DESKTOP_ENV,
            crate::t!("已设置 DISPLAY 或 WAYLAND_DISPLAY；变量存在不证明桌面可用").into(),
        ),
        Some(false) => Check::warn(
            DESKTOP_ENV,
            crate::t!(
                "未设置 DISPLAY 或 WAYLAND_DISPLAY：无桌面会话，图形程序与浏览器验证可能不可用"
            )
            .into(),
            crate::t!("在桌面会话中启动，或为图形工具提供 DISPLAY（如 Xvfb）；纯终端使用可忽略")
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by_id<'a>(checks: &'a [Check], id: &str) -> &'a Check {
        checks
            .iter()
            .find(|check| check.id == id)
            .unwrap_or_else(|| panic!("no {id} check"))
    }

    #[test]
    fn text_shows_the_grade_then_the_fix_only_where_needed() {
        let checks = [
            Check::pass("a", "fine".into()),
            Check::warn("b", "watch".into(), "do this".into()),
            Check::fail("c", "broken".into(), "do that".into()),
        ];
        assert_eq!(
            text(&checks),
            "[PASS] a: fine\n[WARN] b: watch\n  fix: do this\n[FAIL] c: broken\n  fix: do that"
        );
        // The JSON says what the text says: the grade in the same case, and no `fix`
        // key at all for a pass.
        assert_eq!(
            serde_json::to_string(&checks[2]).unwrap(),
            r#"{"id":"c","status":"FAIL","summary":"broken","fix":"do that"}"#
        );
        assert_eq!(
            serde_json::to_string(&checks[1]).unwrap(),
            r#"{"id":"b","status":"WARN","summary":"watch","fix":"do this"}"#
        );
        assert_eq!(
            serde_json::to_string(&checks[0]).unwrap(),
            r#"{"id":"a","status":"PASS","summary":"fine"}"#
        );
        for (grade, word) in [(Grade::Pass, "PASS"), (Grade::Warn, "WARN"), (Grade::Fail, "FAIL")] {
            assert_eq!(grade.label(), word);
            assert_eq!(serde_json::to_string(&grade).unwrap(), format!("\"{word}\""));
        }
        assert_eq!(
            [Grade::Warn, Grade::Pass, Grade::Fail].iter().max(),
            Some(&Grade::Fail)
        );
        // Only a failure fails the report; a warning does not.
        assert!(failed(&checks));
        assert!(failed(&checks[2..]));
        assert!(!failed(&checks[..2]));
        assert!(!failed(&[]));
    }

    #[test]
    fn workspace_grades_access_then_the_home_directory() {
        let root =
            std::env::temp_dir().join(format!("lyon-doctor-workspace-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        assert_eq!(workspace(&root, None).status, Grade::Pass);
        assert_eq!(workspace(&root, Some(&root)).status, Grade::Warn);
        assert!(workspace(&root, Some(&root)).fix.unwrap().contains("/cd"));
        let file = root.join("file");
        std::fs::write(&file, "x").unwrap();
        let missing = workspace(&file.join("nowhere"), None);
        assert_eq!(missing.status, Grade::Fail);
        assert!(missing.fix.is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sandbox_reports_the_effective_backend_and_what_blocks_it() {
        // The grade follows the host's own backend, the one `status()` names.
        for policy in [SandboxPolicy::WorkspaceWrite, SandboxPolicy::ReadOnly] {
            let check = sandbox(policy);
            assert!(
                check.summary.contains(&policy.status()),
                "{}",
                check.summary
            );
            assert!(
                check.summary.contains(policy.backend()),
                "{}",
                check.summary
            );
            match policy.preflight() {
                Some(reason) => {
                    assert_eq!(check.status, Grade::Fail);
                    assert!(check.summary.ends_with(&reason));
                    assert_eq!(check.fix.as_deref(), Some(sandbox_fix(reason)));
                }
                None => assert_eq!(check.status, Grade::Pass),
            }
        }
        let off = sandbox(SandboxPolicy::Off);
        assert_eq!(off.status, Grade::Warn);
        assert_eq!(off.summary, "off · 后端 off");
        assert!(off.fix.unwrap().contains("--sandbox workspace-write"));
        assert_eq!(
            sandbox_fix("LYON_SHELL_NETWORK must be deny, allow or empty"),
            crate::t!("将 LYON_SHELL_NETWORK 设为 deny、allow 或留空")
        );
        assert_eq!(
            sandbox_fix(
                "LYON_SHELL_NETWORK=deny: network isolation unavailable; no command executed"
            ),
            crate::t!("此平台不能隔离网络：留空 LYON_SHELL_NETWORK，或在 Linux/macOS 上运行")
        );
    }

    fn all_policy() -> Permissions {
        Permissions {
            write: Level::Allow,
            shell: Level::Allow,
            web: Level::Allow,
            mcp: Level::Allow,
            ..Permissions::default()
        }
    }

    #[test]
    fn permissions_grade_what_bypasses_approval_and_a_broken_network_policy() {
        let default = Permissions::default();
        let check = permissions(&default, Execution::Auto, false, "default", None);
        assert_eq!(check.status, Grade::Pass);
        assert_eq!(check.fix, None);
        assert_eq!(
            check.summary,
            crate::t!(
                "{} · read {} · write {} · shell {} · web {} · mcp {} · 网络 {}",
                "auto",
                "allow",
                "ask",
                "ask",
                "ask",
                "ask",
                "default"
            )
        );
        // Global auto-approve turns each ask into a silent approval.
        let auto = permissions(&default, Execution::Auto, true, "default", None);
        assert_eq!(auto.status, Grade::Warn);
        assert_eq!(
            auto.summary,
            "auto · read allow · write auto-approve · shell auto-approve · web auto-approve · mcp auto-approve · 网络 default"
        );
        assert!(auto.fix.unwrap().contains("/permissions global off"));
        // Plan mode denies instead of asking, so there is nothing to approve.
        let plan = permissions(
            &Permissions {
                mode: Mode::Plan,
                write: Level::Deny,
                shell: Level::Deny,
                web: Level::Deny,
                mcp: Level::Deny,
                ..default
            },
            Execution::Plan,
            true,
            "default",
            None,
        );
        assert_eq!(plan.status, Grade::Pass);
        assert!(!plan.summary.contains("auto-approve"));
        // Every level allowed, whether by flag or by file, is worth a second look.
        let all = permissions(&all_policy(), Execution::Auto, false, "default", None);
        assert_eq!(all.status, Grade::Warn);
        assert!(all.fix.unwrap().contains("/permissions mode auto"));
        // full-access keeps a deny it did not lift, so the preset itself is named.
        let full = permissions(
            &Permissions {
                sandbox: SandboxPolicy::Off,
                web: Level::Deny,
                ..all_policy()
            },
            Execution::Auto,
            false,
            "default",
            Some("full-access"),
        );
        assert_eq!(full.status, Grade::Warn);
        assert!(full.fix.unwrap().contains("full-access"));
        // A policy that cannot be read leaves every command refused.
        let invalid = permissions(&default, Execution::Auto, false, "invalid", None);
        assert_eq!(invalid.status, Grade::Fail);
        assert!(invalid.fix.unwrap().contains("LYON_SHELL_NETWORK"));
        assert_eq!(
            permissions(&default, Execution::Auto, false, "deny", None).status,
            Grade::Pass
        );
    }

    #[cfg(unix)]
    #[test]
    fn audit_storage_reads_the_mode_and_owner_without_changing_them() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("lyon-doctor-audit-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let (audit, runs) = (root.join("execution-audit"), root.join("runs"));
        let both = || {
            [
                ("execution-audit", Some(audit.as_path())),
                ("runs", Some(runs.as_path())),
            ]
        };
        // Nothing written yet: both directories are created private on the first write.
        let check = audit_storage(&both());
        assert_eq!(check.status, Grade::Pass);
        assert_eq!(
            check.summary,
            "execution-audit：尚未创建，首次写入时以 0700 建立 · runs：尚未创建，首次写入时以 0700 建立"
        );
        assert!(
            !audit.exists() && !runs.exists(),
            "the check created nothing"
        );
        // A 0755 directory fails with the chmod to run, and keeps its mode.
        std::fs::create_dir(&audit).unwrap();
        std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o755)).unwrap();
        let check = audit_storage(&both());
        assert_eq!(check.status, Grade::Fail);
        assert_eq!(
            check.summary,
            "execution-audit：0755，应为 0700 · runs：尚未创建，首次写入时以 0700 建立"
        );
        let fix = check.fix.unwrap();
        assert!(
            fix.starts_with(&crate::t!(
                "手动对 {name} 执行 chmod 700",
                name = "execution-audit"
            )),
            "{fix}"
        );
        assert_eq!(
            std::fs::metadata(&audit).unwrap().permissions().mode() & 0o7777,
            0o755,
            "no chmod by the check"
        );
        // Exactly 0700, owned by this user, is what Lyon requires.
        std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o700)).unwrap();
        let check = audit_storage(&both());
        assert_eq!(check.status, Grade::Pass);
        assert_eq!(
            check.summary,
            "execution-audit：0700 · runs：尚未创建，首次写入时以 0700 建立"
        );
        // A sticky bit is not 0700 either.
        std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o1700)).unwrap();
        assert_eq!(
            audit_storage(&both()).summary,
            "execution-audit：1700，应为 0700 · runs：尚未创建，首次写入时以 0700 建立"
        );
        // What is not a directory at all: the file a test plants to block the audit, a link.
        std::fs::remove_dir(&audit).unwrap();
        std::fs::write(&audit, "blocked").unwrap();
        let check = audit_storage(&both());
        assert_eq!(
            (check.status, check.summary.as_str()),
            (
                Grade::Fail,
                "execution-audit：是普通文件，不是目录 · runs：尚未创建，首次写入时以 0700 建立"
            )
        );
        std::fs::remove_file(&audit).unwrap();
        std::os::unix::fs::symlink(&root, &audit).unwrap();
        assert_eq!(
            audit_storage(&both()).summary,
            "execution-audit：是符号链接，不是目录 · runs：尚未创建，首次写入时以 0700 建立"
        );
        // An owner mismatch is said, with the repair left to the operator.
        let (grade, word, fix) = verdict(
            "runs",
            State::Dir {
                mode: 0o700,
                uid: euid().wrapping_add(1),
            },
            euid(),
        );
        assert_eq!(grade, Grade::Fail);
        assert_eq!(word, "0700，应为 0700，且属主不是当前用户");
        assert!(fix.unwrap().contains("runs"));
        // A directory whose location is unknown is worth a warning, not a failure.
        let check = audit_storage(&[("runs", None)]);
        assert_eq!(check.status, Grade::Warn);
        assert_eq!(check.summary, "runs：无法定位");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn verdict_grades_every_state_it_can_meet() {
        assert_eq!(verdict("runs", State::Missing, 0).0, Grade::Pass);
        assert_eq!(
            verdict(
                "runs",
                State::Dir {
                    mode: 0o700,
                    uid: 7
                },
                7
            )
            .0,
            Grade::Pass
        );
        for state in [State::Link, State::File, State::Other, State::Unreadable] {
            let (grade, _, fix) = verdict("runs", state, 0);
            assert_eq!(grade, Grade::Fail, "{state:?}");
            assert!(fix.is_some());
        }
        assert_eq!(verdict("runs", State::Unlocated, 0).0, Grade::Warn);
    }

    #[test]
    fn model_config_names_the_profile_endpoint_kind_and_credential_presence_only() {
        let root = std::env::temp_dir().join(format!("lyon-doctor-model-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut model = Model::without_proxy(
            "https://example.org/private",
            Some("fixture-value".into()),
            "vision-pro",
        )
        .unwrap();
        model.profile = Some("fixture".into());
        let check = model_config(
            Some(&model),
            None,
            Some(crate::profiles::CUSTOM),
            Some("key_file"),
        );
        assert_eq!(check.status, Grade::Pass);
        assert_eq!(
            check.summary,
            "profile fixture · 模型 vision-pro · 端点 自定义 · 凭据 已配置（key_file）"
        );
        for secret in ["example.org", "fixture-value", "https://"] {
            assert!(
                !format!("{check:?}{}", serde_json::to_string(&check).unwrap()).contains(secret),
                "{secret}"
            );
        }
        // Without a credential the endpoint may still be a local server: worth a warning.
        let check = model_config(Some(&model), None, Some("Ollama 本地"), None);
        assert_eq!(check.status, Grade::Warn);
        assert!(check.summary.ends_with("凭据 未配置"));
        assert!(check.fix.unwrap().contains("本地端点可忽略"));
        // A model that could not be resolved fails with the reason, and the way out.
        let check = model_config(
            None,
            Some("profile credential environment variable is unavailable"),
            None,
            None,
        );
        assert_eq!(check.status, Grade::Fail);
        assert!(
            check
                .summary
                .starts_with(&crate::t!("模型配置不可用：{}", "profile"))
        );
        assert!(check.fix.unwrap().contains("/connect"));
        assert_eq!(
            model_config(None, None, None, None).summary,
            crate::t!("未配置模型")
        );
        // Command-line endpoints carry no profile.
        let plain = Model::without_proxy("http://127.0.0.1:1", None, "plain").unwrap();
        let check = model_config(
            Some(&plain),
            None,
            Some(crate::profiles::CUSTOM),
            Some("LYON_RUST_API_KEY"),
        );
        assert!(
            check
                .summary
                .starts_with("profile 无（命令行或环境变量） · 模型 plain")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn desktop_env_warns_only_where_a_display_variable_is_the_sign_of_a_desktop() {
        assert_eq!(desktop_env(None).status, Grade::Pass);
        assert_eq!(desktop_env(Some(true)).status, Grade::Pass);
        let headless = desktop_env(Some(false));
        assert_eq!(headless.status, Grade::Warn);
        assert!(headless.summary.contains("DISPLAY"));
        assert!(headless.fix.unwrap().contains("Xvfb"));
    }

    #[test]
    fn inspect_keeps_every_id_in_order_and_a_fix_for_each_nonpass() {
        let root = std::env::temp_dir().join(format!("lyon-doctor-inspect-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let model = Model::without_proxy("http://127.0.0.1:1", None, "fixture").unwrap();
        let subject = |model, error| Subject {
            root: &root,
            policy: Permissions::default(),
            execution: Execution::Auto,
            preset: None,
            store_dir: Some(&root),
            model,
            model_error: error,
        };
        let checks = inspect(&subject(Some(&model), None));
        assert_eq!(checks.iter().map(|check| check.id).collect::<Vec<_>>(), IDS);
        for check in &checks {
            assert_eq!(
                check.fix.is_some(),
                check.status != Grade::Pass,
                "{check:?}"
            );
            assert!(
                !check.summary.contains('\n') && !check.summary.is_empty(),
                "{check:?}"
            );
        }
        let fixes = checks.iter().filter(|check| check.fix.is_some()).count();
        assert_eq!(text(&checks).lines().count(), checks.len() + fixes);
        assert_eq!(
            serde_json::to_value(&checks)
                .unwrap()
                .as_array()
                .map(Vec::len),
            Some(IDS.len())
        );
        // A model that could not be resolved is one failing check, not an error.
        let checks = inspect(&subject(None, Some("profile not found".into())));
        let model = by_id(&checks, MODEL_CONFIG);
        assert_eq!(model.status, Grade::Fail);
        assert!(
            model.summary.contains("profile not found")
                && model
                    .fix
                    .as_deref()
                    .is_some_and(|fix| fix.contains("/connect"))
        );
        assert_eq!(checks.len(), IDS.len());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// One probe that could not be measured. It names what to run instead of inventing a zero.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Probe {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<&'static str>,
}

impl Probe {
    pub(crate) fn unavailable(remediation: &'static str) -> Self {
        Self { status: "unavailable", detail: None, remediation: Some(remediation) }
    }
}

/// Bounded, session-scoped diagnostics for the last turn. It never carries prompt text,
/// tool arguments, paths, endpoints or credentials: only enum-like tool names, counters
/// and the sandbox/network policy names.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct TurnDiagnostics {
    pub schema: u32,
    pub state: String,
    pub stop_reason: String,
    pub elapsed_ms: u64,
    pub steps: u64,
    pub tool_calls: u64,
    pub tool_failures: u64,
    pub tool_distribution: std::collections::BTreeMap<String, u64>,
    pub model_wait_ms: u64,
    pub tool_wait_ms: u64,
    pub approval_wait_ms: u64,
    pub sandbox: String,
    pub network: String,
    pub child_processes: Probe,
    pub browser: Probe,
    pub disk: Probe,
}

impl TurnDiagnostics {
    pub(crate) fn new(_session: &str, sandbox: &str, network: &str) -> Self {
        Self {
            schema: 1,
            state: "running".into(),
            stop_reason: String::new(),
            elapsed_ms: 0,
            steps: 0,
            tool_calls: 0,
            tool_failures: 0,
            tool_distribution: Default::default(),
            model_wait_ms: 0,
            tool_wait_ms: 0,
            approval_wait_ms: 0,
            sandbox: enum_name(sandbox),
            network: enum_name(network),
            child_processes: Probe::unavailable(
                "run /tasks or manage_task list if a child may still be running",
            ),
            browser: Probe::unavailable(
                "run the browser tool's status action before a browser turn",
            ),
            disk: Probe::unavailable("run `df -h` on the workspace host to measure free space"),
        }
    }

    pub(crate) fn record_tool(&mut self, name: &str, elapsed_ms: u64, ok: bool) {
        self.tool_calls = self.tool_calls.saturating_add(1);
        if !ok {
            self.tool_failures = self.tool_failures.saturating_add(1);
        }
        self.tool_wait_ms = self.tool_wait_ms.saturating_add(elapsed_ms);
        const KNOWN: &[&str] = &[
            "read_file", "write_file", "edit_file", "apply_patch", "delete_file", "move_file",
            "list_dir", "find_files", "grep_search", "glob_search", "symbol", "shell", "tasks",
            "update_tasks", "manage_task", "background_run", "web_search", "web_fetch",
            "load_mcp_tools", "delegate", "orchestrate", "remember", "forget", "recall_memory",
            "load_skill", "view_image", "browser", "screenshot", "desktop_windows",
            "desktop_observe", "desktop_act", "desktop_reflex", "office_create", "read_file",
        ];
        let key = if KNOWN.contains(&name) {
            name.to_owned()
        } else if name.starts_with("mcp__") && name.len() <= 48 {
            "mcp".to_owned()
        } else {
            "other".into()
        };
        if self.tool_distribution.contains_key(&key) || self.tool_distribution.len() < 24 {
            *self.tool_distribution.entry(key).or_default() += 1;
        } else {
            *self.tool_distribution.entry("other".into()).or_default() += 1;
        }
    }

    pub(crate) fn complete(&mut self, state: &str, stop_reason: &str) {
        self.state = enum_name(state);
        let reason = if stop_reason.is_empty() {
            match state {
                "completed" => "completed",
                "cancelled" => "cancelled",
                "stalled" => "no_progress",
                "denied" => "denied",
                _ => "interrupted",
            }
        } else {
            stop_reason
        };
        self.stop_reason = enum_name(reason);
    }

    pub(crate) fn text(&self) -> String {
        let distribution = if self.tool_distribution.is_empty() {
            "none".to_owned()
        } else {
            self.tool_distribution
                .iter()
                .map(|(name, count)| format!("{name}={count}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut lines = vec![
            format!(
                "state: {} · stop_reason: {} · elapsed_ms: {} · steps: {}",
                self.state, self.stop_reason, self.elapsed_ms, self.steps
            ),
            format!(
                "tools: {} (failed {}) · distribution: {}",
                self.tool_calls, self.tool_failures, distribution
            ),
            format!(
                "wait_ms: model {} · tool {} · approval {}",
                self.model_wait_ms, self.tool_wait_ms, self.approval_wait_ms
            ),
            format!("sandbox: {} · network: {}", self.sandbox, self.network),
        ];
        for (name, probe) in [
            ("child_processes", &self.child_processes),
            ("browser", &self.browser),
            ("disk", &self.disk),
        ] {
            if let Some(fix) = probe.remediation {
                lines.push(format!("{name}: {} · remediation: {fix}", probe.status));
            } else {
                lines.push(format!("{name}: {}", probe.status));
            }
        }
        lines.join("\n")
    }
}

fn enum_name(value: &str) -> String {
    if !value.is_empty()
        && value.len() <= 64
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        value.to_owned()
    } else {
        "unknown".into()
    }
}

#[cfg(test)]
mod turn_tests {
    use super::*;

    #[test]
    fn turn_diagnostics_text_json_match_and_never_fabricate_probes() {
        let mut diag = TurnDiagnostics::new("session", "workspace-write", "deny");
        diag.steps = 2;
        diag.record_tool("read_file", 12, true);
        diag.record_tool("shell/secret marker", 5, false);
        diag.complete("completed", "");
        let json = serde_json::to_value(&diag).unwrap();
        assert_eq!(json["tool_calls"], 2);
        assert_eq!(json["tool_failures"], 1);
        assert_eq!(json["tool_distribution"]["read_file"], 1);
        assert_eq!(json["tool_distribution"]["other"], 1);
        assert_eq!(json["child_processes"]["status"], "unavailable");
        assert!(json["child_processes"]["remediation"].as_str().is_some());
        assert!(json.get("session").is_none());
        let text = diag.text();
        assert!(text.contains("state: completed"));
        assert!(text.contains("read_file=1"));
        assert!(text.contains("child_processes: unavailable · remediation:"));
        assert!(!text.contains("secret marker"));
    }
}
