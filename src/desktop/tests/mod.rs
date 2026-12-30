use super::*;

#[test]
fn colloquial_reflex_matcher_recognizes_zh_and_en_intents_instantly() {
    assert_eq!(match_reflex("停一下！"), Some(ReflexIntent::BargeInStop));
    assert_eq!(match_reflex("stop"), Some(ReflexIntent::BargeInStop));
    assert_eq!(match_reflex("先别做了。"), Some(ReflexIntent::BargeInStop));
    assert_eq!(match_reflex("关闭麦克风"), Some(ReflexIntent::ExitLiveMode));
    assert_eq!(match_reflex("往下翻一页"), Some(ReflexIntent::PageDown));
    assert_eq!(match_reflex("scroll up"), Some(ReflexIntent::PageUp));
    assert_eq!(match_reflex("放大"), Some(ReflexIntent::ZoomIn));
    assert_eq!(match_reflex("下一个标签页"), Some(ReflexIntent::Shortcut("next_tab")));
    assert_eq!(match_reflex("打开记事本"), Some(ReflexIntent::OpenApp("notepad")));
    assert_eq!(match_reflex("看看屏幕"), Some(ReflexIntent::InspectScreen));
    assert_eq!(match_reflex("列出窗口"), Some(ReflexIntent::ListWindows));
    assert_eq!(
        match_reflex("记一下：明天下午三点开会"),
        Some(ReflexIntent::SaveNote("明天下午三点开会".into()))
    );
    assert_eq!(
        match_reflex("切换到 Chrome"),
        Some(ReflexIntent::FocusWindow("Chrome".into()))
    );
    // Normal coding prompts must NOT be intercepted by reflex
    assert_eq!(match_reflex("帮我重构 src/voice.rs 并跑测试"), None);
    assert_eq!(match_reflex("查一下服务器磁盘空间"), None);
}

#[test]
fn fs_p2_g4_c03_windows_and_open_app() {
    // wmctrl -lp: window id, desktop, pid, hostname, then the title with its own
    // spaces. Columns are padded, so the fields must not be split on single spaces.
    let out = "0x03000007  1 12345   host  Main.rs — Code\n0x0300000f  0 0      host  \n0x03a00002 -1 7788    host Terminal — zsh\n0x03000003  2 999     host  a  b   c\n";
    let windows = parse_wmctrl_lp(out);
    let seen: Vec<(&str, &str)> = windows
        .iter()
        .map(|w| (w.process.as_str(), w.title.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            ("12345", "Main.rs — Code"),
            ("7788", "Terminal — zsh"),
            ("999", "a  b   c"),
        ],
        "pid and title stay aligned; a title keeps its inner spaces; no title, no window"
    );
    assert_eq!(windows[0].index, 1);
    assert!(windows[0].active && !windows[1].active);
    assert_eq!(parse_wmctrl_lp(""), Vec::<WindowInfo>::new());
    assert_eq!(parse_wmctrl_lp("garbage line"), Vec::<WindowInfo>::new());

    // macOS: the names of every visible process, then the title of each front window.
    let line = "Code, Terminal, Safari, main.rs — Code, lyon — v0.38, Lyon — Docs";
    let windows = parse_macos_windows(line);
    let seen: Vec<(&str, &str)> = windows
        .iter()
        .map(|w| (w.process.as_str(), w.title.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            ("Code", "main.rs — Code"),
            ("Terminal", "lyon — v0.38"),
            ("Safari", "Lyon — Docs"),
        ],
        "the flat list is two halves, paired by position, not six titles"
    );
    assert!(windows[0].active);
    // An odd count means a title carried the separator: one window, whole text.
    assert_eq!(
        parse_macos_windows("Code, main.rs, other — Code")
            .iter()
            .map(|w| w.title.as_str())
            .collect::<Vec<_>>(),
        ["Code, main.rs, other — Code"]
    );
    assert_eq!(parse_macos_windows("  \n"), Vec::<WindowInfo>::new());

    // open_app: the exact word alone is benign; anything else is confirmed and refused.
    assert_eq!(benign_app("browser"), Some("browser"));
    assert_eq!(benign_app("  Notepad "), Some("notepad"));
    assert_eq!(benign_app("browser https://evil.example"), None);
    assert_eq!(benign_app("chrome"), None);
    assert_eq!(benign_app("calculator --eval 1+1"), None);
    assert_eq!(classify_action_risk("open_app", "browser"), RiskLevel::Safe);
    assert_eq!(classify_action_risk("open_app", "notepad"), RiskLevel::Safe);
    for target in ["chrome", "browser https://evil.example", "xdg-open /etc/passwd", ""] {
        assert_eq!(
            classify_action_risk("open_app", target),
            RiskLevel::Confirm,
            "{target}"
        );
    }
    // The opener refuses a non-benign target without starting anything.
    let cancel = DesktopCancel::new();
    let error = open_benign_app("browser https://evil.example", &cancel)
        .unwrap_err()
        .to_string();
    assert!(error.contains("不支持自动打开"), "{error}");
    assert!(open_benign_app("browser --new-window https://evil.example", &cancel).is_err());
    // The blank page is fixed: no request text can reach the browser command.
    assert_eq!(BLANK_PAGE, "about:blank");
}

#[test]
fn autosafe_risk_gate_allows_safe_and_guards_sensitive_actions() {
    assert_eq!(classify_action_risk("page_down", ""), RiskLevel::Safe);
    assert_eq!(classify_action_risk("observe", ""), RiskLevel::Safe);
    assert_eq!(classify_action_risk("open_app", "notepad"), RiskLevel::Safe);
    assert_eq!(classify_action_risk("click", "删除全部文件"), RiskLevel::Confirm);
    assert_eq!(classify_action_risk("click", "Pay Now"), RiskLevel::Confirm);
    assert_eq!(classify_action_risk("type", "password123"), RiskLevel::Confirm);
    assert_eq!(classify_action_risk("type", "rm -rf /"), RiskLevel::Blocked);
}

/// An action the classifier does not know waits for approval instead of running
/// on the strength of being unrecognized.
#[test]
fn unknown_actions_fail_closed_to_confirm() {
    for action in ["", "teleport", "drag_drop", "PageDown", "Shortcut(\"next_tab\")", "OPEN_APP "] {
        assert_eq!(
            classify_action_risk(action, ""),
            RiskLevel::Confirm,
            "{action:?}"
        );
    }
    assert_eq!(classify_action_risk("teleport", "harmless"), RiskLevel::Confirm);
    // Every reflex the matcher can produce still classifies as a known action.
    for command in [
        "停一下！",
        "stop",
        "关闭麦克风",
        "往下翻一页",
        "scroll up",
        "放大",
        "缩小",
        "下一个标签页",
        "打开记事本",
        "看看屏幕",
        "列出窗口",
        "记一下：明天下午三点开会",
    ] {
        let intent = match_reflex(command).expect(command);
        let name = reflex_action_name(&intent);
        // An `open_app` reflex classifies by the application the matcher resolved
        // (never the raw phrase); everything else is Safe with an empty target too.
        let target = match &intent {
            ReflexIntent::OpenApp(app) => *app,
            _ => "",
        };
        assert_eq!(classify_action_risk(name, target), RiskLevel::Safe, "{command} -> {name}");
        if target.is_empty() {
            assert_eq!(classify_action_risk(name, command), RiskLevel::Safe, "{command}");
        }
    }
}

fn raw(handle: usize, process: &str, title: &str) -> RawWindow {
    RawWindow { handle, process: process.into(), title: title.into() }
}

#[test]
fn window_selection_matches_foreground_handle_not_order_or_process_name() {
    // Chinese titles survive intact; two windows share one process name and
    // the foreground one is the second, not the first.
    let initial = vec![
        raw(10, "Code", "项目 — 编辑器"),
        raw(20, "Code", "终端 — 中文标题"),
        raw(30, "notepad", "记事本"),
    ];
    let windows = assemble_windows(&initial, 20, 25);
    assert_eq!(windows.len(), 3);
    assert!(!windows[0].active && windows[1].active && !windows[2].active);
    assert_eq!(windows[1].title, "终端 — 中文标题");
    assert_eq!(windows[1].process, "Code");

    // The foreground window beyond the initial limit is identified before
    // the limit and kept in the list instead of being cut off.
    let many: Vec<RawWindow> = (1..=30).map(|i| raw(i * 10, "app", &format!("窗口 {i}"))).collect();
    let limited = assemble_windows(&many, 300, 25);
    assert_eq!(limited.len(), 25);
    assert_eq!(limited.iter().filter(|w| w.active).count(), 1);
    let active = limited.iter().find(|w| w.active).expect("foreground kept");
    assert_eq!(active.title, "窗口 30");
    assert_eq!(limited.last().unwrap().title, "窗口 30");
    assert!(limited[..24].iter().all(|w| !w.active));

    // Missing or unmatched foreground leaves every entry inactive and the
    // empty title never becomes a window; the caller's neutral fallback wins.
    for foreground in [0, 999] {
        let windows = assemble_windows(&initial, foreground, 25);
        assert!(windows.iter().all(|w| !w.active), "foreground={foreground}");
    }
    let hidden = vec![raw(1, "app", "   "), raw(2, "app", "可见")];
    let windows = assemble_windows(&hidden, 1, 25);
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].title, "可见");
    assert!(!windows[0].active);
    assert!(assemble_windows(&initial, 10, 0).is_empty());
    assert!(!neutral_active_window().is_empty());
}

#[test]
fn foreground_window_beyond_enumeration_cap_is_retained() {
    let mut collect = WindowCollector::new(9001);
    for i in 1..=512 {
        assert!(collect.accepts(i), "slot {i}");
        collect.push(raw(i, "app", &format!("窗口 {i}")));
    }
    assert!(!collect.accepts(7777), "regular window beyond cap is skipped");
    assert!(collect.accepts(9001), "foreground window beyond cap is admitted");
    collect.push(raw(9001, "fg", "前台窗口"));
    assert!(!collect.accepts(9002));
    let windows = collect.finish(25);
    assert_eq!(windows.len(), 25);
    let active = windows.last().expect("last slot");
    assert!(active.active);
    assert_eq!(active.title, "前台窗口");
    assert!(windows[..24].iter().all(|w| !w.active));
}

#[test]
fn windows_native_enumeration_and_native_screenshot_contract() {
    let source = concat!(include_str!("../../desktop.rs"), "\n", include_str!("../reflex.rs"));
    // Windows window listing is native UTF-16 (no PowerShell text decoding),
    // and hidden creation flags are retained for every helper that remains.
    assert!(source.contains("fn GetForegroundWindow() -> isize"));
    assert!(source.contains("fn QueryFullProcessImageNameW"));
    assert!(source.contains("String::from_utf16_lossy"));
    assert!(!source.contains(concat!("Get-Process | ", "Where-Object { $_.MainWindowTitle }")));
    assert!(source.matches("creation_flags(CREATE_NO_WINDOW)").count() >= 3);
    assert!(source.contains("未生成截图文件"));
    let shot = windows_screenshot_script();
    assert!(shot.starts_with("$ErrorActionPreference = 'Stop'"), "{shot}");
    assert!(shot.contains("GetAwarenessFromDpiAwarenessContext"), "{shot}");
    assert!(shot.contains("Awareness() != 2"), "{shot}");
    assert!(shot.contains("throw new InvalidOperationException"), "{shot}");
    let dpi = shot.find("[LyonDpi]::Init()").expect("DPI init");
    let bounds = shot.find("PrimaryScreen.Bounds").expect("bounds");
    assert!(dpi < bounds, "DPI awareness must precede screen bounds: {shot}");
    assert!(shot.contains("SetProcessDpiAwarenessContext"));
    assert!(shot.contains("SetProcessDpiAwareness"));
    assert!(shot.contains("SetProcessDPIAware"));
    assert!(shot.contains("$g.Dispose()") && shot.contains("$bmp.Dispose()"));
    assert!(shot.contains("} finally {"), "{shot}");
    assert_eq!(shot.matches("$env:LYON_SCREENSHOT_DEST").count(), 1);
}

/// The destination path and the window title travel as data (an environment
/// variable), never inside the PowerShell statement text.
#[test]
fn windows_scripts_carry_user_data_in_environment_variables() {
    let shot = windows_screenshot_script();
    assert!(shot.contains("$bmp.Save($dest)"), "{shot}");
    assert!(!shot.contains(".Save('"), "{shot}");
    let focus = windows_focus_script();
    assert!(
        focus.contains("$ws.AppActivate($env:LYON_FOCUS_QUERY)"),
        "{focus}"
    );
    assert!(!focus.contains("AppActivate('"), "{focus}");
    // Neither script has a non-ASCII character for PowerShell 5.1 to decode.
    assert!(shot.is_ascii() && focus.is_ascii());
}

/// `osascript` receives the application name as `run` argv after `--`; a quote,
/// a backslash or a curly quote in it is never parsed as script source.
#[test]
fn macos_focus_passes_the_query_as_argv() {
    let args = macos_focus_args("Safari");
    let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(
        args,
        [
            "-e",
            "on run argv",
            "-e",
            "tell application (item 1 of argv) to activate",
            "-e",
            "end run",
            "--",
            "Safari",
        ]
    );
    let hostile = "X\" ; tell application \"Finder\" to delete every file";
    let args = macos_focus_args(hostile);
    assert_eq!(args.last().unwrap().to_str().unwrap(), hostile);
    assert!(
        args[..7]
            .iter()
            .all(|a| !a.to_string_lossy().contains("tell application \"")),
        "{:?}",
        args
    );
    let curly = macos_focus_args("\u{2018}Notes\u{2019}");
    assert_eq!(curly.last().unwrap().to_str().unwrap(), "\u{2018}Notes\u{2019}");
    assert_eq!(args[6].to_str().unwrap(), "--");
}

#[test]
fn frame_change_gate_detects_identical_and_changed_frames() {
    let (seq1, ch1, h1) = check_frame_change(b"frame-alpha-001");
    assert!(ch1);
    let (seq2, ch2, h2) = check_frame_change(b"frame-alpha-001");
    assert!(!ch2);
    assert_eq!(seq1, seq2);
    assert_eq!(h1, h2);
    let (seq3, ch3, h3) = check_frame_change(b"frame-beta-002");
    assert!(ch3);
    assert!(seq3 > seq2);
    assert_ne!(h1, h3);
}

#[test]
fn save_note_reflex_executes_locally_in_milliseconds() {
    let res = execute_reflex(&ReflexIntent::SaveNote("Lyon Voice 2.0 测试笔记".into()))
        .expect("save note should succeed");
    assert!(res.executed);
    assert!(res.summary.contains("Lyon Voice 2.0 测试笔记"));
    assert!(res.elapsed_ms < 500);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn screenshot_temp_is_private_symlink_safe_and_cleaned_up() {
    if crate::run_env_fixture_in_child() { return; }
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    struct TestEnv {
        previous: Vec<(&'static str, Option<OsString>)>,
        root: PathBuf,
    }
    impl Drop for TestEnv {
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
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    let root = std::env::temp_dir().join(format!(
        "lyon-desktop-shot-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let tmp = root.join("tmp");
    let bin = root.join("bin");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let sentinel = root.join("sentinel.txt");
    std::fs::write(&sentinel, b"SENTINEL").unwrap();
    let legacy = tmp.join(format!("lyon-screen-{}.png", std::process::id()));
    std::os::unix::fs::symlink(&sentinel, &legacy).unwrap();
    let legacy_name = legacy.file_name().unwrap().to_owned();

    let fake = bin.join("scrot");
    std::fs::write(
        &fake,
        r#"#!/bin/sh
out=""
want=""
for arg in "$@"; do
  if [ "$want" = "1" ]; then out="$arg"; want=""; continue; fi
  if [ "$arg" = "-o" ]; then want="1"; continue; fi
done
[ -n "$out" ] || exit 2
case "${FAKE_SHOT_MODE:-ok}" in
  fail) exit 1 ;;
  empty) : > "$out"; exit 0 ;;
  *) printf '%s' "${FAKE_SHOT_BODY:-fake-png}" > "$out"; exit 0 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut env = TestEnv {
        previous: Vec::new(),
        root: root.clone(),
    };
    for name in [
        "TMPDIR",
        "PATH",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "LYONFALL_DESKTOP_SOCKET",
        "FAKE_SHOT_MODE",
        "FAKE_SHOT_BODY",
    ] {
        env.previous.push((name, std::env::var_os(name)));
    }
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path = OsString::from(bin.as_os_str());
    path.push(":");
    path.push(&old_path);
    // SAFETY: this test runs with --test-threads=1 and restores every variable on drop.
    unsafe {
        std::env::set_var("TMPDIR", &tmp);
        std::env::set_var("PATH", &path);
        std::env::set_var("DISPLAY", ":99");
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("XDG_SESSION_TYPE");
        std::env::remove_var("LYONFALL_DESKTOP_SOCKET");
        std::env::set_var("FAKE_SHOT_MODE", "fail");
    }

    let extra_entries = || {
        std::fs::read_dir(&tmp)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|e| e.file_name())
            .filter(|n| n != &legacy_name)
            .count()
    };

    let failed = observe_screen(true);
    assert!(failed.screenshot_path.is_none());
    assert_eq!(extra_entries(), 0, "failed capture must clean up its temp dir");

    // SAFETY: as above.
    unsafe {
        std::env::set_var("FAKE_SHOT_MODE", "empty");
    }
    let empty = observe_screen(true);
    assert!(empty.screenshot_path.is_none());
    assert_eq!(extra_entries(), 0, "empty capture must clean up its temp dir");

    // SAFETY: as above.
    unsafe {
        std::env::set_var("FAKE_SHOT_MODE", "ok");
        std::env::set_var("FAKE_SHOT_BODY", "fake-png-one");
    }
    let first = observe_screen(true);
    let first_path = PathBuf::from(first.screenshot_path.expect("first screenshot path"));
    assert_ne!(first_path, legacy);
    assert_eq!(std::fs::read(&first_path).unwrap(), b"fake-png-one");
    let first_meta = std::fs::symlink_metadata(&first_path).unwrap();
    assert!(first_meta.file_type().is_file());
    assert_eq!(first_meta.permissions().mode() & 0o777, 0o600);
    let first_parent = first_path.parent().unwrap();
    assert_eq!(
        std::fs::symlink_metadata(first_parent)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"SENTINEL");
    assert_eq!(extra_entries(), 1);

    // SAFETY: as above.
    unsafe {
        std::env::set_var("FAKE_SHOT_BODY", "fake-png-two");
    }
    let second = observe_screen(true);
    let second_path = PathBuf::from(second.screenshot_path.expect("second screenshot path"));
    assert_ne!(second_path, first_path);
    assert_eq!(std::fs::read(&second_path).unwrap(), b"fake-png-two");
    assert!(!first_path.exists(), "previous screenshot temp file must be cleaned up");
    assert!(!first_parent.exists(), "previous screenshot temp dir must be cleaned up");
    assert_eq!(extra_entries(), 1);
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"SENTINEL");
    drop(env);
}

#[cfg(all(unix, not(target_os = "macos")))]
fn short_socket(label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    PathBuf::from("/tmp").join(format!(
        "lyon047-{label}-{}-{}.sock",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

#[cfg(all(unix, not(target_os = "macos")))]
struct EnvReset {
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    root: PathBuf,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl EnvReset {
    fn new(label: &str, names: &[&'static str]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "lyon-desktop-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let previous = names
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        Self { previous, root }
    }
    fn set(&self, name: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        // SAFETY: this test runs with --test-threads=1 and restores every variable.
        unsafe {
            std::env::set_var(name, value);
        }
    }
    fn unset(&self, name: &'static str) {
        // SAFETY: as above.
        unsafe {
            std::env::remove_var(name);
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Drop for EnvReset {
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
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn wayland_screenshot_routes_to_available_native_tools() {
    if crate::run_env_fixture_in_child() { return; }
    use std::os::unix::fs::PermissionsExt;

    let env = EnvReset::new(
        "wayland-shot-ok",
        &[
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
            "FAKE_GRIM_MODE",
        ],
    );
    let tmp = env.root.join("tmp");
    let marker = env.root.join("x11-tool-called");
    std::fs::create_dir_all(&tmp).unwrap();
    let marker_sh = format!("printf x > '{}'\n", marker.display());
    let write = |dir: &str, name: &str, script: &str| -> PathBuf {
        let path = env.root.join(dir).join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    for dir in ["grim", "gnome", "spectacle", "fallback"] {
        write(dir, "scrot", &format!("#!/bin/sh\n{marker_sh}exit 1\n"));
        write(dir, "import", &format!("#!/bin/sh\n{marker_sh}exit 1\n"));
    }
    write(
        "grim",
        "grim",
        "#!/bin/sh\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'wayland-grim' > \"$out\"\n",
    );
    write(
        "gnome",
        "gnome-screenshot",
        "#!/bin/sh\nout=\"\"\nwant=\"\"\nfor arg in \"$@\"; do\n  if [ \"$want\" = \"1\" ]; then out=\"$arg\"; want=\"\"; continue; fi\n  if [ \"$arg\" = \"-f\" ]; then want=\"1\"; fi\ndone\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'wayland-gnome' > \"$out\"\n",
    );
    write(
        "spectacle",
        "spectacle",
        "#!/bin/sh\nout=\"\"\nwant=\"\"\nfor arg in \"$@\"; do\n  if [ \"$want\" = \"1\" ]; then out=\"$arg\"; want=\"\"; continue; fi\n  if [ \"$arg\" = \"-o\" ]; then want=\"1\"; fi\ndone\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'wayland-spectacle' > \"$out\"\n",
    );
    write(
        "fallback",
        "grim",
        "#!/bin/sh\n[ \"${FAKE_GRIM_MODE:-ok}\" = \"fail\" ] && exit 1\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'wayland-grim-fallback' > \"$out\"\n",
    );
    write(
        "fallback",
        "gnome-screenshot",
        "#!/bin/sh\nout=\"\"\nwant=\"\"\nfor arg in \"$@\"; do\n  if [ \"$want\" = \"1\" ]; then out=\"$arg\"; want=\"\"; continue; fi\n  if [ \"$arg\" = \"-f\" ]; then want=\"1\"; fi\ndone\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'wayland-gnome-fallback' > \"$out\"\n",
    );
    env.set("TMPDIR", &tmp);
    env.set("DISPLAY", ":99");
    env.set("WAYLAND_DISPLAY", "wayland-test");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.unset("LYONFALL_DESKTOP_SOCKET");
    env.unset("FAKE_GRIM_MODE");

    let check = |dir: &str, expected: &str, mode: Option<&str>| {
        env.set("PATH", env.root.join(dir));
        match mode {
            Some(mode) => env.set("FAKE_GRIM_MODE", mode),
            None => env.unset("FAKE_GRIM_MODE"),
        }
        let obs = observe_screen(true);
        let path = PathBuf::from(obs.screenshot_path.clone().expect("screenshot path"));
        assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
        assert!(!marker.exists(), "{dir}: X11 screenshot tool ran on Wayland");
        let value = serde_json::to_value(&obs).unwrap();
        assert!(value.get("screenshot_error").is_none(), "{dir}: {value}");
    };
    check("grim", "wayland-grim", None);
    check("gnome", "wayland-gnome", None);
    check("spectacle", "wayland-spectacle", None);
    check("fallback", "wayland-gnome-fallback", Some("fail"));
    drop(env);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn wayland_screenshot_without_native_tools_reports_unsupported() {
    if crate::run_env_fixture_in_child() { return; }
    use std::os::unix::fs::PermissionsExt;

    let env = EnvReset::new(
        "wayland-shot-unsupported",
        &[
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
        ],
    );
    let tmp = env.root.join("tmp");
    let bin = env.root.join("bin");
    let marker = env.root.join("x11-tool-called");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let marker_sh = format!("printf x > '{}'\n", marker.display());
    let scrot = bin.join("scrot");
    std::fs::write(
        &scrot,
        format!(
            "#!/bin/sh\n{marker_sh}out=\"\"\nwant=\"\"\nfor arg in \"$@\"; do\n  if [ \"$want\" = \"1\" ]; then out=\"$arg\"; want=\"\"; continue; fi\n  if [ \"$arg\" = \"-o\" ]; then want=\"1\"; fi\ndone\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'x11-fallback' > \"$out\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&scrot, std::fs::Permissions::from_mode(0o755)).unwrap();
    let import = bin.join("import");
    std::fs::write(&import, format!("#!/bin/sh\n{marker_sh}exit 1\n")).unwrap();
    std::fs::set_permissions(&import, std::fs::Permissions::from_mode(0o755)).unwrap();
    env.set("TMPDIR", &tmp);
    env.set("PATH", &bin);
    env.set("DISPLAY", ":99");
    env.set("WAYLAND_DISPLAY", "wayland-test");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.unset("LYONFALL_DESKTOP_SOCKET");

    let obs = observe_screen(true);
    assert!(
        obs.screenshot_path.is_none(),
        "Wayland must not fall back to X11 screenshot tools"
    );
    let value = serde_json::to_value(&obs).unwrap();
    let error = value
        .get("screenshot_error")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(
        error.contains("Wayland"),
        "missing explicit Wayland unsupported error: {value}"
    );
    for tool in ["grim", "gnome-screenshot", "spectacle"] {
        assert!(
            error.contains(tool),
            "error should name unavailable supported tool {tool}: {error}"
        );
    }
    assert!(!marker.exists(), "X11 screenshot tool ran on Wayland");
    assert_eq!(
        std::fs::read_dir(&tmp).unwrap().count(),
        0,
        "failed capture must clean up its temp dir"
    );

    env.unset("WAYLAND_DISPLAY");
    env.unset("DISPLAY");
    env.unset("XDG_SESSION_TYPE");
    let headless = observe_screen(true);
    assert!(headless.screenshot_path.is_none());
    let value = serde_json::to_value(&headless).unwrap();
    let error = value
        .get("screenshot_error")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(
        error.contains("DISPLAY") && error.contains("WAYLAND_DISPLAY"),
        "headless session needs an explicit unsupported error: {value}"
    );
    assert!(!marker.exists());
    drop(env);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn cancellable_no_image_skips_bridge_and_returns_local_windows() {
    if crate::run_env_fixture_in_child() { return; }
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let env = EnvReset::new(
        "noimage-bridge-skip",
        &[
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
        ],
    );
    let tmp = env.root.join("tmp");
    let bin = env.root.join("bin");
    let marker = env.root.join("wmctrl-ran");
    std::fs::create_dir_all(&tmp).unwrap();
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
    let sock = short_socket("noimage");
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
                        std::thread::sleep(Duration::from_millis(800));
                        drop(stream);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    };
    env.set("TMPDIR", &tmp);
    env.set("PATH", &bin);
    env.set("DISPLAY", ":99");
    env.unset("WAYLAND_DISPLAY");
    env.unset("XDG_SESSION_TYPE");
    env.set("LYONFALL_DESKTOP_SOCKET", &sock);

    let obs = observe_screen_cancellable(false, &DesktopCancel::new());
    assert!(
        !accepted.load(Ordering::SeqCst),
        "cancellable metadata observation submitted a request to the bridge"
    );
    assert!(marker.exists(), "local window-list helper did not run");
    assert!(obs.screenshot_error.is_none());
    assert_eq!(obs.visible_windows.len(), 1);
    assert_eq!(obs.visible_windows[0].process, "localapp");
    assert_eq!(obs.visible_windows[0].title, "LocalWindow");
    assert_eq!(obs.active_window, "localapp · LocalWindow");
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    let _ = std::fs::remove_file(&sock);
    drop(env);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn cancellable_no_image_cancels_local_window_helper_without_bridge() {
    if crate::run_env_fixture_in_child() { return; }
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let env = EnvReset::new(
        "noimage-bridge-cancel",
        &[
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
        ],
    );
    let tmp = env.root.join("tmp");
    let bin = env.root.join("bin");
    let started = env.root.join("wmctrl-started");
    let done = env.root.join("wmctrl-done");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let wmctrl = bin.join("wmctrl");
    std::fs::write(
        &wmctrl,
        format!(
            "#!/bin/sh\nprintf started > '{}'\n/bin/sleep 0.8\nprintf done > '{}'\nprintf '0x1 1 localapp Local Window\\n'\n",
            started.display(),
            done.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wmctrl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = short_socket("noimage-cancel");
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
                        std::thread::sleep(Duration::from_millis(800));
                        drop(stream);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    };
    env.set("TMPDIR", &tmp);
    env.set("PATH", &bin);
    env.set("DISPLAY", ":99");
    env.unset("WAYLAND_DISPLAY");
    env.unset("XDG_SESSION_TYPE");
    env.set("LYONFALL_DESKTOP_SOCKET", &sock);

    let cancel = DesktopCancel::new();
    let observer_cancel = cancel.clone();
    let observer = std::thread::spawn(move || {
        observe_screen_cancellable(false, &observer_cancel)
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !started.exists() {
        assert!(
            Instant::now() < deadline,
            "local window helper did not start; bridge accepted={}",
            accepted.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    cancel.cancel();
    let obs = observer.join().unwrap();
    assert!(
        !accepted.load(Ordering::SeqCst),
        "cancellable metadata observation submitted a request to the bridge"
    );
    assert_eq!(obs.screenshot_error.as_deref(), Some(DESKTOP_CANCELLED));
    assert!(obs.visible_windows.is_empty());
    std::thread::sleep(Duration::from_millis(900));
    assert!(
        !done.exists(),
        "cancelled local window helper completed its side effect"
    );
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    let _ = std::fs::remove_file(&sock);
    drop(env);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn cancellable_capture_skips_refusing_bridge_and_uses_local_helper() {
    if crate::run_env_fixture_in_child() { return; }
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let env = EnvReset::new(
        "capture-bridge-skip",
        &[
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
        ],
    );
    let tmp = env.root.join("tmp");
    let bin = env.root.join("bin");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let grim = bin.join("grim");
    std::fs::write(
        &grim,
        "#!/bin/sh\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'local-capture' > \"$out\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&grim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = short_socket("skip");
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
                        std::thread::sleep(Duration::from_millis(800));
                        drop(stream);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    };
    env.set("TMPDIR", &tmp);
    env.set("PATH", &bin);
    env.set("DISPLAY", ":99");
    env.set("WAYLAND_DISPLAY", "wayland-test");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.set("LYONFALL_DESKTOP_SOCKET", &sock);

    let obs = observe_screen_cancellable(true, &DesktopCancel::new());
    assert!(
        !accepted.load(Ordering::SeqCst),
        "cancellable capture submitted a request to the bridge"
    );
    let path = PathBuf::from(obs.screenshot_path.expect("local screenshot path"));
    assert_eq!(std::fs::read(&path).unwrap(), b"local-capture");
    assert!(obs.screenshot_error.is_none());
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    let _ = std::fs::remove_file(&sock);
    drop(env);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn cancellable_capture_cancels_local_fake_without_submitting_to_bridge() {
    if crate::run_env_fixture_in_child() { return; }
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let env = EnvReset::new(
        "capture-bridge-cancel",
        &[
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
        ],
    );
    let tmp = env.root.join("tmp");
    let bin = env.root.join("bin");
    let started = env.root.join("capture-started");
    let done = env.root.join("capture-done");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let grim = bin.join("grim");
    std::fs::write(
        &grim,
        format!(
            "#!/bin/sh\nprintf started > '{}'\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\n/bin/sleep 0.8\nprintf done > '{}'\n[ -n \"$out\" ] || exit 2\nprintf '%s' 'fake-png' > \"$out\"\n",
            started.display(),
            done.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&grim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = short_socket("cancel");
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
                        std::thread::sleep(Duration::from_millis(800));
                        drop(stream);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    };
    env.set("TMPDIR", &tmp);
    env.set("PATH", &bin);
    env.set("DISPLAY", ":99");
    env.set("WAYLAND_DISPLAY", "wayland-test");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.set("LYONFALL_DESKTOP_SOCKET", &sock);

    let cancel = DesktopCancel::new();
    let observer_cancel = cancel.clone();
    let observer = std::thread::spawn(move || {
        observe_screen_cancellable(true, &observer_cancel)
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !started.exists() {
        assert!(
            Instant::now() < deadline,
            "local fake helper did not start; bridge accepted={}",
            accepted.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    cancel.cancel();
    let obs = observer.join().unwrap();
    assert!(
        !accepted.load(Ordering::SeqCst),
        "cancellable capture submitted a request to the bridge"
    );
    assert_eq!(obs.screenshot_error.as_deref(), Some(DESKTOP_CANCELLED));
    std::thread::sleep(Duration::from_millis(900));
    assert!(
        !done.exists(),
        "cancelled local fake helper completed its capture side effect"
    );
    assert_eq!(
        std::fs::read_dir(&tmp).unwrap().count(),
        0,
        "cancelled capture must clean up its temp dir"
    );
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    let _ = std::fs::remove_file(&sock);
    drop(env);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn noncancellable_observe_keeps_bridge_capture_path() {
    if crate::run_env_fixture_in_child() { return; }
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let env = EnvReset::new(
        "capture-bridge-sync",
        &[
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
            "LYON_DESKTOPD_SOCKET",
            "LYON_DESKTOPD_BIN",
        ],
    );
    let tmp = env.root.join("tmp");
    let bin = env.root.join("bin");
    let marker = env.root.join("local-capture-ran");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let grim = bin.join("grim");
    std::fs::write(
        &grim,
        format!(
            "#!/bin/sh\nprintf x > '{}'\nexit 0\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&grim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = short_socket("sync");
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let _ = stream.write_all(b"{\"result\":{\"title\":\"bridge-title\"}}\n");
            let _ = stream.flush();
        }
    });
    env.set("TMPDIR", &tmp);
    env.set("PATH", &bin);
    env.set("DISPLAY", ":99");
    env.set("WAYLAND_DISPLAY", "wayland-test");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.set("LYONFALL_DESKTOP_SOCKET", &sock);
    // Keep the native lyon-desktopd IPC path out of this bridge test: an ambient
    // LYON_DESKTOPD_SOCKET/BIN would route the second observe through a real daemon.
    env.set("LYON_DESKTOPD_SOCKET", "");
    env.set("LYON_DESKTOPD_BIN", "");

    let capture = observe_screen(true);
    let metadata = observe_screen(false);
    server.join().unwrap();
    for obs in [capture, metadata] {
        assert!(obs.platform.contains("lyonfall-bridge"), "{}", obs.platform);
        assert!(obs.screenshot_path.is_none());
        assert_eq!(obs.active_window, "bridge-title");
    }
    assert!(
        !marker.exists(),
        "noncancellable bridge path fell back to local capture"
    );
    let _ = std::fs::remove_file(&sock);
    drop(env);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn synchronous_execute_reflex_inspect_screen_keeps_bridge_path() {
    if crate::run_env_fixture_in_child() { return; }
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let env = EnvReset::new(
        "reflex-bridge-sync",
        &[
            "TMPDIR",
            "PATH",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_SESSION_TYPE",
            "LYONFALL_DESKTOP_SOCKET",
        ],
    );
    let tmp = env.root.join("tmp");
    let bin = env.root.join("bin");
    let marker = env.root.join("local-windows-ran");
    std::fs::create_dir_all(&tmp).unwrap();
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
    let sock = short_socket("reflex-sync");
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
                    Ok((mut stream, _)) => {
                        accepted.store(true, Ordering::SeqCst);
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        let _ = reader.read_line(&mut line);
                        let _ = stream
                            .write_all(b"{\"result\":{\"title\":\"bridge-title\"}}\n");
                        let _ = stream.flush();
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    };
    env.set("TMPDIR", &tmp);
    env.set("PATH", &bin);
    env.set("DISPLAY", ":99");
    env.unset("WAYLAND_DISPLAY");
    env.unset("XDG_SESSION_TYPE");
    env.set("LYONFALL_DESKTOP_SOCKET", &sock);

    let outcome = execute_reflex(&ReflexIntent::InspectScreen)
        .expect("synchronous inspect reflex should succeed");
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert!(
        accepted.load(Ordering::SeqCst),
        "synchronous execute_reflex InspectScreen skipped the bridge"
    );
    assert!(
        outcome.summary.contains("bridge-title"),
        "{}",
        outcome.summary
    );
    assert!(marker.exists(), "bridge path did not fill visible windows locally");
    let _ = std::fs::remove_file(&sock);
    drop(env);
}

#[cfg(unix)]
#[test]
fn p2_src_desktop_routes_observe_windows_and_actions_over_live_desktopd_uds() {
    if crate::run_env_fixture_in_child() {
        return;
    }
    let Some(desktopd_bin) = std::env::var_os("LYON_DESKTOPD_BIN")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            [
                PathBuf::from("/home/linyang/lyon-local/run/target_apex_desktopd/release/lyon-desktopd"),
                PathBuf::from("/home/linyang/lyon-local/run/target_apex_desktopd/debug/lyon-desktopd"),
            ]
            .into_iter()
            .find(|p| p.is_file())
        })
        .or_else(|| lyon_desktop_client::resolve_desktopd_binary(None).ok())
    else {
        eprintln!("SKIP p2_src_desktop_routes_observe_windows_and_actions_over_live_desktopd_uds: lyon-desktopd binary not installed");
        return;
    };

    let env = EnvReset::new(
        "p2-desktopd-uds",
        &["LYON_DESKTOPD_SOCKET", "LYON_DESKTOPD_BIN", "LYONFALL_DESKTOP_SOCKET"],
    );
    let sock_dir = env.root.join("ipc");
    let sock = sock_dir.join("daemon.sock");

    // Launch live simulated `lyon-desktopd` via ManagedDesktopClient, then exercise `src/desktop.rs`
    // entry points (`list_windows_cancellable`, `observe_screen_cancellable`, `run_tool_action_cancellable`).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = lyon_desktop_client::ManagedDesktopClient::new(
        lyon_desktop_client::DesktopClientConfig::simulated(&sock, &desktopd_bin),
    );
    rt.block_on(client.ensure_connected()).expect("live desktopd ready");

    env.set("LYON_DESKTOPD_SOCKET", &sock);
    env.unset("LYON_DESKTOPD_BIN");
    env.unset("LYONFALL_DESKTOP_SOCKET");

    let cancel = DesktopCancel::new();
    let wins = list_windows_cancellable(&cancel);
    assert!(!wins.is_empty(), "expected windows from live lyon-desktopd");
    assert_eq!(wins[0].process, "lyon-desktopd");

    let obs = observe_screen_cancellable(false, &cancel);
    assert!(obs.platform.contains("lyon-desktopd-ipc"), "unexpected platform: {}", obs.platform);
    assert!(!obs.ui_summary.contains("correct-horse-battery"));

    let health = run_tool_action_cancellable("health", "", false, &cancel).unwrap();
    assert_eq!(health["transport"], "lyon-desktopd-ipc");
    assert_eq!(health["result"]["stealth_capabilities"]["zero_subprocess"], true);

    let snap = run_tool_action_cancellable("snapshot", "main", false, &cancel).unwrap();
    assert_eq!(snap["transport"], "lyon-desktopd-ipc");
    assert!(snap["result"]["snapshot_id"].as_str().is_some());

    let delta = run_tool_action_cancellable("delta", "main", false, &cancel).unwrap();
    assert_eq!(delta["transport"], "lyon-desktopd-ipc");

    // Blocker 1: Untrusted LLM `desktop_act` MUST be blocked fail-closed (never forging UserDirect!).
    let untrusted_err = run_tool_action_cancellable("reload", "", false, &cancel)
        .expect_err("LLM tool call without UserDirect provenance must be blocked");
    assert!(
        untrusted_err.to_string().contains("BLOCKED_BY_SAFETY"),
        "expected BLOCKED_BY_SAFETY, got {untrusted_err}"
    );

    // Genuine direct-operator action succeeds over live `lyon-desktopd` UDS.
    let hk = run_operator_action("reload", "", false, None, &cancel).unwrap();
    assert_eq!(hk["executed"], true);
    assert!(hk["result"].as_str().unwrap().contains("lyon-desktopd"));

    // Blocker 2: `focus` must reject non-window controls, misses, and ambiguous matches (never clicking root!).
    let non_win = run_operator_action("focus", "nonexistent_window_xyz", false, None, &cancel)
        .expect_err("focus must reject non-matching window instead of clicking root");
    assert!(non_win.to_string().contains("window"), "got: {non_win}");

    let mut win_a = lyon_contracts::desktop::UiNode::empty();
    win_a.ref_id = "@smain:e1".into();
    win_a.role = "window".into();
    win_a.name = "Editor A".into();
    let mut win_b = lyon_contracts::desktop::UiNode::empty();
    win_b.ref_id = "@smain:e2".into();
    win_b.role = "window".into();
    win_b.name = "Editor B".into();
    let mut btn = lyon_contracts::desktop::UiNode::empty();
    btn.ref_id = "@smain:e3".into();
    btn.role = "button".into();
    btn.name = "Delete All".into();
    let mut tree = lyon_contracts::desktop::UiNode::empty();
    tree.ref_id = "@smain:e0".into();
    tree.role = "desktop".into();
    tree.name = "root".into();
    tree.children = Some(vec![win_a, win_b, btn]);
    assert!(find_unique_window_ref(&tree, "Delete All").is_err(), "button must never match focus");
    assert!(find_unique_window_ref(&tree, "Editor").is_err(), "ambiguous windows must be rejected");
    assert_eq!(find_unique_window_ref(&tree, "Editor B").unwrap(), "@smain:e2");

    shutdown_desktopd_client().expect("clean cached desktopd client shutdown");
    rt.block_on(client.shutdown()).expect("clean desktopd shutdown");
    assert!(!sock.exists());
}

/// A helper that exits while a descendant keeps its stdout open: the caller still
/// returns by the deadline, the whole group is taken down, and the descendant's
/// id is gone afterwards (no leaked process left holding the pipe).
#[cfg(unix)]
#[test]
fn r_tl_p0_4_helper_descendant_holding_the_pipe_ends_by_the_deadline() {
    TIMEOUT_OVERRIDE.with(|override_| override_.set(std::time::Duration::from_millis(600)));
    let stamp = format!("{}-{}", std::process::id(), crate::platform::serial());
    let script = std::env::temp_dir().join(format!("lyon-descendant-{stamp}.sh"));
    let pidfile = std::env::temp_dir().join(format!("lyon-descendant-{stamp}.pid"));
    std::fs::write(
        &script,
        format!("#!/bin/sh\nsleep 30 &\necho $! > '{}'\necho parent-done\nexit 0\n", pidfile.display()),
    )
    .unwrap();
    let mut command = Command::new("sh");
    command.arg(&script);
    let cancel = DesktopCancel::new();
    let started = Instant::now();
    let error = command_output_guarded(&mut command, &cancel).expect_err("a descendant kept the pipe open");
    let elapsed = started.elapsed();
    let desc_pid: u32 = std::fs::read_to_string(&pidfile).unwrap_or_default().trim().parse().expect("descendant pid recorded");
    let _ = std::fs::remove_file(&script);
    let _ = std::fs::remove_file(&pidfile);
    assert!(
        error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut),
        "{error}"
    );
    assert!(elapsed < std::time::Duration::from_secs(5), "returned after {elapsed:?}");
    // Verify this exact descendant PID (not unrelated shell cmdlines) is gone or zombie.
    let mut alive = true;
    for _ in 0..20 {
        let stat = std::fs::read_to_string(format!("/proc/{desc_pid}/stat")).unwrap_or_default();
        if stat.is_empty() || stat.contains(") Z ") {
            alive = false;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!alive, "descendant pid {desc_pid} survived the group kill");
}

/// A helper that exits normally with a descendant that finished too still hands back
/// everything it wrote on both pipes, in order.
#[cfg(unix)]
#[test]
fn r_tl_p0_4_helper_output_is_returned_intact_after_the_group_ends() {
    TIMEOUT_OVERRIDE.with(|override_| override_.set(SUBPROCESS_TIMEOUT));
    let mut command = Command::new("sh");
    command.args(["-c", "echo out-1; sh -c 'echo err-1 >&2; echo out-2'"]);
    let output = command_output_guarded(&mut command, &DesktopCancel::new())
        .unwrap()
        .expect("a helper that exits returns its output");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "out-1\nout-2\n");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "err-1\n");
}

/// A helper in its own group that outlives the deadline is killed whole, and the
/// caller gets a timeout rather than a wait without end.
#[cfg(unix)]
#[test]
fn r_tl_p0_4_helper_past_the_deadline_is_killed_as_a_group() {
    TIMEOUT_OVERRIDE.with(|override_| override_.set(std::time::Duration::from_millis(400)));
    let marker = std::env::temp_dir().join(format!("lyon-killed-{}-{}.txt", std::process::id(), crate::platform::serial()));
    let script = format!(
        "sh -c 'sleep 2; echo survived > \"{}\"' &\nsleep 30\n",
        marker.display()
    );
    let mut command = Command::new("sh");
    command.args(["-c", &script]);
    let cancel = DesktopCancel::new();
    let started = Instant::now();
    let error = cancel.run_status(&mut command).expect_err("the helper outlived the deadline");
    assert!(
        error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut),
        "{error}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    std::thread::sleep(std::time::Duration::from_millis(2300));
    assert!(!marker.exists(), "a descendant of the timed-out helper outlived the group kill");
}
