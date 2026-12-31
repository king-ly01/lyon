#[test]
fn doctor_turn_reports_states_json_text_and_session_isolation() -> Result<()> {
    let root = scratch("doctor-turn57")?;
    let (rt, mut chat) = chat(&root)?;
    let first = rt.block_on(chat.store.create("first"))?;
    let second = rt.block_on(chat.store.create("second"))?;
    chat.id = Some(first.clone());
    let empty = execute(&mut chat, "/doctor", "turn", false).unwrap_err().to_string();
    assert!(empty.contains("尚无回合诊断"), "{empty}");
    assert!(execute(&mut chat, "/doctor", "turn --json", false).is_err());
    assert!(execute(&mut chat, "/doctor", "other", false).is_err());
    let entries = |root: &std::path::Path| -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() { stack.push(path.clone()); }
                found.push(path);
            }
        }
        found.sort();
        found
    };
    let before = entries(&root);
    let secret_marker = "PRIVATE_BODY_MARKER_doctor_turn_c1";
    chat.engine.test_publish_turn_diag(
        &first, "completed", "", "workspace-write", "deny",
        &[("read_file", true), (secret_marker, false)], 7,
    );
    let text = execute(&mut chat, "/doctor", "turn", false)?;
    assert!(text.contains("state: completed"));
    assert!(text.contains("tools: 2 (failed 1)"));
    assert!(text.contains("wait_ms: model 0 · tool 8 · approval 7"));
    assert!(text.contains("child_processes: unavailable · remediation:"));
    assert!(!text.contains(secret_marker), "arbitrary tool text must be sanitized");
    let raw_json = execute(&mut chat, "/doctor", "turn --json", false)?;
    assert!(!raw_json.contains(secret_marker));
    let json: Value = serde_json::from_str(&raw_json)?;
    assert_eq!(json["state"], "completed");
    assert_eq!(json["tool_calls"], 2);
    assert_eq!(json["tool_failures"], 1);
    assert_eq!(json["approval_wait_ms"], 7);
    assert_eq!(json["sandbox"], "workspace-write");
    assert_eq!(json["tool_distribution"]["other"], 1);
    assert!(json.get("session").is_none());
    assert_eq!(entries(&root), before, "/doctor turn must not create directories or files");
    chat.id = Some(second.clone());
    let isolated = execute(&mut chat, "/doctor", "turn", false).unwrap_err().to_string();
    assert!(isolated.contains("尚无回合诊断"), "session isolation: {isolated}");
    for (state, reason, want) in [
        ("stalled", "no_progress", "stalled"),
        ("cancelled", "cancelled", "cancelled"),
        ("denied", "denied", "denied"),
    ] {
        chat.engine.test_publish_turn_diag(
            &second, state, reason, "read-only", "deny", &[("shell", false)], 0,
        );
        let text = execute(&mut chat, "/doctor", "turn", false)?;
        assert!(text.contains(&format!("state: {want} · stop_reason: {reason}")), "{text}");
        let json: Value = serde_json::from_str(&execute(&mut chat, "/doctor", "turn --json", false)?)?;
        assert_eq!(json["state"], want);
        assert_eq!(json["stop_reason"], reason);
        assert_eq!(json["tool_distribution"]["shell"], 1);
    }
    // Clearing the first session's diagnostics restores the previous view, never B's.
    chat.id = Some(first.clone());
    let first_json: Value = serde_json::from_str(&execute(&mut chat, "/doctor", "turn --json", false)?)?;
    assert_eq!(first_json["state"], "completed");
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

use super::*;

#[test]
fn stats_line_reports_real_tokens_or_an_estimate() {
    let estimate = stats_line(3, 90, &crate::model::Usage::default(), 12);
    assert_eq!(
        estimate,
        "3 轮 · 90 字符 · 未返回 usage，估算约 30 tokens · 已记录耗时 12 ms · 无计费单价"
    );
    assert_eq!(
        stats_line(
            3,
            90,
            &crate::model::Usage {
                prompt: 30,
                completion: 15,
                total: 45, ..Default::default() },
            12
        ),
        "3 轮 · 90 字符 · 输入 30 tokens · 输出 15 tokens · 合计 45 tokens（本次运行累计）· 已记录耗时 12 ms · 无计费单价"
    );
    assert!(
        stats_line(
            3,
            90,
            &crate::model::Usage {
                prompt: 30,
                completion: 15,
                total: 0, ..Default::default() },
            12
        )
        .contains("合计 45 tokens")
    );
}

#[test]
fn context_line_reports_the_threshold_and_its_use() {
    assert_eq!(
        context_line(4, 2048, 8192),
        "消息 4 · 上下文 2048 字节 · 阈值 8192 · 25.0%"
    );
    assert_eq!(
        context_line(0, 0, 0),
        "消息 0 · 上下文 0 字节 · 阈值 0 · 自动压缩关闭"
    );
}

#[test]
fn unknown_names_get_the_soft_reply_from_execute_too() -> Result<()> {
    let rt = crate::runtime()?;
    let root = std::env::temp_dir().join(format!("lyon-unknown-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let (_, mut chat) = chat(&root)?;
    for (name, expected) in [
        (
            "/hlep",
            "未找到命令 /hlep，你是不是想输入：/help（输入 /help 查看全部）",
        ),
        (
            "/zzzzzzzzzz",
            "未找到命令 /zzzzzzzzzz（输入 /help 查看全部）",
        ),
    ] {
        assert_eq!(execute(&mut chat, name, "", false)?, expected, "{name}");
    }
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

/// W1B-1a3: `/meeting`, `/routine`, `/hidden-bot` (plus the `/bots` / `/hidden-bots` aliases),
/// `/activity` and `/library` reach the P5 runtime through `execute`: read-only queries answer
/// without touching disk, and the same routes refuse mutations once the session denies writes.
#[test]
fn p5_personal_commands_route_through_execute_and_respect_read_only() -> Result<()> {
    let rt = crate::runtime()?;
    let root = scratch("p5-execute")?;
    let (_, mut chat) = chat(&root)?;
    for (name, arg, needle) in [
        ("/meeting", "status", "无进行中"),
        ("/routine", "list", "active_bg=0"),
        ("/hidden-bot", "list", "尚无 Hidden Bot"),
        ("/bots", "list", "尚无 Hidden Bot"),
        ("/hidden-bots", "list", "尚无 Hidden Bot"),
        ("/activity", "list", "尚无本地活动记录"),
        ("/library", "list", "本地素材库为空"),
    ] {
        let out = execute(&mut chat, name, arg, false)?;
        assert!(out.contains(needle), "{name} {arg} -> {out}");
    }
    assert!(!root.join(".lyon").exists(), "read-only P5 queries must not create state");
    chat.settings.permissions.write = crate::permissions::Level::Deny;
    for (name, arg) in [
        ("/meeting", "start gemini_live"),
        ("/routine", "add rt_x 60 true"),
        ("/hidden-bot", "add hb1 schedule 60 true"),
        ("/activity", "add note x"),
        ("/library", "put note a b c"),
    ] {
        let err = execute(&mut chat, name, arg, false).unwrap_err().to_string();
        assert!(err.contains("禁止"), "{name} {arg} -> {err}");
    }
    drop(rt);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn reload_rereads_hooks_and_agents_keeping_the_active_agent_by_name() -> Result<()> {
    let root = std::env::temp_dir()
        .canonicalize()?
        .join(format!("lyon-reload-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let (rt, mut chat) = chat(&root)?;
    // Injected sources: the real configuration directory is never read.
    let xdg = root.join("xdg");
    let hooks_path = xdg.join("lyon-rust/hooks.json");
    let global = root.join("global-agents");
    std::fs::create_dir_all(&global)?;
    std::fs::create_dir_all(root.join(".lyon/agents"))?;
    std::fs::write(
        root.join(".lyon/agents/writer.md"),
        "---\ndescription: 写作\n---\nWrite.",
    )?;
    std::fs::write(
        global.join("reviewer.md"),
        "---\ndescription: 审查\n---\nReview.",
    )?;

    // No hooks.json: the engine keeps no hooks, and both agents are visible.
    assert_eq!(reload(&mut chat, Some(&hooks_path), Some(&global))?, 2);
    assert!(chat.engine.hooks().is_empty());
    assert!(chat.settings.hooks.is_empty());

    // The active agent is reread by name, so an edited prompt reaches the engine.
    let active = crate::agents::Agent {
        name: "writer".into(),
        description: String::new(),
        model: None,
        effort: None,
        permissions: None,
        max_tool_calls: None,
        timeout_secs: None,
        prompt: "old".into(),
        origin: crate::agents::Origin::Project,
    };
    chat.settings.agent = Some(active.clone());
    chat.engine = chat.engine.clone().with_agent(Some(active));
    assert_eq!(reload(&mut chat, Some(&hooks_path), Some(&global))?, 2);
    assert_eq!(chat.engine.agent().unwrap().prompt, "Write.");
    assert_eq!(chat.settings.agent.as_ref().unwrap().prompt, "Write.");

    // A hooks.json appears: the next reload installs it.
    std::fs::create_dir_all(xdg.join("lyon-rust"))?;
    std::fs::write(
        &hooks_path,
        br#"{"pre_tool":[{"tool":"shell","command":"true"}]}"#,
    )?;
    reload(&mut chat, Some(&hooks_path), Some(&global))?;
    assert_eq!(hooks(&chat, &hooks_path)?, "钩子 1\npre_tool  shell  true");
    assert_eq!(
        chat.settings.hooks.describe(),
        "钩子 1\npre_tool  shell  true"
    );

    // A broken file is reported and the previous hooks stay.
    std::fs::write(&hooks_path, b"{")?;
    assert!(reload(&mut chat, Some(&hooks_path), Some(&global)).is_err());
    assert_eq!(hooks(&chat, &hooks_path)?, "钩子 1\npre_tool  shell  true");

    // So does a directory the agents cannot be read from. The hooks file is valid
    // and different now, yet nothing is replaced while the agent read fails.
    std::fs::write(
        &hooks_path,
        br#"{"post_tool":[{"tool":"shell","command":"false"}]}"#,
    )?;
    let (tools, directory) = (chat.settings.tools.take(), chat.settings.root.clone());
    chat.settings.root = root.join("gone");
    assert!(
        reload(&mut chat, Some(&hooks_path), Some(&global)).is_err(),
        "a session without tools reads the agents through its directory"
    );
    assert_eq!(hooks(&chat, &hooks_path)?, "钩子 1\npre_tool  shell  true");
    assert_eq!(
        chat.settings.hooks.describe(),
        "钩子 1\npre_tool  shell  true"
    );
    chat.settings.tools = tools;
    chat.settings.root = directory;

    // A linked file is refused the way startup refuses it; a linked directory only
    // disables the hooks, without a failure. Links are made only where a test can.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&hooks_path, xdg.join("lyon-rust/linked.json"))?;
        std::fs::write(
            &hooks_path,
            br#"{"post_tool":[{"tool":"shell","command":"false"}]}"#,
        )?;
        assert!(
            reload(
                &mut chat,
                Some(&xdg.join("lyon-rust/linked.json")),
                Some(&global)
            )
            .is_err()
        );
        let linked = root.join("linked-xdg");
        symlink(&xdg, &linked)?;
        assert_eq!(
            reload(
                &mut chat,
                Some(&linked.join("lyon-rust/hooks.json")),
                Some(&global)
            )?,
            2
        );
        assert!(chat.engine.hooks().is_empty());
        assert_eq!(chat.engine.agent().unwrap().prompt, "Write.");
    }

    // An agent removed from disk leaves the active one as it was.
    std::fs::remove_file(root.join(".lyon/agents/writer.md"))?;
    assert_eq!(reload(&mut chat, Some(&hooks_path), None)?, 0);
    assert_eq!(chat.settings.agent.as_ref().unwrap().prompt, "Write.");
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn round46_anonymous_session_grant_stops_at_explicit_switch() -> Result<()> {
    use crate::permissions::{Level, project_path};
    let root = scratch("anonymous-scope46")?;
    std::fs::create_dir_all(root.join(".lyon"))?;
    std::fs::write(project_path(&root), r#"{"write":"deny"}"#)?;
    for target in ["old", "new"] {
        let (_rt, mut chat) = fixture_chat(&root, &root.join("db"), "http://127.0.0.1:1")?;
        assert!(chat.id.is_none());
        chat.settings.permissions.write = Level::Allow;
        chat.settings.session_policy = true;
        chat.switch_session(None);
        assert_eq!(chat.settings.permissions.write, Level::Allow);
        chat.switch_session(Some(target.into()));
        assert!(!chat.settings.session_policy);
        assert_eq!(chat.settings.permissions.write, Level::Deny);
    }
    std::fs::write(project_path(&root), "{")?;
    let (_rt, mut chat) = fixture_chat(&root, &root.join("db"), "http://127.0.0.1:1")?;
    chat.settings.session_policy = true;
    chat.switch_session(Some("unreadable".into()));
    assert_eq!(chat.settings.permissions.mode, crate::permissions::Mode::Plan);
    assert_eq!(chat.settings.permissions.read, Level::Deny);
    Ok(())
}

#[test]
fn permission_preset_command_is_session_only() -> Result<()> {
    use crate::permissions::{Level, Mode, Permissions};
    use crate::sandbox::SandboxPolicy;
    // The panel and `permission_mode` read the global auto-approve file: rerun with a
    // private configuration root so a developer machine cannot flip the labels.
    if std::env::var_os("LYON_TEST_PRESET_ROOT").is_none() {
        let config = scratch("permission-preset-config")?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("permission_preset_command_is_session_only")
            .env("LYON_TEST_PRESET_ROOT", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .status()?;
        std::fs::remove_dir_all(config)?;
        assert!(status.success());
        return Ok(());
    }
    let root = scratch("permission-preset")?;
    let (_rt, mut chat) = fixture_chat(&root, &root.join("db"), "http://127.0.0.1:1")?;
    let run = |chat: &mut Chat, arg: &str| execute(chat, "/permissions", arg, false);
    assert!(run(&mut chat, "mode full-access").is_err());
    assert!(run(&mut chat, "mode full-access confirm").is_err());
    // Busy: a tightening or safe preset is queued for the next tool boundary, not applied.
    let queued = execute(&mut chat, "/permissions", "mode auto", true)?;
    assert!(queued.contains("已排入权限预设 auto，将在下一步工具授权前自动生效"), "{queued}");
    assert_eq!(chat.engine.pending_preset().map(|(p, _)| p), Some(crate::permissions::Preset::Auto));
    assert_eq!(chat.settings.permissions, Permissions::default(), "queued, not applied yet");
    assert!(chat.id.is_none());
    assert!(run(&mut chat, "mode plan")?.contains("mode=plan sandbox=read-only"));
    assert!(run(&mut chat, "mode read-only")?.contains("write=deny shell=deny"));
    let safe = run(&mut chat, "mode autosafe")?;
    assert!(safe.contains("preset=autosafe") && safe.contains("sandbox=workspace-write"));
    assert!(chat.settings.permissions.autosafe);
    let auto = run(&mut chat, "mode auto")?;
    assert!(!chat.settings.permissions.autosafe);
    assert!(auto.contains("sandbox=workspace-write LYON_SHELL_NETWORK="));
    assert!(auto.contains("read=allow write=allow shell=allow web=ask mcp=ask"));
    assert_eq!(panel_permissions(&chat), Permissions::default());
    assert!(permission_mode(&mut chat, Some("full-access"), false, true)?.contains("sandbox=off"));
    run(&mut chat, "mode reset")?;
    assert_eq!(chat.settings.permissions, Permissions::default());
    assert!(!crate::permissions::project_path(&root).exists());
    chat.settings.permissions.shell = Level::Deny;
    chat.settings.session_policy = true;
    run(&mut chat, "mode autosafe")?;
    assert_eq!(chat.settings.permissions.shell, Level::Deny);
    run(&mut chat, "mode plan")?;
    run(&mut chat, "mode auto")?;
    assert_eq!(chat.settings.permissions.shell, Level::Deny);
    run(&mut chat, "mode reset")?;
    assert_eq!(chat.settings.permissions.shell, Level::Deny);
    chat.settings.permission_cli.sandbox = Some(SandboxPolicy::ReadOnly);
    chat.settings.permission_cli.mode = Some(Mode::Plan);
    assert!(run(&mut chat, "mode auto")?.contains("mode=plan sandbox=read-only"));
    chat.settings.permission_cli = Default::default();
    chat.switch_session(None);
    assert_eq!(chat.settings.permissions, Permissions::default());
    assert!(run(&mut chat, "mode")?.contains("preset=default"));
    Ok(())
}

#[test]
fn busy_permission_mode_queues_autosafe_applies_mid_turn_with_audit_and_blocks_full_access() -> Result<()> {
    use crate::permissions::Preset;
    if std::env::var_os("LYON_TEST_BUSY_PRESET").is_none() {
        let config = scratch("busy-preset-config")?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("busy_permission_mode_queues_autosafe_applies_mid_turn_with_audit_and_blocks_full_access")
            .env("LYON_TEST_BUSY_PRESET", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .status()?;
        std::fs::remove_dir_all(config)?;
        assert!(status.success());
        return Ok(());
    }
    let root = scratch("busy-preset")?;
    let (rt, mut chat) = chat(&root)?;
    let id = rt.block_on(chat.store.create("busy-preset"))?;
    chat.id = Some(id.clone());
    assert_eq!(chat.engine.pending_preset(), None);
    let before = chat.settings.permissions;
    let full = permission_mode(&mut chat, Some("full-access"), true, true).unwrap_err();
    assert!(full.to_string().contains("请等待队列完成后再切换"), "{full}");
    let unconfirmed = permission_mode(&mut chat, Some("full-access"), true, false).unwrap_err();
    assert!(unconfirmed.to_string().contains("full-access requires local confirmation"));
    assert_eq!(chat.engine.pending_preset(), None, "full-access is never queued");
    let queued = permission_mode(&mut chat, Some("autosafe"), true, false)?;
    assert!(queued.contains("已排入权限预设 autosafe，将在下一步工具授权前自动生效"), "{queued}");
    assert_eq!(chat.engine.pending_preset().map(|(p, _)| p), Some(Preset::AutoSafe));
    assert_eq!(chat.settings.permissions, before, "the session policy waits for the boundary");
    assert!(!chat.engine.effective_permissions(Some(id.as_str())).autosafe);
    // The next tool authorization inside the turn applies it, before the policy is read.
    rt.block_on(chat.engine.check_permission(&id, "shell", r#"{"command":"ls"}"#))?;
    assert_eq!(chat.engine.pending_preset(), None);
    assert!(chat.engine.effective_permissions(Some(id.as_str())).autosafe);
    assert!(chat.engine.effective_permissions(None).autosafe, "a detached child of the same turn sees it too");
    chat.sync_applied_preset();
    assert!(chat.settings.permissions.autosafe);
    assert_eq!(current_preset(&chat).map(|p| p.preset), Some(Preset::AutoSafe));
    assert_eq!(chat.engine.pending_preset(), None);
    assert!(permission_mode(&mut chat, None, false, false)?.contains("preset=autosafe"));
    let mut rows = Vec::new();
    for entry in std::fs::read_dir(chat.store.directory().join("execution-audit"))? {
        let log = std::fs::read_to_string(entry?.path())?;
        rows.extend(log.lines().map(serde_json::from_str::<Value>).collect::<std::result::Result<Vec<_>, _>>()?);
    }
    let queued_at = rows.iter().position(|r| r["setting"] == "session_preset" && r["outcome"] == "queued").expect("queued audit row");
    assert!(rows[queued_at..].iter().any(|r| r["setting"] == "session_preset" && r["outcome"] == "applied" && r["value"] == "autosafe"), "{rows:?}");
    drop(chat);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn fs_p2_g4_c04_3_permissions_check_reflects_autosafe_danger_and_keeps_deny_ask() -> Result<()> {
    use crate::permissions::Level;
    if std::env::var_os("LYON_TEST_C04_3").is_none() {
        let config = scratch("check-danger-config")?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("fs_p2_g4_c04_3_permissions_check_reflects_autosafe_danger_and_keeps_deny_ask")
            .env("LYON_TEST_C04_3", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .status()?;
        std::fs::remove_dir_all(config)?;
        assert!(status.success());
        return Ok(());
    }
    let root = scratch("check-danger")?;
    let (_rt, mut chat) = fixture_chat(&root, &root.join("db"), "http://127.0.0.1:1")?;
    let run = |chat: &mut Chat, arg: &str| execute(chat, "/permissions", arg, false);
    for tool in ["shell", "background_run"] {
        let prior = run(&mut chat, &format!("check {tool} rm -rf /"))?;
        assert!(prior.contains(&format!("{tool}: decision=ask mandatory=false")), "{prior}");
        assert!(!prior.contains("AutoSafe"), "{prior}");
    }
    run(&mut chat, "mode autosafe")?;
    for tool in ["shell", "background_run"] {
        let denied = run(&mut chat, &format!("check {tool} rm -rf /"))?;
        assert!(denied.contains(&format!("{tool}: decision=deny")), "{denied}");
        assert!(denied.contains("reason=AutoSafe [delete]: 拒绝递归删除根目录、用户目录或系统路径"), "{denied}");
        let allowed = run(&mut chat, &format!("check {tool} git status -sb"))?;
        assert!(allowed.contains(&format!("{tool}: decision=allow")), "{allowed}");
        assert!(!allowed.contains("reason="), "{allowed}");
        // [WIN-P0-10] The Windows destructive set is refused by name with its category, and
        // the read-only look-alikes stay allowed.
        for (command, category, reason) in [
            ("Stop-Computer -Force", "power", "拒绝关闭或重启主机"),
            ("Format-Volume -DriveLetter D", "disk", "拒绝格式化、清除或重新分区磁盘"),
            ("reg delete HKLM\\Software\\Foo /f", "registry", "拒绝删除注册表项或值"),
            ("bcdedit /set testsigning on", "boot", "拒绝修改启动配置数据 (BCD)"),
            ("vssadmin delete shadows /all", "backup", "拒绝删除卷影副本或其存储"),
            ("rd C:\\", "delete", "拒绝删除驱动器根目录或用户目录"),
        ] {
            let denied = run(&mut chat, &format!("check {tool} {command}"))?;
            assert!(denied.contains(&format!("{tool}: decision=deny")), "{command}: {denied}");
            assert!(denied.contains(&format!("reason=AutoSafe [{category}]: {reason}")), "{command}: {denied}");
        }
        for command in ["reg query HKLM\\Software", "bcdedit /enum", "vssadmin list shadows"] {
            let allowed = run(&mut chat, &format!("check {tool} {command}"))?;
            assert!(allowed.contains(&format!("{tool}: decision=allow")), "{command}: {allowed}");
            assert!(!allowed.contains("reason="), "{command}: {allowed}");
        }
    }
    // Ordinary deny and ask controls remain independent of AutoSafe.
    chat.settings.permissions.autosafe = false;
    chat.settings.permissions.shell = Level::Deny;
    let denied = run(&mut chat, "check shell rm -rf /")?;
    assert!(denied.contains("shell: decision=deny"), "{denied}");
    chat.settings.permissions.shell = Level::Ask;
    let asked = run(&mut chat, "check background_run rm -rf /")?;
    assert!(asked.contains("background_run: decision=ask mandatory=false"), "{asked}");
    // Global auto-approve shares the danger denial and reason.
    run(&mut chat, "global on")?;
    assert!(crate::permissions::global_auto());
    for tool in ["shell", "background_run"] {
        let denied = run(&mut chat, &format!("check {tool} shutdown now"))?;
        assert!(denied.contains(&format!("{tool}: decision=deny")), "{denied}");
        assert!(denied.contains("reason=AutoSafe [power]: 拒绝关闭或重启主机"), "{denied}");
    }
    run(&mut chat, "global off")?;
    assert!(!crate::permissions::global_auto());
    drop(chat);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn session_controls_do_not_escalate_startup_permissions() -> Result<()> {
    let rt = crate::runtime()?;
    let root = std::env::temp_dir().join(format!("lyon-controls-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let store = crate::store::Store::open(&root.join("sessions.db"))?;
    let settings = crate::Settings {
        overrides: crate::Overrides::default(),
        local: true,
        permissions: crate::permissions::Permissions::default(),
        session_policy: false,
        permission_cli: crate::permissions::Change::default(),
        root: root.clone(),
        tools: Some(Tools::new(&root, false, false)?),
        jobs: 2,
        schedule: crate::scheduler::Policy::fixed(2),
        compact_bytes: 1024,
        agents: 0,
        files: Vec::new(),
        effort: Effort::None,
        execution: Execution::Auto,
        thinking: true,
        model: crate::model::Model::new("http://127.0.0.1:1", None, "fixture")?,
        agent: None,
        hooks: crate::hooks::Hooks::default(),
    };
    let mut chat = Chat {
        preset: None,
        engine: settings.engine(&store)?,
        settings,
        store,
        id: None,
        runtime: rt.handle().clone(),
        envelope: Default::default(),
    };
    for (name, arg) in [
        ("/agents", "2048"),
        ("/effort", "high"),
        ("/thinking", "off"),
        ("/mode", "accept-edits"),
    ] {
        execute(&mut chat, name, arg, false)?;
    }
    for (name, arg) in [
        ("/agents", "2049"),
        ("/effort", "bad"),
        ("/mode", "invalid"),
        ("/thinking", "no"),
    ] {
        assert!(execute(&mut chat, name, arg, false).is_err());
    }
    assert!(execute(&mut chat, "/mode", "plan", true).is_err());
    let result = execute(&mut chat, "/settings", "", false)?;
    assert!(result.contains("mode accept-edits · effort high · thinking off"));
    assert!(result.contains(&chat.settings.sandbox_status()));
    assert!(execute(&mut chat, "/debug", "", false)?.contains(&chat.settings.sandbox_status()));
    assert!(
        result.contains("read allow · write allow · shell ask · web ask · mcp ask · agents 2048")
    );
    assert!(result.ends_with("使用 /permissions 打开权限配置编辑器"));
    execute(&mut chat, "/mode", "plan", false)?;
    let result = execute(&mut chat, "/permissions", "", false)?;
    assert!(result.contains("mode plan · effort high"));
    assert!(result.contains("\n计划模式 · 只读\n"));
    assert!(result.contains("read allow · write deny · shell deny · web deny · mcp deny"));
    assert!(result.contains(&format!(
        "项目 {}（不存在）",
        crate::permissions::project_path(&root).display()
    )));
    assert!(result.contains("\n全局 "));
    // `/effort` and `/thinking` only shape the next turn, so a running queue
    // leaves them open; every other switch still waits for it to drain.
    execute(&mut chat, "/effort", "high", true)?;
    execute(&mut chat, "/thinking", "on", true)?;
    execute(&mut chat, "/variants", "low", true)?;
    let result = execute(&mut chat, "/settings", "", false)?;
    assert!(result.contains("mode plan · effort low · thinking on"));
    assert!(execute(&mut chat, "/effort", "bad", true).is_err());
    assert!(execute(&mut chat, "/thinking", "maybe", true).is_err());
    for (name, arg) in [("/mode", "auto"), ("/agents", "2"), ("/cd", "/")] {
        assert!(
            execute(&mut chat, name, arg, true).is_err(),
            "{name} {arg} must wait while busy"
        );
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn update_runs_while_busy_and_takes_only_check() -> Result<()> {
    let root = std::env::temp_dir().join(format!("lyon-update-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let (rt, mut chat) = chat(&root)?;
    for busy in [false, true] {
        assert_eq!(
            execute(&mut chat, "/update", "later", busy)
                .unwrap_err()
                .to_string(),
            "用法：/update 或 /update check"
        );
    }
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn trust_command_persists_exact_roots_and_reloads_immediately() -> Result<()> {
    use crate::permissions::{Level, load, project_path, trusted};
    if std::env::var_os("LYON_TEST_TRUST").is_none() {
        let config = scratch("trust-config")?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("trust_command_persists_exact_roots_and_reloads_immediately")
            .env("LYON_TEST_TRUST", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .status()?;
        std::fs::remove_dir_all(config)?;
        assert!(status.success());
        return Ok(());
    }
    let root = scratch("trust")?;
    {
        let blocked = scratch("audit-blocked")?;
        let (_rt, mut chat) = fixture_chat(&blocked, &blocked.join("db"), "http://127.0.0.1:1")?;
        std::fs::write(blocked.join("execution-audit"), "blocked")?;
        crate::permissions::set_global_auto(true)?;
        execute(&mut chat, "/permissions", "global off", false)?;
        assert!(!crate::permissions::global_auto());
        assert!(execute(&mut chat, "/permissions", "global on", false).is_err());
        assert!(!crate::permissions::global_auto());
        assert!(execute(&mut chat, "/trust", "on", false).is_err());
        assert!(!trusted(&blocked)?);
        execute(&mut chat, "/permissions", "mode plan", false)?;
        assert!(chat.settings.execution == Execution::Plan);
        assert!(permission_mode(&mut chat, Some("full-access"), false, true).is_err());
        assert!(execute(&mut chat, "/mode", "auto", false).is_err());
        assert!(chat.settings.execution == Execution::Plan);
        drop(chat);
        std::fs::remove_dir_all(blocked)?;
    }
    let child = root.join("child");
    std::fs::create_dir(&child)?;
    std::fs::create_dir(root.join(".lyon"))?;
    std::fs::write(project_path(&root), r#"{"shell":"allow","read":"deny"}"#)?;
    let (_rt, mut chat) = chat(&root)?;
    assert!(execute(&mut chat, "/trust", "", false)?.contains("未信任"));
    assert!(execute(&mut chat, "/trust", "allow", true).is_err());
    assert!(execute(&mut chat, "/trust", "unknown", false).is_err());
    assert!(!trusted(&root)?);
    for (on, off) in [("allow", "revoke"), ("on", "off")] {
        execute(&mut chat, "/trust", on, false)?;
        assert!(execute(&mut chat, "/trust", "status", true)?.contains("已信任"));
        assert!(trusted(&child.join(".."))?);
        assert!(!trusted(&child)?);
        assert_eq!(chat.settings.permissions.shell, Level::Allow);
        assert_eq!(load(&root, &Default::default())?, chat.settings.permissions);
        execute(&mut chat, "/trust", off, false)?;
        assert!(!trusted(&root)?);
        assert_eq!(chat.settings.permissions.shell, Level::Ask);
        assert_eq!(chat.settings.permissions.read, Level::Deny);
    }
    chat.settings.session_policy = true;
    chat.settings.permissions.web = Level::Deny;
    execute(&mut chat, "/mode", "plan", false)?;
    execute(&mut chat, "/trust", "on", false)?;
    execute(&mut chat, "/trust", "off", false)?;
    assert!(chat.settings.execution == Execution::Plan);
    assert_eq!(chat.settings.permissions.web, Level::Deny);
    execute(&mut chat, "/trust", "on", false)?;
    std::fs::write(project_path(&root), "{")?;
    assert!(execute(&mut chat, "/trust", "off", false).is_err());
    assert!(!trusted(&root)?);
    assert_eq!(chat.settings.permissions.shell, Level::Deny);
    let audit = std::fs::read_dir(chat.store.directory().join("execution-audit"))?.next().unwrap()?;
    let log = std::fs::read_to_string(audit.path())?;
    let rows = log.lines().map(serde_json::from_str::<Value>).collect::<std::result::Result<Vec<_>, _>>()?;
    assert!(rows.iter().any(|r| r["setting"] == "trust" && r["outcome"] == "applied"));
    assert_eq!(rows.last().unwrap()["outcome"], "error");
    drop(chat);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn fs_p1_050_trust_revoke_refreshes_active_agent() -> Result<()> {
    const TEST: &str = "fs_p1_050_trust_revoke_refreshes_active_agent";
    if std::env::var_os("LYON_TEST_TRUST_AGENT").is_none() {
        let config = scratch("trust-agent-config")?;
        let home = scratch("trust-agent-home")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .arg(TEST)
            .env("LYON_TEST_TRUST_AGENT", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .env("HOME", &home)
            .output()?;
        std::fs::remove_dir_all(config)?;
        std::fs::remove_dir_all(home)?;
        assert!(
            output.status.success(),
            "trust fixture failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let root = scratch("trust-agent")?;
    let global = crate::agents::global_dir()?;
    std::fs::create_dir_all(&global)?;
    std::fs::write(
        global.join("shared.md"),
        "---\ndescription: global agent\nmode: plan\nread: allow\n---\nGLOBAL-INSTRUCTION\n",
    )?;
    std::fs::create_dir_all(root.join(".lyon/agents"))?;
    std::fs::write(
        root.join(".lyon/agents/shared.md"),
        "---\ndescription: project agent\n---\nPROJECT-STALE-INSTRUCTION\n",
    )?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let seen_thread = seen.clone();
    let stopped = stop.clone();
    let server = std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut bytes = Vec::new();
                    let mut header_end = None;
                    while header_end.is_none() {
                        let mut buf = [0u8; 1024];
                        match socket.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                bytes.extend_from_slice(&buf[..n]);
                                if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                                    header_end = Some(pos + 4);
                                }
                            }
                        }
                    }
                    let Some(header_end) = header_end else { continue };
                    let header = String::from_utf8_lossy(&bytes[..header_end]).to_string();
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while bytes.len() < header_end + length {
                        let mut buf = [0u8; 1024];
                        match socket.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => bytes.extend_from_slice(&buf[..n]),
                        }
                    }
                    let request = if bytes.len() >= header_end + length {
                        serde_json::from_slice::<Value>(&bytes[header_end..header_end + length]).ok()
                    } else {
                        None
                    };
                    if let Some(request) = &request {
                        seen_thread.lock().unwrap().push(request.clone());
                    }
                    let tag = request.as_ref()
                        .and_then(|body| body["messages"].as_array())
                        .and_then(|messages| messages.last())
                        .and_then(|last| {
                            (last["role"] == "user")
                                .then(|| last["content"].as_str())
                                .flatten()
                        })
                        .filter(|prompt| matches!(*prompt, "after" | "unchanged"));
                    let message = if let Some(tag) = tag {
                        json!({
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [
                                {"id": format!("{tag}-1"), "type": "function", "function": {
                                    "name": "list_dir", "arguments": "{\"path\":\".\"}"}},
                                {"id": format!("{tag}-2"), "type": "function", "function": {
                                    "name": "list_dir", "arguments": "{\"path\":\".\"}"}}
                            ]
                        })
                    } else {
                        json!({"role": "assistant", "content": "ok"})
                    };
                    let finish = if message["tool_calls"].is_array() { "tool_calls" } else { "stop" };
                    let body = json!({"choices":[{"index":0,"message":message,"finish_reason":finish}]}).to_string();
                    let _ = write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    let (_rt, mut chat) = fixture_chat(
        &root,
        &root.join("db"),
        &format!("http://{}/v1", addr),
    )?;
    execute(&mut chat, "/trust", "allow", false)?;
    execute(&mut chat, "/agents", "shared", false)?;
    assert_eq!(
        chat.settings.agent.as_ref().map(|agent| agent.prompt.as_str()),
        Some("PROJECT-STALE-INSTRUCTION")
    );
    assert_eq!(
        chat.engine.agent().map(|agent| agent.prompt),
        Some("PROJECT-STALE-INSTRUCTION".to_owned())
    );
    let id = chat.runtime.block_on(chat.store.create("trust-agent"))?;
    chat.id = Some(id.clone());
    chat.engine = chat.engine.with_max_tool_calls(1);
    // Unchanged trust and definition: no rebuild, so the explicit tool limit stays.
    execute(&mut chat, "/trust", "allow", false)?;
    assert_eq!(chat.engine.max_tool_calls(), 1);
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(256);
    chat.runtime.block_on(chat.engine.turn(&id, "unchanged", tx))?;
    let unchanged_requests = seen.lock().unwrap().clone();
    assert!(
        unchanged_requests.iter().any(|body| body.to_string().contains("本批超过工具调用上限")),
        "unchanged refresh keeps the explicit tool limit in behavior"
    );
    let system_contains = |requests: &[Value], needle: &str| {
        requests.iter().any(|body| {
            body["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "system"
                        && message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains(needle))
                })
            })
        })
    };
    assert!(
        system_contains(&unchanged_requests, "PROJECT-STALE-INSTRUCTION"),
        "first turn uses the project agent"
    );
    chat.engine.max_read_calls = Some(7);
    chat.engine.structured_tasks = true;
    seen.lock().unwrap().clear();
    execute(&mut chat, "/trust", "revoke", false)?;
    assert_eq!(chat.engine.max_read_calls, Some(7), "revoke keeps explicit read limit");
    assert!(chat.engine.structured_tasks, "revoke keeps structured output state");
    assert_eq!(
        chat.settings.agent.as_ref().map(|agent| agent.prompt.as_str()),
        Some("GLOBAL-INSTRUCTION"),
        "revoking trust refreshes the active agent in session settings"
    );
    assert_eq!(
        chat.engine.agent().map(|agent| agent.prompt),
        Some("GLOBAL-INSTRUCTION".to_owned()),
        "revoking trust refreshes the active agent in the engine"
    );
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(256);
    chat.runtime.block_on(chat.engine.turn(&id, "after", tx))?;
    let after_requests = seen.lock().unwrap().clone();
    assert!(
        system_contains(&after_requests, "GLOBAL-INSTRUCTION"),
        "next turn uses the global agent"
    );
    assert!(
        system_contains(&after_requests, "Plan first."),
        "the stricter global agent permission cap still applies"
    );
    assert!(
        !system_contains(&after_requests, "PROJECT-STALE-INSTRUCTION"),
        "next turn has no stale project instructions"
    );
    assert!(
        after_requests.iter().any(|body| body.to_string().contains("本批超过工具调用上限")),
        "changed-definition rebuild keeps the explicit tool limit in behavior"
    );
    assert_eq!(chat.engine.max_tool_calls(), 1, "revoke keeps explicit tool limit");
    let has_tool = |requests: &[Value], name: &str| {
        requests.iter().any(|body| {
            body["tools"].as_array().is_some_and(|tools| {
                tools.iter().any(|tool| tool["function"]["name"] == name)
            })
        })
    };
    chat.settings.permissions.read = crate::permissions::Level::Deny;
    let base_permissions = chat.settings.permissions;
    seen.lock().unwrap().clear();
    execute(&mut chat, "/thinking", "off", false)?;
    assert!(!chat.settings.thinking);
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(256);
    chat.runtime.block_on(chat.engine.turn(&id, "thinking-off", tx))?;
    let thinking_off = seen.lock().unwrap().clone();
    assert!(system_contains(&thinking_off, "Plan first."), "settings-only options keep the agent plan cap");
    assert!(system_contains(&thinking_off, "GLOBAL-INSTRUCTION"));
    assert!(
        !has_tool(&thinking_off, "read_file"),
        "an agent allow cap does not lift a denied session read level"
    );
    assert_eq!(chat.settings.permissions, base_permissions);
    seen.lock().unwrap().clear();
    execute(&mut chat, "/agents", "off", false)?;
    assert_eq!(chat.settings.permissions, base_permissions, "agents off keeps the session base");
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(256);
    chat.runtime.block_on(chat.engine.turn(&id, "agent-off", tx))?;
    let agent_off = seen.lock().unwrap().clone();
    assert!(!system_contains(&agent_off, "Plan first."), "agents off removes the agent plan cap");
    assert!(!system_contains(&agent_off, "GLOBAL-INSTRUCTION"));
    assert!(!has_tool(&agent_off, "read_file"), "the session denied read level remains");
    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn fs_p1_050_trust_revoke_missing_model_does_not_retain_project_agent() -> Result<()> {
    const TEST: &str = "fs_p1_050_trust_revoke_missing_model_does_not_retain_project_agent";
    if std::env::var_os("LYON_TEST_TRUST_MISSING_MODEL").is_none() {
        let config = scratch("trust-missing-config")?;
        let home = scratch("trust-missing-home")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .arg(TEST)
            .env("LYON_TEST_TRUST_MISSING_MODEL", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .env("HOME", &home)
            .output()?;
        std::fs::remove_dir_all(config)?;
        std::fs::remove_dir_all(home)?;
        assert!(
            output.status.success(),
            "missing-model fixture failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    #[allow(clippy::type_complexity)]
    fn seen_server() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let seen_thread = seen.clone();
        let stopped = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut bytes = Vec::new();
                        let mut header_end = None;
                        while header_end.is_none() {
                            let mut buf = [0u8; 1024];
                            match socket.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    bytes.extend_from_slice(&buf[..n]);
                                    if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                                        header_end = Some(pos + 4);
                                    }
                                }
                            }
                        }
                        let Some(header_end) = header_end else { continue };
                        let header = String::from_utf8_lossy(&bytes[..header_end]).to_string();
                        let length = header.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        }).unwrap_or(0);
                        while bytes.len() < header_end + length {
                            let mut buf = [0u8; 1024];
                            match socket.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => bytes.extend_from_slice(&buf[..n]),
                            }
                        }
                        if bytes.len() >= header_end + length
                            && let Ok(body) =
                                serde_json::from_slice::<Value>(&bytes[header_end..header_end + length])
                        {
                            seen_thread.lock().unwrap().push(body);
                        }
                        let body = json!({"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}).to_string();
                        let _ = write!(
                            socket,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{}/v1", addr), seen, stop, handle)
    }
    let root = scratch("trust-missing")?;
    let config = crate::platform::config_root()?;
    let global = crate::agents::global_dir()?;
    std::fs::create_dir_all(&global)?;
    std::fs::write(
        global.join("shared.md"),
        "---\ndescription: global agent\nmodel: missing-profile\n---\nGLOBAL-INSTRUCTION\n",
    )?;
    std::fs::create_dir_all(root.join(".lyon/agents"))?;
    std::fs::write(
        root.join(".lyon/agents/shared.md"),
        "---\ndescription: project agent\nmodel: project-endpoint\n---\nPROJECT-STALE-INSTRUCTION\n",
    )?;
    let (project_url, project_seen, project_stop, project_server) = seen_server();
    let (session_url, session_seen, session_stop, session_server) = seen_server();
    std::fs::write(
        config.join("profiles.json"),
        serde_json::to_vec(&json!({"profiles": {"project-endpoint": {
            "base_url": project_url,
            "model": "fixture"
        }}}))?,
    )?;
    std::fs::write(
        config.join("trusted.json"),
        serde_json::to_vec(&vec![root.canonicalize()?])?,
    )?;
    let (_rt, mut chat) = fixture_chat(&root, &root.join("db"), &session_url)?;
    execute(&mut chat, "/agents", "shared", false)?;
    assert_eq!(
        chat.engine.agent().map(|agent| agent.prompt),
        Some("PROJECT-STALE-INSTRUCTION".to_owned())
    );
    let id = chat.runtime.block_on(chat.store.create("trust-missing"))?;
    chat.id = Some(id.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(256);
    chat.runtime.block_on(chat.engine.turn(&id, "before", tx))?;
    assert_eq!(project_seen.lock().unwrap().len(), 1, "project endpoint served the project agent");
    assert!(session_seen.lock().unwrap().is_empty());
    let notice = execute(&mut chat, "/trust", "revoke", false)?;
    assert!(notice.contains("未信任工作区"), "{notice}");
    assert!(!crate::permissions::trusted(&root)?, "revoke is persisted");
    assert!(
        chat.settings.agent.is_none(),
        "an unloadable global replacement must not retain the project agent in settings"
    );
    assert!(
        chat.engine.agent().is_none(),
        "an unloadable global replacement must not retain the project agent in the engine"
    );
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(256);
    chat.runtime.block_on(chat.engine.turn(&id, "after", tx))?;
    assert_eq!(project_seen.lock().unwrap().len(), 1, "revoked project endpoint receives no request");
    {
        let session_requests = session_seen.lock().unwrap();
        assert_eq!(session_requests.len(), 1, "the session endpoint serves the next turn");
        let system = session_requests[0]["messages"][0]["content"].as_str().unwrap_or_default();
        assert!(
            !system.contains("PROJECT-STALE-INSTRUCTION"),
            "the rebuilt session engine has no stale project prompt: {system}"
        );
    }

    // A fallback rebuild that itself fails must still deny tools and keep the
    // session model, never the revoked project route.
    execute(&mut chat, "/trust", "allow", false)?;
    execute(&mut chat, "/agents", "shared", false)?;
    chat.settings.jobs = 0;
    let notice = execute(&mut chat, "/trust", "revoke", false)?;
    assert!(notice.contains("未信任工作区"), "{notice}");
    assert!(!crate::permissions::trusted(&root)?);
    assert!(chat.settings.agent.is_none());
    assert!(chat.engine.agent().is_none());
    assert_eq!(chat.settings.jobs, 1, "fail closed repairs the invalid rebuild job count");
    assert_eq!(chat.settings.permissions.read, crate::permissions::Level::Deny);
    assert!(chat.settings.execution == Execution::Plan);
    let project_requests = project_seen.lock().unwrap().len();
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(256);
    chat.runtime.block_on(chat.engine.turn(&id, "failclosed", tx))?;
    assert_eq!(project_seen.lock().unwrap().len(), project_requests, "fail closed never uses the project endpoint");
    {
        let session_requests = session_seen.lock().unwrap();
        assert_eq!(session_requests.len(), 2, "fail closed still uses the session model");
        let request = session_requests.last().unwrap();
        let system = request["messages"][0]["content"].as_str().unwrap_or_default();
        assert!(!system.contains("PROJECT-STALE-INSTRUCTION"), "{system}");
        assert!(
            request["tools"].as_array().is_none_or(|tools| tools.is_empty()),
            "fail closed advertises no tools: {}",
            request["tools"]
        );
    }
    project_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    session_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = project_server.join();
    let _ = session_server.join();
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn fs_p1_050_trust_refresh_skips_unchanged_definitions() -> Result<()> {
    const TEST: &str = "fs_p1_050_trust_refresh_skips_unchanged_definitions";
    if std::env::var_os("LYON_TEST_TRUST_SKIP").is_none() {
        let config = scratch("trust-skip-config")?;
        let home = scratch("trust-skip-home")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .arg(TEST)
            .env("LYON_TEST_TRUST_SKIP", "1")
            .env("XDG_CONFIG_HOME", &config)
            .env("APPDATA", &config)
            .env("HOME", &home)
            .output()?;
        std::fs::remove_dir_all(config)?;
        std::fs::remove_dir_all(home)?;
        assert!(
            output.status.success(),
            "skip fixture failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let root = scratch("trust-skip")?;
    let config = crate::platform::config_root()?;
    let global = crate::agents::global_dir()?;
    std::fs::create_dir_all(&global)?;
    std::fs::write(
        global.join("shared.md"),
        "---\ndescription: global agent\n---\nGLOBAL-INSTRUCTION\n",
    )?;
    std::fs::write(
        config.join("trusted.json"),
        serde_json::to_vec(&vec![root.canonicalize()?])?,
    )?;
    let (_rt, mut chat) = fixture_chat(&root, &root.join("db"), "http://127.0.0.1:1")?;
    execute(&mut chat, "/agents", "shared", false)?;
    chat.engine.max_read_calls = Some(7);
    chat.engine.structured_tasks = true;
    execute(&mut chat, "/trust", "revoke", false)?;
    assert_eq!(chat.engine.max_read_calls, Some(7));
    assert!(chat.engine.structured_tasks);
    chat.engine.max_read_calls = Some(9);
    execute(&mut chat, "/trust", "revoke", false)?;
    assert_eq!(chat.engine.max_read_calls, Some(9), "unchanged trust does not rebuild");
    std::fs::create_dir_all(root.join(".lyon/agents"))?;
    std::fs::write(
        root.join(".lyon/agents/shared.md"),
        "---\ndescription: project agent\n---\nPROJECT-INSTRUCTION\n",
    )?;
    let default_tool_limit = chat.engine.max_tool_calls();
    execute(&mut chat, "/trust", "allow", false)?;
    // The trust change refreshes the project agent, then a repeated allow keeps it.
    assert_eq!(
        chat.engine.agent().map(|agent| agent.prompt),
        Some("PROJECT-INSTRUCTION".to_owned())
    );
    assert_eq!(chat.engine.max_read_calls, Some(9), "changed definition keeps read limit");
    assert_eq!(
        chat.engine.max_tool_calls(),
        default_tool_limit,
        "a default tool limit is not turned into an explicit override"
    );
    chat.engine.max_read_calls = Some(13);
    chat.engine.structured_tasks = true;
    execute(&mut chat, "/trust", "allow", false)?;
    assert_eq!(chat.engine.max_read_calls, Some(13), "unchanged definition does not rebuild");
    assert!(chat.engine.structured_tasks);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn cd_and_open_reload_permissions_before_switching_and_keep_cli() -> Result<()> {
    use crate::permissions::{Level, Mode, project_path};
    let root = scratch("switch-permissions")?;
    let other = root.join("other");
    for dir in [&root, &other] {
        std::fs::create_dir_all(dir.join(".lyon"))?;
    }
    std::fs::write(
        project_path(&other),
        r#"{"mode":"plan","write":"deny","web":"deny"}"#,
    )?;
    std::fs::write(
        project_path(&root),
        r#"{"mode":"auto","shell":"deny","web":"deny"}"#,
    )?;
    let (rt, mut chat) = chat(&root)?;
    chat.settings.hooks = crate::hooks::Hooks::parse(
        br#"{"pre_tool":[{"tool":"shell","command":"pwd > hook-cwd"}]}"#,
    )?
    .in_workspace(&root);
    let check_cwd = |chat: &Chat, expected: &Path| -> Result<()> {
        let hooks = chat.engine.hooks();
        assert_eq!(
            rt.block_on(hooks.run(crate::hooks::HookEvent::PreTool, "shell", "{}", None)),
            None
        );
        assert_eq!(
            std::fs::read_to_string(expected.join("hook-cwd"))?.trim(),
            expected.to_str().unwrap()
        );
        Ok(())
    };
    chat.settings.permission_cli.web = Some(Level::Allow);
    execute(&mut chat, "/cd", "other", false)?;
    check_cwd(&chat, &other)?;
    assert_eq!(chat.settings.permissions.write, Level::Deny);
    assert_eq!(chat.settings.permissions.web, Level::Allow);
    assert!(chat.settings.execution == Execution::Plan);
    execute(&mut chat, "/open", "..", false)?;
    check_cwd(&chat, &root)?;
    let levels = chat.settings.permissions;
    assert_eq!(levels.shell, Level::Deny);
    assert_eq!(levels.web, Level::Allow);
    assert_eq!(levels.mode, Mode::Auto);
    assert!(chat.settings.execution == Execution::Auto);
    let id = chat.id.clone();
    std::fs::write(project_path(&other), "{")?;
    for name in ["/cd", "/open"] {
        assert!(execute(&mut chat, name, "other", false).is_err());
        assert_eq!(chat.id, id);
        assert_eq!(chat.settings.root, root);
        assert_eq!(chat.settings.permissions, levels);
    }
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn cd_drops_pending_files_with_a_notice() -> Result<()> {
    let root = std::env::temp_dir().join(format!("lyon-cd-{}", std::process::id()));
    std::fs::create_dir_all(root.join("other"))?;
    let (_rt, mut chat) = chat(&root)?;
    chat.settings.files = vec!["notes.txt".into(), "shot.png".into()];
    let out = execute(&mut chat, "/cd", "other", false)?;
    assert_eq!(
        out,
        format!(
            "工作目录：{}（已丢弃 2 个未发送的 -f 附件）",
            root.join("other").canonicalize()?.display()
        )
    );
    assert!(chat.settings.files.is_empty());
    assert_eq!(
        execute(&mut chat, "/cd", "..", false)?,
        format!("工作目录：{}", root.canonicalize()?.display())
    );
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn fs_p2_g4_c02_1_hardened_git() -> Result<()> {
    // The binary is a fixed system path where one exists, never a bare name a
    // workspace could shadow; the null device is the platform's own.
    let git = git_binary();
    assert!(!git.contains("./") && !git.starts_with('~'), "{git}");
    #[cfg(unix)]
    assert!(
        std::path::Path::new("/usr/bin/git").is_file() == (git == "/usr/bin/git"),
        "{git}"
    );
    #[cfg(windows)]
    assert!(git.ends_with("git.exe"), "{git}");
    assert_eq!(
        crate::platform::null_device(),
        if cfg!(windows) { "NUL" } else { "/dev/null" }
    );
    // A real run reads no configuration of the user or the machine: a global
    // file that would fail the command is ignored.
    let root = scratch("hardened-git")?;
    let global = root.join("gitconfig");
    std::fs::write(&global, "[init]\n\tdefaultBlob = missing\n")?;
    let run = hardened_git(
        &root,
        &["init", "--quiet"],
        true,
        Some(Duration::from_secs(20)),
    )?;
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(run.stderr.as_deref().unwrap_or_default())
    );
    assert!(
        run.stderr.as_deref().unwrap_or_default().is_empty(),
        "{}",
        String::from_utf8_lossy(run.stderr.as_deref().unwrap_or_default())
    );
    assert!(root.join(".git").is_dir());
    // Hooks under the repository are never run: the hooks path points at the
    // null device, so a committed pre-commit script stays inert.
    std::fs::create_dir_all(root.join(".git").join("hooks"))?;
    std::fs::write(root.join(".git").join("hooks").join("pre-commit"), "#!/bin/sh\ntouch hook-ran\n")?;
    hardened_git(&root, &["-c", "user.name=t", "-c", "user.email=t@e", "commit", "--allow-empty", "-m", "x"], true, None)?;
    assert!(!root.join("hook-ran").exists());
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn fs_p2_g4_c02_2_cd_tilde_home() -> Result<()> {
    let root = scratch("cd-tilde")?;
    let (rt, mut chat) = chat(&root)?;
    let home = crate::platform::home().expect("test machine has a home");
    let home = home.canonicalize().unwrap_or(home);
    let out = execute(&mut chat, "/cd", "~", false)?;
    assert_eq!(out, format!("工作目录：{}", home.display()));
    assert_eq!(chat.settings.root, home, "~ is platform::home()");
    assert_eq!(execute(&mut chat, "/cd", "~/", false)?, out, "trailing slash is the same");
    assert!(execute(&mut chat, "/cd", "~/lyon-does-not-exist-{}", false).is_err());
    assert_eq!(chat.settings.root, home, "a failed /cd keeps the root");
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn project_commands_switch_without_exposing_sessions_from_other_roots() -> Result<()> {
    let root = std::env::temp_dir().join(format!("lyon-project-{}", std::process::id()));
    std::fs::create_dir_all(root.join("new project"))?;
    let (rt, mut chat) = chat(&root)?;
    chat.store = chat.store.in_directory(&root)?;
    let first = rt.block_on(chat.store.create("first"))?;
    chat.id = Some(first.clone());
    assert!(execute(&mut chat, "/projects", "new project", true).is_err());
    assert_eq!(chat.id.as_deref(), Some(first.as_str()));
    execute(&mut chat, "/project", "new project", false)?;
    let second = chat.id.as_deref().unwrap();
    assert_ne!(second, first);
    assert!(rt.block_on(chat.store.load(&first)).is_err());
    assert_eq!(rt.block_on(chat.store.list())?.len(), 1);
    let listing = execute(&mut chat, "/projects", "", false)?;
    assert!(
        listing.contains(&format!(
            "\n{}\n{}\n",
            root.join("new project").display(),
            root.display()
        )),
        "{listing}"
    );
    execute(&mut chat, "/open", "..", false)?;
    assert_eq!(chat.settings.root, root.canonicalize()?);
    assert!(execute(&mut chat, "/debug", "", false)?.contains("不显示凭据"));
    execute(&mut chat, "/variants", "high", false)?;
    assert_eq!(chat.settings.effort, Effort::High);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn local_write_gates_and_export57() -> Result<()> {
    use crate::permissions::Level;
    let root = scratch("local-write57")?;
    let (rt, mut chat) = chat(&root)?;
    let id = rt.block_on(chat.store.create("session"))?;
    rt.block_on(chat.store.append(&id, 0, &[
        json!({"role":"user","content":"prompt"}),
        json!({"role":"assistant","content":"done token=PRIVATE57", "reasoning_content":"DRAFT57"}),
    ]))?;
    chat.id = Some(id);
    for (mode, write, sandbox) in [
        (Execution::Plan, Level::Allow, crate::sandbox::SandboxPolicy::Off),
        (Execution::Auto, Level::Deny, crate::sandbox::SandboxPolicy::Off),
        (Execution::Auto, Level::Ask, crate::sandbox::SandboxPolicy::WorkspaceWrite),
        (Execution::Auto, Level::Allow, crate::sandbox::SandboxPolicy::ReadOnly),
    ] {
        chat.settings.execution = mode;
        chat.settings.permissions.write = write;
        chat.settings.permissions.sandbox = sandbox;
        assert!(execute(&mut chat, "/export", "safe.md", false).is_err());
        assert!(!root.join("safe.md").exists());
        for op in ["install", "update", "remove", "uninstall"] {
            let err = execute(&mut chat, "/plugins", &format!("{op} local57"), false).unwrap_err();
            assert!(err.to_string().contains("写入授权"), "{err}");
        }
    }
    chat.settings.permissions.sandbox = crate::sandbox::SandboxPolicy::WorkspaceWrite;
    assert!(execute(&mut chat, "/plugins", "install local57", true).is_err());
    execute(&mut chat, "/export", "safe.md", false)?;
    let text = std::fs::read_to_string(root.join("safe.md"))?;
    assert!(text.contains("prompt") && text.contains("done"));
    assert!(!text.contains("PRIVATE57") && !text.contains("DRAFT57"));
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn plugins_lists_and_reloads_native_lyon_extensions() -> Result<()> {
    let root = std::env::temp_dir().join(format!("lyon-test-plugins-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;
    let (_rt, mut chat) = chat(&root)?;
    for arg in ["", "list"] {
        let out = native_plugins(&mut chat, arg, false)?;
        assert!(out.contains("Lyon 扩展"));
        assert!(out.contains("Skills："));
        assert!(out.contains("MCP："));
        assert!(!out.contains("OpenCode"));
    }
    let reloaded = native_plugins(&mut chat, "reload", false)?;
    assert!(reloaded.contains("Lyon 扩展（已重载）"));
    assert!(native_plugins(&mut chat, "reload", true).is_err());
    for arg in ["unknown", "list extra", "add foo"] {
        assert!(native_plugins(&mut chat, arg, false).is_err());
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

/// A chat whose store lives in `store`, apart from the working directory `root`,
/// the way a project and its session database are laid out.
fn chat_at(root: &Path, store: &Path) -> Result<(tokio::runtime::Runtime, Chat)> {
    fixture_chat(root, store, "http://127.0.0.1:1")
}

fn chat(root: &Path) -> Result<(tokio::runtime::Runtime, Chat)> {
    chat_at(root, &root.join("sessions.db"))
}

fn task_record(tasks: Value) -> [Value; 2] {
    [
        json!({"role":"assistant","tool_calls":[{"id":"a","function":{
            "name":"update_tasks","arguments":json!({"tasks":tasks}).to_string()}}]}),
        json!({"role":"tool","tool_call_id":"a","content":"Task checklist updated."}),
    ]
}

#[test]
fn tasks_command_interruption_busy_and_later_reply() -> Result<()> {
    let root = scratch("tasks-interrupted")?;
    let (rt, mut chat) = chat(&root)?;
    let id = rt.block_on(chat.store.create("tasks"))?;
    chat.id = Some(id.clone());
    let mut history = task_record(json!([
        {"text":"准备","status":"completed"}, {"text":"检查","status":"in_progress"}
    ])).to_vec();
    history.extend([
        json!({"role":"assistant","lyon_interruption":"cancelled","content":"private-error"}),
        json!({"role":"assistant","content":"上次回合意外中断。请核对实际结果，避免重复执行。running 表示结果未知。tool: running (private-args)"}),
        json!({"role":"user","content":"进度？"}),
        json!({"role":"assistant","content":"[已取消]","lyon_interruption":"cancelled"}),
    ]);
    rt.block_on(chat.store.append(&id, 0, &history))?;
    let recovered = checklist(&history[..4], false)?;
    assert!(recovered.contains("结果未知") && !recovered.contains("private"));
    let idle = execute(&mut chat, "/tasks", "", false)?;
    assert!(idle.contains("上次记录") && idle.contains("当前空闲"), "{idle}");
    assert!(idle.contains("中断") && idle.contains("结果未知"));
    assert!(idle.contains("已完成 1/2") && idle.contains("下一项：检查"));
    assert!(idle.contains("☑ 准备\n◐ 检查") && !idle.contains("private"));
    let busy = execute(&mut chat, "/tasks", "", true)?;
    assert!(busy.contains("会话忙碌") && !busy.contains("中断"));
    use crate::terminal::{Command::Local, command_busy};
    let attached = command_busy(Local("/tasks"), false, true);
    assert_eq!(execute(&mut chat, "/tasks", "", attached)?, busy);
    assert!(!command_busy(Local("/diff"), false, true));
    assert!(command_busy(Local("/tasks"), true, false));
    rt.block_on(chat.store.append(&id, history.len(), &[
        json!({"role":"user","content":"继续"}), json!({"role":"assistant","content":"已核对"}),
    ]))?;
    let later = execute(&mut chat, "/tasks", "", false)?;
    assert!(later.contains("上次记录") && !later.contains("中断") && !later.contains("结果未知"));
    Ok(())
}

#[test]
fn tasks_command_empty_and_closed_items() -> Result<()> {
    assert_eq!(checklist(&task_record(json!([])), false)?, "暂无任务清单");
    let root = scratch("tasks-closed")?;
    let (rt, mut chat) = chat(&root)?;
    let id = rt.block_on(chat.store.create("tasks"))?;
    chat.id = Some(id.clone());
    assert_eq!(execute(&mut chat, "/tasks", "", false)?, "暂无任务清单");
    rt.block_on(chat.store.append(&id, 0, &task_record(json!([
        {"text":"取消项","status":"cancelled"}, {"text":"跳过项","status":"skipped"}
    ]))))?;
    let closed = execute(&mut chat, "/tasks", "", false)?;
    assert!(closed.contains("已完成 0/2") && closed.contains("取消或跳过 2"), "{closed}");
    assert!(!closed.contains("下一项") && closed.contains("⊘ 取消项"));
    assert!(closed.lines().any(|line| line == "⊘ 跳过项"), "{closed}");
    Ok(())
}

#[test]
fn workflow_ask_is_per_node_and_rechecks_rules_on_approval() -> Result<()> {
    use crate::permissions::Level;
    use std::fs;
    let root = scratch("workflow-ask")?;
    let dir = root.join("runs");
    let (_rt, mut chat) = chat(&root)?;
    chat.settings.permissions.sandbox = crate::sandbox::SandboxPolicy::Off;
    fs::create_dir(root.join(".lyon"))?;
    let rules = root.join(".lyon/permission-rules.json");
    fs::write(
        root.join("spec.json"),
        r#"{"nodes":[{"id":"a","command":"printf a >> marker"},{"id":"b","command":"printf b >> marker"}]}"#,
    )?;
    let marker = root.join("marker");
    let report = workflow_in(&chat, "run spec.json", &dir)?;
    let approve = |text: &str, id: &str| -> String {
        text.lines()
            .filter_map(|line| line.split_once("/workflow approve "))
            .find(|(_, args)| args.split_whitespace().nth(1) == Some(id))
            .map(|(_, args)| format!("approve {args}"))
            .expect("copyable approval")
    };
    let a = approve(&report, "a");
    let b = approve(&report, "b");
    let run_id = a.split_whitespace().nth(1).unwrap();
    let resume = format!("resume {run_id}");
    assert!(report.contains("printf a >> marker"));
    workflow_in(&chat, &resume, &dir)?;
    assert!(workflow_in(&chat, &format!("approve {run_id} a"), &dir).is_err());
    assert!(workflow_in(&chat, &a.replace(" a ", " b "), &dir).is_err());
    let original = crate::workflow::load_run(&dir, run_id)?;
    let mut changed = original.clone();
    changed.spec.nodes[0].command = "touch unexpected".into();
    crate::workflow::save_run(&dir, &changed)?;
    assert!(workflow_in(&chat, &a, &dir).is_err());
    assert!(!root.join("unexpected").exists());
    crate::workflow::save_run(&dir, &original)?;
    assert!(!marker.exists());
    let report = workflow_in(&chat, &a, &dir)?;
    assert_eq!(fs::read_to_string(&marker)?, "a");
    assert_eq!(approve(&report, "b"), b);
    assert!(workflow_in(&chat, &a, &dir).is_err());

    chat.settings.permissions.shell = Level::Allow;
    fs::write(&rules, r#"{"deny":["command(printf b >> marker)"]}"#)?;
    for action in ["run spec.json", &resume, &b] {
        assert!(workflow_in(&chat, action, &dir).is_err());
    }
    fs::write(&rules, r#"{"ask":["command(printf b >> marker)"]}"#)?;
    assert_eq!(approve(&workflow_in(&chat, &resume, &dir)?, "b"), b);
    assert_eq!(fs::read_to_string(&marker)?, "a");
    workflow_in(&chat, &b, &dir)?;
    assert_eq!(fs::read_to_string(&marker)?, "ab");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn ctr01_read_checks_policy_and_live_file_rules() -> Result<()> {
    use crate::permissions::Level;
    use std::fs;
    let root = scratch("read-policy")?;
    let (_rt, mut chat) = chat(&root)?;
    fs::create_dir(root.join("folder"))?;
    fs::create_dir(root.join(".lyon"))?;
    fs::write(root.join("folder/sample.txt"), "READ42")?;
    let rules = root.join(".lyon/permission-rules.json");
    let path = "folder/sample.txt";
    assert!(execute(&mut chat, "/read", path, false)?.contains("READ42"));
    for level in [Level::Deny, Level::Ask] {
        chat.settings.permissions.read = level;
        assert!(execute(&mut chat, "/read", path, false).is_err());
    }
    chat.settings.permissions.read = Level::Allow;
    for rule in [r#"{"deny":["read_file(folder)"]}"#, r#"{"ask":["read_file(folder/sample.txt)"]}"#, "{"] {
        fs::write(&rules, rule)?;
        for alias in [path, "./folder/sample.txt", "folder//./sample.txt"] {
            assert!(!execute(&mut chat, "/read", alias, false).unwrap_err().to_string().contains("READ42"));
        }
    }
    fs::remove_file(rules)?;
    assert!(execute(&mut chat, "/read", path, false)?.contains("READ42"));
    assert!(execute(&mut chat, "/read", "../sample.txt", false).is_err());
    drop(chat);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn workflow_blocks_before_read_execution_or_gate_commit() -> Result<()> {
    use crate::{permissions::Level, sandbox::SandboxPolicy};
    use std::fs;
    let root = scratch("workflow-gate")?;
    let dir = root.join("runs");
    let (_rt, mut chat) = chat(&root)?;
    let spec = root.join("spec.json");
    fs::write(
        &spec,
        r#"{"nodes":[{"id":"gate","kind":"approval"},{"id":"next","depends_on":["gate"],"command":"touch marker"}]}"#,
    )?;
    // A link to the spec is refused like a spec outside the directory; it is made
    // only where a test can make one.
    #[cfg(unix)]
    std::os::unix::fs::symlink(&spec, root.join("link.json"))?;
    for action in ["run ../spec.json", "run link.json", "resume ../run"] {
        assert!(workflow_in(&chat, action, &dir).is_err());
    }
    fs::create_dir(root.join(".lyon"))?;
    let rules = root.join(".lyon/permission-rules.json");
    fs::write(&rules, r#"{"deny":["read_file(spec.json)"]}"#)?;
    assert!(workflow_in(&chat, "run --approve-read ./spec.json", &dir).is_err());
    fs::write(&rules, r#"{"ask":["read_file(spec.json)"]}"#)?;
    assert!(workflow_in(&chat, "run spec.json", &dir).is_err());
    assert!(!dir.exists());
    workflow_in(&chat, "run --approve-read spec.json", &dir)?;
    let run = crate::workflow::list_runs(&dir).pop().unwrap();
    let id = &run.run_id;
    let path = dir.join(format!("{id}.json"));
    let before = fs::read(&path)?;
    let approve = format!("approve {id} gate");
    fs::remove_file(&rules)?;
    for (execution, sandbox, shell) in [
        (Execution::Plan, SandboxPolicy::Off, Level::Allow),
        (Execution::Auto, SandboxPolicy::ReadOnly, Level::Allow),
        (Execution::Auto, SandboxPolicy::Off, Level::Deny),
    ] {
        chat.settings.execution = execution;
        chat.settings.permissions.sandbox = sandbox;
        chat.settings.permissions.shell = shell;
        for action in ["run spec.json", &format!("resume {id}"), &approve] {
            assert!(workflow_in(&chat, action, &dir).is_err());
        }
        assert!(workflow_in(&chat, "list", &dir)?.contains(id));
        assert_eq!(fs::read(&path)?, before);
    }
    chat.settings.permissions.shell = Level::Ask;
    let result = workflow_in(&chat, &approve, &dir)?;
    assert!(result.contains(&format!("/workflow approve {id} next ")));
    assert!(!root.join("marker").exists());
    fs::remove_dir_all(root)?;
    Ok(())
}

/// A fresh directory below the temp dir, named after this process and `what`.
fn scratch(what: &str) -> Result<PathBuf> {
    let path = std::env::temp_dir()
        .canonicalize()?
        .join(format!("lyon-commands-{what}-{}", std::process::id()));
    std::fs::create_dir(&path)?;
    Ok(path)
}

/// Runs git in `root` with no configuration of the machine, so a fixture is the
/// same everywhere; its stdout is returned.
fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("/usr/bin/git")
        .current_dir(root)
        .args(args)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Lyon")
        .env("GIT_AUTHOR_EMAIL", "lyon@example")
        .env("GIT_COMMITTER_NAME", "Lyon")
        .env("GIT_COMMITTER_EMAIL", "lyon@example")
        .env("PATH", "/usr/bin:/bin")
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[test]
fn pin_and_unpin_the_current_or_a_named_session() -> Result<()> {
    let root = scratch("pins")?;
    let (rt, mut chat) = chat(&root)?;
    let soft = "当前还没有会话可置顶，发送一条消息或用 /resume 选择";
    for name in ["/pin", "/unpin"] {
        assert_eq!(
            execute(&mut chat, name, "", false)?,
            soft,
            "{name} without a session"
        );
        assert_eq!(
            execute(&mut chat, name, "missing", false)?,
            "未找到会话 missing，可用 /resume 查看"
        );
    }
    let first = rt.block_on(chat.store.create("first"))?;
    let second = rt.block_on(chat.store.create(""))?;
    assert_eq!(execute(&mut chat, "/pin", &first, false)?, "已置顶 first");
    assert_eq!(
        execute(&mut chat, "/pin", &first, false)?,
        "已置顶 first",
        "idempotent"
    );
    assert_eq!(
        rt.block_on(chat.store.list())?[0].0,
        first,
        "the older session leads"
    );
    chat.id = Some(second.clone());
    assert_eq!(
        execute(&mut chat, "/pin", "  ", true)?,
        format!("已置顶 {second}"),
        "the current session by default, its id for a title, also while busy"
    );
    assert_eq!(
        rt.block_on(chat.store.list())?,
        [
            (second.clone(), String::new()),
            (first.clone(), "first".into())
        ]
    );
    assert_eq!(
        execute(&mut chat, "/unpin", "", false)?,
        format!("已取消置顶 {second}")
    );
    assert_eq!(
        execute(&mut chat, "/unpin", &first, false)?,
        "已取消置顶 first"
    );
    assert!(chat.store.pinned()?.is_empty());
    assert_eq!(
        execute(&mut chat, "/unpin", &first, false)?,
        "已取消置顶 first",
        "unpinning without a pin"
    );
    // An unwritable store directory fails the pin, as any I/O error would. Only a
    // Unix mode bit makes a directory unwritable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&root)?.permissions().mode() & 0o777;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o500))?;
        let denied = execute(&mut chat, "/pin", &first, false)
            .map_err(|error| error.to_string())
            .err();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode))?;
        assert!(
            denied.is_some(),
            "a pin that cannot be written fails: {denied:?}"
        );
    }
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn editor_resolution_prefers_visual_then_editor_then_the_path() -> Result<()> {
    // Only a Unix editor needs the execute bit; the rest of the lookup is the same.
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    let bin = scratch("editor")?;
    std::fs::create_dir(bin.join("vi-only"))?;
    std::fs::write(bin.join("vi-only/vi"), "#!/bin/sh\n")?;
    #[cfg(unix)]
    std::fs::set_permissions(
        bin.join("vi-only/vi"),
        std::fs::Permissions::from_mode(0o755),
    )?;
    std::fs::create_dir(bin.join("both"))?;
    for name in ["vi", "nano"] {
        std::fs::write(bin.join("both").join(name), "#!/bin/sh\n")?;
        #[cfg(unix)]
        std::fs::set_permissions(
            bin.join("both").join(name),
            std::fs::Permissions::from_mode(0o755),
        )?;
    }
    // A file without execute permission is not an editor.
    std::fs::write(bin.join("both").join("emacs"), "#!/bin/sh\n")?;
    let vi_only = Some(OsString::from(bin.join("vi-only")));
    let both = Some(OsString::from(bin.join("both")));
    let none = Some(OsString::from(bin.join("nowhere")));

    let command = editor_from(
        Some("code --wait -n".into()),
        Some("nano".into()),
        both.clone(),
    )?;
    assert_eq!(command.get_program(), OsStr::new("code"));
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["--wait", "-n"]);
    assert_eq!(
        editor_from(None, Some("/usr/bin/vim -f".into()), both.clone())?.get_program(),
        OsStr::new("/usr/bin/vim"),
        "$EDITOR when there is no $VISUAL"
    );
    assert_eq!(
        editor_from(
            Some(" \t ".into()),
            Some(String::new().into()),
            both.clone()
        )?
        .get_program(),
        OsStr::new(bin.join("both/vi").as_os_str()),
        "a blank $VISUAL or $EDITOR counts as unset, then vi is first"
    );
    assert_eq!(
        editor_from(None, None, vi_only.clone())?.get_program(),
        OsStr::new(bin.join("vi-only/vi").as_os_str()),
        "a directory of the path without nano"
    );
    #[cfg(unix)]
    {
        let mut empty = both.clone();
        std::fs::set_permissions(bin.join("both/vi"), std::fs::Permissions::from_mode(0o644))?;
        assert_eq!(
            editor_from(None, None, empty.take())?.get_program(),
            OsStr::new(bin.join("both/nano").as_os_str()),
            "a vi that cannot run is skipped for nano"
        );
    }
    for path in [none, None] {
        assert_eq!(
            editor_from(None, None, path).unwrap_err().to_string(),
            "未找到编辑器，请设置 $EDITOR"
        );
    }
    std::fs::remove_dir_all(&bin)?;
    Ok(())
}

#[test]
fn branch_names_are_checked_before_anything_runs() {
    for branch in [
        "",
        "-x",
        ".x",
        "x.",
        "x/",
        "a//b",
        "a..b",
        "a/.b",
        "a/b.lock",
        "a b",
        "é",
        "a\\b",
        "a@{b",
        "a\tb",
        &"a".repeat(201),
    ] {
        assert!(!valid_branch(branch), "{branch:?}");
    }
    for branch in ["feature/x", "release-1.2", "A_b-c", "a.b", &"a".repeat(200)] {
        assert!(valid_branch(branch), "{branch:?}");
    }
}

#[test]
fn worktrees_list_reports_every_block_and_add_keeps_the_directory() -> Result<()> {
    let temp = scratch("worktrees")?;
    let root = temp.join("repo");
    std::fs::create_dir(&root)?;
    git(&root, &["init", "-q", "-b", "master"])?;
    git(&root, &["commit", "-q", "--allow-empty", "-m", "init"])?;
    let sha = git(&root, &["rev-parse", "HEAD"])?;
    let sha8 = &sha[..8];
    let store = temp.join("store");
    std::fs::create_dir(&store)?;
    let (rt, mut chat) = chat_at(&root, &store.join("sessions.db"))?;
    let show = |path: &Path| path.display().to_string();

    // The porcelain fixture: the main worktree, a linked one, a detached one, a
    // locked one with a reason, a prunable one, and a bare repository's own entry.
    let fixture = format!(
        "worktree {}\nHEAD {sha}\nbranch refs/heads/master\n\nworktree /repos/linked\nHEAD {sha}\nbranch refs/heads/topic\n\nworktree /repos/detached\nHEAD {sha}\n\nworktree /repos/locked\nHEAD {sha}\nbranch refs/heads/locked\nlocked because\nwith a reason\n\nworktree /repos/gone\nHEAD {sha}\nbranch refs/heads/gone\nprunable gitdir file points to non-existent location\n\nworktree /repos/bare.git\nbare\nHEAD {sha}\n",
        show(&root)
    );
    let rows: Vec<String> = parse_worktrees(&fixture, Path::new("/elsewhere"))
        .iter()
        .map(|worktree| worktree_row(worktree, worktree.path == Path::new("/repos/linked")))
        .collect();
    assert_eq!(
        rows,
        [
            format!("{} · master · {sha8}", show(&root)),
            format!("/repos/linked · topic · {sha8} · 当前"),
            format!("/repos/detached · detached · {sha8}"),
            format!("/repos/locked · locked · {sha8} · locked"),
            format!("/repos/gone · gone · {sha8} · prunable"),
            "/repos/bare.git · bare".to_owned(),
        ]
    );

    // Outside a repository the listing is a soft line and adding fails; usage is checked first.
    let plain = temp.join("plain");
    std::fs::create_dir(&plain)?;
    chat.settings.root = plain.clone();
    assert_eq!(
        execute(&mut chat, "/worktrees", "", false)?,
        "当前目录不是 Git 仓库"
    );
    assert_eq!(
        execute(&mut chat, "/worktrees", "list", false)?,
        "当前目录不是 Git 仓库"
    );
    for arg in ["bogus", "add", "addx", "add "] {
        assert_eq!(
            execute(&mut chat, "/worktrees", arg, false)
                .unwrap_err()
                .to_string(),
            "用法：/worktrees list · add <分支> [路径]",
            "{arg:?}"
        );
    }
    assert_eq!(
        execute(&mut chat, "/worktrees", "add -bad", false)
            .unwrap_err()
            .to_string(),
        "分支名无效",
        "the branch is checked before the repository"
    );
    assert_eq!(
        execute(&mut chat, "/worktrees", "add good", false)
            .unwrap_err()
            .to_string(),
        "当前目录不是 Git 仓库"
    );
    let below = root.join("sub");
    std::fs::create_dir(&below)?;
    chat.settings.root = below;
    assert_eq!(
        execute(&mut chat, "/worktrees", "", false)
            .unwrap_err()
            .to_string(),
        "请先用 /cd 切换到 Git 仓库根目录"
    );
    assert_eq!(
        worktrees(&root, None, "add good").unwrap_err().to_string(),
        "用法：/worktrees list · add <分支> [路径]",
        "no store means no adding"
    );
    chat.settings.root = root.clone();

    // A real listing: main, linked, detached, locked, prunable; the current one is marked.
    let linked = temp.join("linked");
    let detached = temp.join("detached");
    let locked = temp.join("locked");
    let gone = temp.join("gone");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            linked.to_str().unwrap(),
        ],
    )?;
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            detached.to_str().unwrap(),
        ],
    )?;
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "locked-wt",
            locked.to_str().unwrap(),
        ],
    )?;
    git(&root, &["worktree", "lock", locked.to_str().unwrap()])?;
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "gone",
            gone.to_str().unwrap(),
        ],
    )?;
    std::fs::remove_dir_all(&gone)?;
    // Git's own order of the linked worktrees is not ours to pin down; rows are
    // compared sorted, under the main worktree, and the count closes the listing.
    let sorted = |listing: &str| {
        let mut lines: Vec<String> = listing.lines().map(str::to_owned).collect();
        let count = lines.pop().unwrap();
        lines.sort();
        (lines, count)
    };
    let expected = sorted(&format!(
        "{} · master · {sha8} · 当前\n{} · topic · {sha8}\n{} · detached · {sha8}\n{} · locked-wt · {sha8} · locked\n{} · gone · {sha8} · prunable\n· 5 个工作树",
        show(&root),
        show(&linked),
        show(&detached),
        show(&locked),
        show(&gone)
    ));
    assert_eq!(
        sorted(&execute(&mut chat, "/worktrees", "", false)?),
        expected
    );
    assert_eq!(
        sorted(&execute(&mut chat, "/worktrees", "  list ", false)?),
        expected
    );

    // Adding: a new branch and its worktree are created below the store directory by
    // default, and the session's directory stays where it is.
    let feature = store.join("worktrees/repo/feature/x");
    assert_eq!(
        execute(&mut chat, "/worktrees", "add feature/x", false)?,
        format!(
            "已创建工作树 {}（/open {} 切换目录）",
            feature.display(),
            feature.display()
        )
    );
    assert!(
        feature.join(".git").is_file(),
        "a linked worktree keeps a .git file"
    );
    git(
        &root,
        &["show-ref", "--verify", "--quiet", "refs/heads/feature/x"],
    )?;
    assert_eq!(
        chat.settings.root, root,
        "the session's directory never moves"
    );
    assert_eq!(
        rt.block_on(chat.store.list())?.len(),
        0,
        "no session was created along the way"
    );
    // An existing branch is checked out, at an explicit path relative to the root.
    git(&root, &["branch", "spare"])?;
    let spare = root.join("wt-spare");
    assert_eq!(
        execute(&mut chat, "/worktrees", "add spare wt-spare", false)?,
        format!(
            "已创建工作树 {}（/open {} 切换目录）",
            spare.display(),
            spare.display()
        )
    );
    assert_eq!(
        git(&spare, &["rev-parse", "--abbrev-ref", "HEAD"])?,
        "spare
"
    );
    // An absolute path inside the repository works too; one outside does not, and
    // nothing is created for it.
    for escape in [
        temp.join("elsewhere")
            .join("abs")
            .to_str()
            .unwrap()
            .to_owned(),
        "../elsewhere".to_owned(),
        "../..".to_owned(),
        store.join("elsewhere").to_str().unwrap().to_owned(),
        ".".to_owned(),
    ] {
        assert_eq!(
            execute(
                &mut chat,
                "/worktrees",
                &format!("add escaped {escape}"),
                false
            )
            .unwrap_err()
            .to_string(),
            "工作树路径必须位于当前目录或工作树目录内",
            "{escape}"
        );
    }
    assert!(
        !temp.join("elsewhere").exists(),
        "nothing outside is created"
    );
    // A link inside the repository leading out is refused before any parent is made.
    // It is made only where a test can make one.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = temp.join("outside");
        std::fs::create_dir(&outside)?;
        symlink(&outside, root.join("link"))?;
        assert_eq!(
            execute(&mut chat, "/worktrees", "add escaped link/wt", false)
                .unwrap_err()
                .to_string(),
            "工作树路径必须位于当前目录或工作树目录内"
        );
        assert!(!outside.join("wt").exists());
    }
    // A branch checked out elsewhere is Git's own failure, with its first line.
    let error = execute(&mut chat, "/worktrees", "add master", false)
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("无法创建工作树：fatal: 'master' is already")
            && error.contains(&root.display().to_string()),
        "{error}"
    );
    // A repository whose configuration could redirect the worktree is refused.
    git(&root, &["config", "core.worktree", "."])?;
    assert_eq!(
        execute(&mut chat, "/worktrees", "add unsafe", false)
            .unwrap_err()
            .to_string(),
        "仓库配置包含外部过滤器、工作区重定向或引用，无法安全读取差异"
    );
    git(&root, &["config", "--unset", "core.worktree"])?;
    // A filter is refused the same way, and for an explicit path inside the
    // repository before a parent of it is created: nothing is left behind.
    git(&root, &["config", "filter.x.smudge", "cat"])?;
    assert_eq!(
        execute(&mut chat, "/worktrees", "add b1 nested/subdir", false)
            .unwrap_err()
            .to_string(),
        "仓库配置包含外部过滤器、工作区重定向或引用，无法安全读取差异"
    );
    assert!(
        !root.join("nested").exists(),
        "a refused repository keeps no empty directory behind"
    );
    assert!(
        git(&root, &["branch", "--list", "b1"])?.is_empty(),
        "and no branch"
    );
    git(&root, &["config", "--unset", "filter.x.smudge"])?;
    // From a linked worktree, whose `.git` is a file, the same commands work and the
    // listing marks that worktree as the current one.
    chat.settings.root = linked.clone();
    let spare_wt = show(&spare);
    let from_linked = store.join("worktrees/linked/from-linked");
    let listing = execute(&mut chat, "/worktrees", "", false)?;
    assert_eq!(
        sorted(&listing),
        sorted(&format!(
            "{} · master · {sha8}\n{} · topic · {sha8} · 当前\n{} · detached · {sha8}\n{} · locked-wt · {sha8} · locked\n{} · gone · {sha8} · prunable\n{spare_wt} · spare · {sha8}\n{} · feature/x · {sha8}\n· 7 个工作树",
            show(&root),
            show(&linked),
            show(&detached),
            show(&locked),
            show(&gone),
            show(&feature)
        )),
        "the current worktree is the linked one now"
    );
    assert_eq!(
        execute(&mut chat, "/worktrees", "add from-linked", false)?,
        format!(
            "已创建工作树 {}（/open {} 切换目录）",
            from_linked.display(),
            from_linked.display()
        )
    );
    assert!(from_linked.join(".git").is_file());
    assert_eq!(chat.settings.root, linked, "still in the linked worktree");
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}

/// `git rev-parse --show-toplevel` ends its output with a newline and nothing else
/// may go: a repository directory whose name ends in a space, or is Chinese, is
/// still found among the worktrees and marked as the current one.
#[test]
fn tri37_worktrees_list_keeps_a_trailing_space_in_the_repository_path() -> Result<()> {
    let temp = scratch("worktrees-trailing-space")?;
    for name in ["项目 ", "项目"] {
        let root = temp.join(name);
        std::fs::create_dir_all(&root)?;
        git(&root, &["init", "-q", "-b", "master"])?;
        git(&root, &["commit", "-q", "--allow-empty", "-m", "init"])?;
        let sha8 = &git(&root, &["rev-parse", "HEAD"])?[..8];
        let (rt, mut chat) = chat_at(&root, &temp.join("sessions.db"))?;
        for arg in ["", "list"] {
            let listing = execute(&mut chat, "/worktrees", arg, false)?;
            assert_eq!(
                listing,
                format!(
                    "{} · master · {sha8} · 当前\n· 1 个工作树",
                    root.display()
                ),
                "{name:?} /worktrees {arg:?}"
            );
        }
        drop(chat);
        drop(rt);
        std::fs::remove_dir_all(&root)?;
    }
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}

/// `/diff` reads git from one place, the main worktree of a repository whose local
/// configuration stays out of the way, and refuses anywhere else before git runs.
#[test]
fn diff_reads_git_only_from_the_main_worktree_of_a_safe_repository() -> Result<()> {
    let temp = scratch("diff-git")?;
    // Not a repository: refused before anything runs, with the hint that names /cd.
    let plain = temp.join("plain");
    std::fs::create_dir(&plain)?;
    let refused = super::git(&plain, &["status", "-sb"])
        .unwrap_err()
        .to_string();
    assert_eq!(refused, "请先用 /cd 切换到 Git 仓库根目录");
    let (rt, mut session) = chat(&plain)?;
    assert_eq!(
        execute(&mut session, "/diff", "", false)
            .unwrap_err()
            .to_string(),
        refused
    );
    drop(session);
    drop(rt);

    // The main worktree of a repository: the status, then the diff.
    let root = temp.join("repo");
    std::fs::create_dir(&root)?;
    git(&root, &["init", "-q", "-b", "master"])?;
    std::fs::write(root.join("file"), "one\n")?;
    git(&root, &["add", "file"])?;
    git(&root, &["commit", "-q", "-m", "init"])?;
    std::fs::write(root.join("file"), "one\ntwo\n")?;
    assert_eq!(
        super::git(&root, &["status", "-sb"])?,
        "## master\n M file\n"
    );
    // The session store stays outside the repository, or git would list it.
    let (rt, mut session) = chat_at(&root, &temp.join("sessions.db"))?;
    let diff_out = execute(&mut session, "/diff", "", false)?;
    assert!(
        diff_out.starts_with("## master\n M file\n file | 1 +\n 1 file changed, 1 insertion(+)\n"),
        "unexpected /diff header: {diff_out}"
    );
    assert!(diff_out.contains("+two"), "expected unified hunk in /diff: {diff_out}");
    drop(session);
    drop(rt);

    // A configuration that redirects the worktree is refused by name, before the diff.
    git(&root, &["config", "core.worktree", "."])?;
    assert_eq!(
        super::git(&root, &["diff", "--stat"])
            .unwrap_err()
            .to_string(),
        "仓库配置包含外部过滤器、工作区重定向或引用，无法安全读取差异"
    );
    git(&root, &["config", "--unset", "core.worktree"])?;
    assert_eq!(
        super::git(&root, &["diff", "--stat"])?,
        " file | 1 +\n 1 file changed, 1 insertion(+)\n"
    );

    // A linked worktree keeps a `.git` file: not where `/diff` reads from, and the
    // refusal names the main worktree rather than a `/cd` to a root, which this is.
    let linked = temp.join("linked");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            linked.to_str().unwrap(),
        ],
    )?;
    let hint = "链接工作树中不读取差异，请 /cd 到主工作树根目录（/worktrees list 查看）";
    assert_eq!(
        super::git(&linked, &["status", "-sb"])
            .unwrap_err()
            .to_string(),
        hint
    );
    assert_eq!(review(&linked).unwrap_err().to_string(), hint);
    let (rt, mut session) = chat(&linked)?;
    assert_eq!(
        execute(&mut session, "/diff", "", false)
            .unwrap_err()
            .to_string(),
        hint
    );
    drop(session);
    drop(rt);
    // Below the main worktree's root the hint is still `/cd` to a root.
    let below = root.join("sub");
    std::fs::create_dir(&below)?;
    assert_eq!(
        super::git(&below, &["status", "-sb"])
            .unwrap_err()
            .to_string(),
        "请先用 /cd 切换到 Git 仓库根目录"
    );
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}

#[test]
fn stderr_head_keeps_the_first_four_kibibytes_and_drains_the_rest() -> io::Result<()> {
    let stream: Vec<u8> = (0..100_000u32).map(|n| n as u8).collect();
    let mut cursor = io::Cursor::new(stream.clone());
    let kept = stderr_head(&mut cursor)?;
    assert_eq!(kept, stream[..4097], "the head, and one byte past it");
    assert_eq!(
        cursor.position(),
        stream.len() as u64,
        "the rest is read through, not left to fill the pipe"
    );
    let mut short = io::Cursor::new(b"fatal: short\n".to_vec());
    assert_eq!(stderr_head(&mut short)?, b"fatal: short\n");
    assert_eq!(stderr_head(&mut io::Cursor::new(Vec::new()))?, b"");
    Ok(())
}

#[test]
fn workspace_hooks_open_and_agents_commands() -> Result<()> {
    let root = std::env::temp_dir()
        .canonicalize()?
        .join(format!("lyon-commands-workspace-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let (rt, mut chat) = chat(&root)?;
    std::fs::create_dir_all(root.join("main/sub"))?;
    std::fs::create_dir(root.join("extra"))?;
    std::fs::write(root.join("extra/notes.txt"), "notes")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("extra"), root.join("link"))?;

    assert_eq!(
        execute(&mut chat, "/add-dir", "", false)?,
        format!("工作区 1 个目录\n{}（主目录）", root.display())
    );
    for (arg, expected) in [
        ("missing", "附加目录不存在或不是目录"),
        // The link is only there where a test can make one.
        #[cfg(unix)]
        ("link", "附加目录不能是符号链接"),
        (".", "目录已在工作区中"),
    ] {
        assert_eq!(
            execute(&mut chat, "/add-dir", arg, false)
                .unwrap_err()
                .to_string(),
            expected,
            "{arg}"
        );
    }
    assert_eq!(
        execute(&mut chat, "/add-dir", "extra", true)?,
        format!("已加入工作区：{}（@extra）", root.join("extra").display()),
        "allowed while busy"
    );
    assert_eq!(
        execute(&mut chat, "/add-dir", "", false)?,
        format!(
            "工作区 2 个目录\n{}（主目录）\n{} → @extra",
            root.display(),
            root.join("extra").display()
        )
    );
    assert_eq!(
        execute(&mut chat, "/add-dir", "main/../extra", false)
            .unwrap_err()
            .to_string(),
        "目录已在工作区中"
    );
    // The session's model reaches the added directory through the engine.
    let extras = chat.engine.workspace().unwrap().extra_dirs();
    assert_eq!(extras, vec![("extra".to_owned(), root.join("extra"))]);
    assert!(chat.settings.tools.as_ref().unwrap().extra_dirs() == extras);
    assert!(execute(&mut chat, "/add-dir", "remove @missing", false).is_err());
    assert!(execute(&mut chat, "/add-dir", "clear", true).is_err());
    execute(&mut chat, "/add-dir", "remove @extra", false)?;
    assert!(chat.engine.workspace().unwrap().extra_dirs().is_empty());
    execute(&mut chat, "/add-dir", "extra", false)?;
    execute(&mut chat, "/add-dir", "clear", false)?;
    assert!(chat.settings.tools.as_ref().unwrap().extra_dirs().is_empty());
    execute(&mut chat, "/add-dir", "extra", false)?;

    // /cd keeps the added directory and promotes it when it becomes the main one.
    assert_eq!(
        execute(&mut chat, "/cd", "main/sub", false)?,
        format!("工作目录：{}", root.join("main/sub").display())
    );
    assert_eq!(
        execute(&mut chat, "/add-dir", "", false)?,
        format!(
            "工作区 2 个目录\n{}（主目录）\n{} → @extra",
            root.join("main/sub").display(),
            root.join("extra").display()
        )
    );
    execute(&mut chat, "/cd", "../..", false)?;
    execute(&mut chat, "/cd", "extra", false)?;
    assert_eq!(
        execute(&mut chat, "/add-dir", "", false)?,
        format!(
            "工作区 1 个目录\n{}（主目录）",
            root.join("extra").display()
        )
    );
    execute(&mut chat, "/cd", "..", false)?;
    let tools = chat.settings.tools.take();
    assert_eq!(
        execute(&mut chat, "/add-dir", "", false)?,
        format!("工作区 1 个目录\n{}（主目录）", root.display())
    );
    assert_eq!(
        execute(&mut chat, "/add-dir", "extra", false)
            .unwrap_err()
            .to_string(),
        "请先启用 --allow-read"
    );
    chat.settings.tools = tools;

    // /hooks
    let path = root.join("xdg/lyon-rust/hooks.json");
    assert_eq!(
        hooks(&chat, &path)?,
        format!("未配置钩子（{}）", path.display())
    );
    chat.engine = chat.engine.with_hooks(crate::hooks::Hooks::parse(
        br#"{"pre_tool":[{"tool":"shell","command":"true"}]}"#,
    )?);
    assert_eq!(hooks(&chat, &path)?, "钩子 1\npre_tool  shell  true");

    // /open remains a file inventory without arguments.
    assert_eq!(execute(&mut chat, "/open", "", false)?, "尚无当前会话");
    assert!(execute(&mut chat, "/open", "missing", false).is_err());
    chat.id = Some("session".into());
    assert_eq!(
        execute(&mut chat, "/open", "", false)?,
        "本会话尚未通过工具读写文件"
    );
    rt.block_on(chat.engine.touch("session", "b.txt"));
    rt.block_on(chat.engine.touch("session", "a.txt"));
    rt.block_on(chat.engine.touch("session", "a.txt"));
    rt.block_on(chat.engine.touch("other", "z.txt"));
    assert_eq!(
        execute(&mut chat, "/open", "", false)?,
        "本会话工具读写过 2 个文件\na.txt\nb.txt"
    );

    // /agents: global sources are injected so the real configuration directory is never read.
    let global = root.join("global");
    std::fs::create_dir(&global)?;
    std::fs::write(
        global.join("reviewer.md"),
        "---\ndescription: 审查代码\n---\nReview.",
    )?;
    std::fs::write(global.join("both.md"), "global both")?;
    assert_eq!(
        agents(&mut chat, "", Some(&global))?,
        "自定义 Agent 2 · 当前 无\n  both      继承 effort  继承模型  全局\n  reviewer  审查代码  继承 effort  继承模型  全局\n子任务上限 0 · 共享并发上限 2"
    );
    std::fs::create_dir_all(root.join(".lyon/agents"))?;
    std::fs::write(
        root.join(".lyon/agents/writer.md"),
        "---\ndescription: 写作\n---\nWrite.",
    )?;
    std::fs::write(
        root.join(".lyon/agents/both.md"),
        "---\neffort: low\n---\nProject.",
    )?;
    assert_eq!(
        agents(&mut chat, "", Some(&global))?,
        "自定义 Agent 3 · 当前 无\n  both      effort low  继承模型  项目\n  reviewer  审查代码  继承 effort  继承模型  全局\n  writer    写作  继承 effort  继承模型  项目\n子任务上限 0 · 共享并发上限 2"
    );
    assert_eq!(
        agents(&mut chat, "", None)?,
        "自定义 Agent 2 · 当前 无\n  both      effort low  继承模型  项目\n  writer    写作  继承 effort  继承模型  项目\n子任务上限 0 · 共享并发上限 2",
        "no global directory still lists the project agents"
    );
    assert_eq!(
        agents(&mut chat, "writer", Some(&global))?,
        "已切换到自定义 Agent：writer"
    );
    assert_eq!(
        chat.settings.agent.as_ref().map(|a| a.name.as_str()),
        Some("writer")
    );
    assert_eq!(
        chat.engine.agent().map(|a| (a.name, a.origin)),
        Some(("writer".into(), crate::agents::Origin::Project))
    );
    assert_eq!(
        agents(&mut chat, "", Some(&global))?,
        "自定义 Agent 3 · 当前 writer\n  both      effort low  继承模型  项目\n  reviewer  审查代码  继承 effort  继承模型  全局\n● writer    写作  继承 effort  继承模型  项目\n子任务上限 0 · 共享并发上限 2"
    );
    assert_eq!(
        agents(&mut chat, "both", Some(&global))?,
        "已切换到自定义 Agent：both · effort low"
    );
    assert_eq!(
        agents(&mut chat, "off", Some(&global))?,
        "已关闭自定义 Agent"
    );
    assert!(chat.engine.agent().is_none() && chat.settings.agent.is_none());
    assert_eq!(
        agents(&mut chat, "off", Some(&global))?,
        "当前没有自定义 Agent"
    );
    assert_eq!(
        agents(&mut chat, "nope", Some(&global))
            .unwrap_err()
            .to_string(),
        "未找到自定义 Agent：nope（可用：both, reviewer, writer）"
    );
    assert_eq!(
        agents(&mut chat, "nope", None).unwrap_err().to_string(),
        "未找到自定义 Agent：nope（可用：both, writer）"
    );
    // A number keeps adjusting the subtask limit; a name is refused while busy.
    assert!(
        execute(&mut chat, "/agents", "3", false)?.contains("子任务上限 3 · 共享并发上限 2")
    );
    assert!(execute(&mut chat, "/agents", "3000", false).is_err());
    assert_eq!(
        execute(&mut chat, "/agents", "writer", true)
            .unwrap_err()
            .to_string(),
        "请等待队列完成后再切换"
    );
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn mcps_add_and_remove_edit_the_configuration_and_the_listing_stays_safe() -> Result<()> {
    for (arg, usage) in [
        ("add", "用法：/mcps add NAME COMMAND [ARGS...]"),
        ("add docs", "用法：/mcps add NAME COMMAND [ARGS...]"),
        ("remove", "用法：/mcps remove NAME"),
        ("remove a b", "用法：/mcps remove NAME"),
        (
            "list",
            "用法：/mcps [add NAME COMMAND [ARGS...] | remove NAME] · /mcp doctor",
        ),
    ] {
        assert_eq!(mcp_action(arg).err().unwrap().to_string(), usage, "{arg:?}");
    }
    assert!(matches!(mcp_action(""), Ok(McpAction::List)));
    assert!(matches!(mcp_action("  "), Ok(McpAction::List)));
    assert!(matches!(mcp_action("doctor"), Ok(McpAction::Doctor)));
    assert!(mcp_action("doctor extra").is_err());
    let McpAction::Add {
        name,
        command,
        args,
    } = mcp_action("  add   docs  /opt/bin/docs  --stdio  -y  ")?
    else {
        panic!("expected an add");
    };
    assert_eq!((name.as_str(), command.as_str()), ("docs", "/opt/bin/docs"));
    assert_eq!(args, ["--stdio", "-y"]);
    assert!(matches!(
        mcp_action("remove docs")?,
        McpAction::Remove(name) if name == "docs"
    ));

    let root = std::env::temp_dir()
        .canonicalize()?
        .join(format!("lyon-commands-mcps-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let (rt, mut chat) = chat(&root)?;
    let path = root.join("xdg/lyon-rust/mcp.json");

    assert_eq!(mcps(&chat, &path, "")?, "未配置 MCP");
    assert_eq!(rt.block_on(mcp_summary(path.clone()))?, "未配置 MCP");
    let error = mcps(&chat, &path, "remove docs").unwrap_err().to_string();
    assert!(error.contains("not configured"), "{error}");
    assert!(
        !root.join("xdg").exists(),
        "a mistyped removal creates nothing"
    );
    for arg in ["add ../evil /bin/false", "add evil ./false", "add evil"] {
        assert!(mcps(&chat, &path, arg).is_err(), "{arg}");
        assert!(!root.join("xdg").exists(), "{arg}");
    }

    assert_eq!(
        mcps(&chat, &path, "add docs /bin/false")?,
        "已添加 MCP 服务：docs"
    );
    let error = mcps(&chat, &path, "add docs /bin/false")
        .unwrap_err()
        .to_string();
    assert_eq!(error, "MCP server 'docs' is already configured");
    let saved = std::fs::read_to_string(&path)?;
    assert!(saved.contains("\"command\": \"/bin/false\""), "{saved}");
    // Only a Unix mode bit makes a file private to the user.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(
        mcps(&chat, &path, "")?,
        "MCP 1\ndocs · stdio · 按需连接",
        "the sync listing never starts servers"
    );
    let listing = rt.block_on(mcp_summary(path.clone()))?;
    assert!(
        listing.starts_with("MCP 1\ndocs · stdio · 启动失败："),
        "{listing}"
    );
    assert!(!listing.contains("/bin/false"), "{listing}");
    assert!(listing.contains("PATH") && listing.contains("0"), "{listing}");

    chat.settings.execution = Execution::Plan;
    let error = mcps(&chat, &path, "remove docs").unwrap_err().to_string();
    assert!(error.contains("plan"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&path)?,
        saved,
        "plan mode writes nothing"
    );
    let in_plan = mcps(&chat, &path, "")?;
    assert!(
        in_plan == "MCP 1\ndocs · stdio · 按需连接",
        "plan mode still lists: {in_plan}"
    );

    chat.settings.execution = Execution::Auto;
    assert_eq!(mcps(&chat, &path, "remove docs")?, "已移除 MCP 服务：docs");
    assert_eq!(
        std::fs::read_to_string(&path)?,
        "{\n  \"mcpServers\": {}\n}\n"
    );
    drop(chat);
    drop(rt);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn parse_delay_takes_seconds_or_whole_minutes_within_bounds() -> Result<()> {
    for (text, seconds) in [
        ("1", 1),
        ("30", 30),
        ("30s", 30),
        ("30S", 30),
        ("86400", 86_400),
        ("86400s", 86_400),
        ("1m", 60),
        ("2M", 120),
        ("1440m", 86_400),
    ] {
        assert_eq!(parse_delay(text)?, Duration::from_secs(seconds), "{text}");
    }
    for text in [
        "",
        "0",
        "86401",
        "0m",
        "1441m",
        "18446744073709551615m",
        "m",
        "s",
        "1.5",
        "-1",
        "+5",
        "1h",
        "abc",
        "１",
        "1 m",
        "30 s",
        "30s s",
    ] {
        assert_eq!(
            parse_delay(text).unwrap_err().to_string(),
            SCHEDULE_USAGE,
            "{text:?}"
        );
    }
    Ok(())
}

#[test]
fn init_handoff_and_boost_prompts_name_their_target() {
    let init = init_prompt();
    assert!(
        init.contains("LYON.md") && init.contains("分析") && init.contains("更新"),
        "{init}"
    );
    assert!(
        init.contains("无法确认的内容写「未确认」。"),
        "the unconfirmed is named as such: {init}"
    );
    let handoff = handoff_prompt("docs/handoff/HANDOFF.md");
    assert!(
        handoff.starts_with("请把本次会话的交接记录写到 docs/handoff/HANDOFF.md"),
        "{handoff}"
    );
    for word in ["时间戳", "追加", "决策", "下一步"] {
        assert!(handoff.contains(word), "{word}: {handoff}");
    }
    assert!(
        handoff.contains("不要把密钥、令牌、密码等凭据写进记录。"),
        "credentials stay out of the record: {handoff}"
    );
    let boost = boost_prompt("整理测试");
    assert!(
        boost.starts_with("整理测试\n"),
        "the task is the first line: {boost}"
    );
    assert!(
        boost.contains("严格验证") && !boost.contains("high"),
        "{boost}"
    );
    assert_eq!(crate::terminal::headline(&boost), "整理测试");
    assert_eq!(
        crate::terminal::headline(&boost_prompt("整理测试\n第二行")),
        "整理测试"
    );
}

#[test]
fn handoff_path_stays_inside_the_working_directory() -> Result<()> {
    let root = scratch("handoff")?;
    for argument in ["", "   "] {
        assert_eq!(
            handoff_path(&root, argument)?,
            "docs/handoff/HANDOFF.md",
            "{argument:?}"
        );
    }
    assert_eq!(handoff_path(&root, "notes/HANDOFF.md")?, "notes/HANDOFF.md");
    assert_eq!(handoff_path(&root, " ./docs/./x.md ")?, "docs/x.md");
    assert_eq!(
        handoff_path(&root, root.join("docs/x.md").to_str().unwrap())?,
        "docs/x.md",
        "an absolute path inside the directory is kept, relative"
    );
    for argument in [
        "..",
        "../x",
        "docs/../../x",
        "/etc/x",
        "/",
        ".",
        "/tmp",
        "docs/\n../x",
    ] {
        assert_eq!(
            handoff_path(&root, argument).unwrap_err().to_string(),
            "路径必须位于当前目录内",
            "{argument:?}"
        );
    }
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn schedule_lists_in_deadline_order_cancels_once_and_never_reuses_an_id() -> Result<()> {
    let rt = crate::runtime()?;
    let mut schedule = Schedule::new();
    assert_eq!(schedule.list(std::time::Instant::now()), "暂无定时任务");
    assert_eq!(schedule.next_deadline(), None);
    assert_eq!(schedule.cancel(1), None);
    assert_eq!(
        schedule.add(
            rt.handle(),
            Duration::from_secs(30),
            "你好\n第二行".to_owned()
        )?,
        (1, "已安排 #1：30 秒后发送 你好".to_owned()),
        "the first line of the prompt is its headline"
    );
    assert_eq!(
        schedule.add(rt.handle(), Duration::from_secs(5), "x".to_owned())?,
        (2, "已安排 #2：5 秒后发送 x".to_owned())
    );
    // The clock the list is drawn against: just after both were scheduled.
    let now = std::time::Instant::now();
    assert_eq!(
        schedule.list(now),
        "定时任务：\n#2 · 剩余 5 秒 · x\n#1 · 剩余 30 秒 · 你好"
    );
    assert_eq!(
        schedule.list(now + Duration::from_millis(2500)),
        "定时任务：\n#2 · 剩余 3 秒 · x\n#1 · 剩余 28 秒 · 你好",
        "deadline order, not id order; the seconds left round up"
    );
    let next = schedule.next_deadline().unwrap();
    assert!(
        next > now && next <= now + Duration::from_secs(5),
        "{next:?}"
    );
    assert_eq!(schedule.cancel(1).as_deref(), Some("已取消 #1"));
    assert_eq!(schedule.cancel(1), None, "an item is cancelled once");
    assert_eq!(schedule.cancel(3), None);
    assert_eq!(schedule.list(now), "定时任务：\n#2 · 剩余 5 秒 · x");
    assert_eq!(
        schedule.add(rt.handle(), Duration::from_secs(120), "z".to_owned())?,
        (3, "已安排 #3：2 分钟后发送 z".to_owned()),
        "ids are never reused"
    );
    assert_eq!(
        schedule.list(std::time::Instant::now()),
        "定时任务：\n#2 · 剩余 5 秒 · x\n#3 · 剩余 120 秒 · z"
    );
    Ok(())
}

#[test]
fn schedule_fires_once_on_its_timer_and_drop_aborts_the_timers() -> Result<()> {
    let rt = crate::runtime()?;
    let mut schedule = Schedule::new();
    let (id, _) = schedule.add(rt.handle(), Duration::from_millis(100), "到点".to_owned())?;
    assert_eq!(id, 1);
    let fired = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), schedule.fired.recv())
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(fired, 1, "the timer announces its item");
    assert!(schedule.fired.try_recv().is_err(), "and only once");
    assert_eq!(schedule.take(1).as_deref(), Some("到点"));
    assert_eq!(schedule.take(1), None, "a fired item is handed out once");
    assert_eq!(schedule.list(std::time::Instant::now()), "暂无定时任务");
    assert_eq!(schedule.next_deadline(), None);

    // Dropping the schedule ends every timer.
    schedule.add(rt.handle(), Duration::from_millis(60), "等不到".to_owned())?;
    let timer = schedule.items[0].timer.abort_handle();
    drop(schedule);
    rt.block_on(async { tokio::time::sleep(Duration::from_millis(150)).await });
    assert!(timer.is_finished(), "Drop aborts the timer");
    Ok(())
}

#[test]
fn schedule_argument_schedules_lists_and_cancels() -> Result<()> {
    let rt = crate::runtime()?;
    let handle = rt.handle().clone();
    let run = |target: &mut Schedule, argument: &str| schedule(target, &handle, argument).text().to_owned();
    let mut armed = Schedule::new();
    for argument in [
        "",
        "30",
        "list extra",
        "cancel",
        "cancel x",
        "cancel 2 3",
        "0 x",
        "86401 x",
        "1441m x",
        "5m",
        "1.5 x",
        "abc x",
        "5    ",
    ] {
        assert_eq!(run(&mut armed, argument), SCHEDULE_USAGE, "{argument:?}");
    }
    assert_eq!(run(&mut armed, "list"), "暂无定时任务");
    assert_eq!(run(&mut armed, "cancel 1"), "没有定时任务 #1");
    assert_eq!(
        run(&mut armed, "2m 你好"),
        "已安排 #1：2 分钟后发送 你好"
    );
    assert_eq!(
        run(&mut armed, " 30   再见 "),
        "已安排 #2：30 秒后发送 再见"
    );
    let listed = run(&mut armed, "list");
    assert!(
        listed.starts_with("定时任务：\n#2 · 剩余 30 秒 · 再见\n#1 · 剩余 120 秒 · 你好"),
        "{listed}"
    );
    assert_eq!(run(&mut armed, "cancel 1"), "已取消 #1");
    assert_eq!(run(&mut armed, "cancel 1"), "没有定时任务 #1");
    assert!(run(&mut armed, "list").starts_with("定时任务：\n#2 · 剩余 30 秒 · 再见"));
    assert_eq!(run(&mut armed, "60 x"), "已安排 #3：1 分钟后发送 x");
    // Typed IDs are independent of localized confirmation text.
    let mut typed = Schedule::new();
    assert_eq!(
        schedule(&mut typed, &handle, "5 y"),
        ScheduleOutcome::Added { id: 1, text: "已安排 #1：5 秒后发送 y".to_owned() }
    );
    assert_eq!(
        schedule(&mut typed, &handle, "cancel 1"),
        ScheduleOutcome::Cancelled { id: 1, text: "已取消 #1".to_owned() }
    );
    assert_eq!(
        schedule(&mut typed, &handle, "cancel 1"),
        ScheduleOutcome::Missing { id: 1, text: "没有定时任务 #1".to_owned() }
    );
    assert!(matches!(schedule(&mut typed, &handle, "list"), ScheduleOutcome::Listed(_)));
    assert!(matches!(schedule(&mut typed, &handle, ""), ScheduleOutcome::Usage(_)));
    Ok(())
}
